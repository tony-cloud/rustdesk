#import <IOUSBHost/IOUSBHost.h>
#import <IOKit/usb/IOUSBHostFamilyDefinitions.h>
#include <unistd.h>

typedef struct {
    uint32_t offset, length, actual;
    int32_t status;
} UTPacket;

extern void ut_mac_complete(void *, uint32_t, int32_t, uint32_t, const void *, const UTPacket *, size_t);
extern void ut_mac_disconnected(void *);
extern void ut_mac_free_sink(void *);

// Callbacks can outlive destroy. Only release the Rust sender when the final
// dispatch block has relinquished it.
@interface UTEventSink : NSObject
@property (nonatomic) void *context;
@end
@implementation UTEventSink
- (void)dealloc { ut_mac_free_sink(_context); }
@end

@class UTPhysicalDevice;
typedef void (^UTDeferredWrite)(UTPhysicalDevice *);

@interface UTPhysicalDevice : NSObject
@property (nonatomic, strong) IOUSBHostDevice *device;
@property (nonatomic, strong) UTEventSink *sink;
@property (nonatomic, strong) NSMutableDictionary<NSNumber *, IOUSBHostInterface *> *interfaces;
@property (nonatomic, strong) NSMutableDictionary<NSNumber *, IOUSBHostPipe *> *pipes;
@property (nonatomic, strong) NSMutableDictionary<NSNumber *, NSMutableArray<UTDeferredWrite> *> *writes;
@end

@implementation UTPhysicalDevice
- (void)cancelWrites:(NSNumber *)key {
    NSMutableArray<UTDeferredWrite> *waiting = _writes[key];
    [_writes removeObjectForKey:key];
    for (UTDeferredWrite write in waiting) write(nil);
    // The payload callback can retain the array past cancellation.
    [waiting removeAllObjects];
}

- (void)closeInterfaces {
    for (NSNumber *key in _writes.allKeys) [self cancelWrites:key];
    [_pipes removeAllObjects];
    for (IOUSBHostInterface *interface in _interfaces.allValues) [interface destroy];
    [_interfaces removeAllObjects];
}

- (void)close {
    [self closeInterfaces];
    // DeviceSurrender suppresses driver rematching. Normal destroy restores it.
    [_device destroy];
    _device = nil;
}

- (void)dealloc { [self close]; }

- (void)openInterfaces {
    io_iterator_t children = 0;
    if (!_device || IORegistryEntryGetChildIterator(_device.ioService, kIOServicePlane, &children)
            != KERN_SUCCESS) return;
    io_service_t child;
    while ((child = IOIteratorNext(children))) {
        if (IOObjectConformsTo(child, "IOUSBHostInterface")) {
            NSNumber *number = CFBridgingRelease(IORegistryEntryCreateCFProperty(child,
                CFSTR("bInterfaceNumber"), NULL, 0));
            if ([number isKindOfClass:NSNumber.class] && !_interfaces[number]) {
                IOUSBHostInterface *interface = [[IOUSBHostInterface alloc]
                    initWithIOService:child options:IOUSBHostObjectInitOptionsNone
                    queue:nil error:NULL interestHandler:nil];
                if (interface) _interfaces[number] = interface;
            }
        }
        IOObjectRelease(child);
    }
    IOObjectRelease(children);
}

- (IOUSBHostPipe *)pipe:(uint8_t)address {
    if (!_pipes[@(address)]) {
        [self openInterfaces];
        for (IOUSBHostInterface *interface in _interfaces.allValues) {
            IOUSBHostPipe *pipe = [interface copyPipeWithAddress:address error:NULL];
            if (pipe) {
                _pipes[@(address)] = pipe;
                break;
            }
        }
    }
    return _pipes[@(address)];
}

- (BOOL)configure:(uint8_t)value error:(NSError **)error {
    [self closeInterfaces];
    if (![_device configureWithValue:value matchInterfaces:NO error:error]) return NO;
    if (!value) return YES;
    const IOUSBConfigurationDescriptor *config = _device.configurationDescriptor;
    if (!config) return NO;
    NSUInteger count = config->bNumInterfaces;
    // The registry children can appear after configureWithValue returns.
    for (int i = 0; i < 50 && _interfaces.count < count; ++i) {
        [self openInterfaces];
        if (_interfaces.count < count) usleep(2000);
    }
    return _interfaces.count == count;
}
@end

void *ut_mac_new(void *context) {
    @autoreleasepool {
        UTPhysicalDevice *host = [UTPhysicalDevice new];
        host.interfaces = [NSMutableDictionary dictionary];
        host.pipes = [NSMutableDictionary dictionary];
        host.writes = [NSMutableDictionary dictionary];
        host.sink = [UTEventSink new];
        host.sink.context = context;
        return (__bridge_retained void *)host;
    }
}

int ut_mac_capture(void *handle, uint64_t identity, uint32_t location) {
    @autoreleasepool {
        if (geteuid() != 0) return EPERM;
        io_service_t service = IOServiceGetMatchingService(kIOMainPortDefault, IORegistryEntryIDMatching(identity));
        if (!service) return ENODEV;
        NSNumber *port = CFBridgingRelease(IORegistryEntryCreateCFProperty(service, CFSTR("locationID"), NULL, 0));
        if (!IOObjectConformsTo(service, "IOUSBHostDevice") || ![port isKindOfClass:NSNumber.class] ||
                port.unsignedIntValue != location) {
            IOObjectRelease(service);
            return ENODEV;
        }
        UTPhysicalDevice *host = (__bridge UTPhysicalDevice *)handle;
        UTEventSink *sink = host.sink;
        NSError *error = nil;
        host.device = [[IOUSBHostDevice alloc] initWithIOService:service
            options:IOUSBHostObjectInitOptionsDeviceCapture queue:nil error:&error
            interestHandler:^(IOUSBHostObject *object, uint32_t type, void *argument) {
                (void)object;
                (void)argument;
                if (type == kIOMessageServiceIsTerminated) ut_mac_disconnected(sink.context);
            }];
        IOObjectRelease(service);
        if (host.device) return 0;
        return (IOReturn)error.code == kIOReturnNotPermitted ? EPERM : EBUSY;
    }
}

void ut_mac_close(void *handle) {
    @autoreleasepool {
        UTPhysicalDevice *host = (__bridge UTPhysicalDevice *)handle;
        @synchronized (host) { [host close]; }
    }
}

void ut_mac_drop(void *handle) {
    @autoreleasepool { (void)CFBridgingRelease(handle); }
}

size_t ut_mac_read_descriptor(void *handle, uint8_t type, uint8_t index, uint16_t language,
                              uint8_t *output, uint16_t length) {
    @autoreleasepool {
        UTPhysicalDevice *host = (__bridge UTPhysicalDevice *)handle;
        IOUSBDeviceRequest request = {type == 0x22 ? 0x81 : 0x80, 6,
                                      ((uint16_t)type << 8) | index, language, length};
        NSUInteger actual = 0;
        NSMutableData *data = [NSMutableData dataWithLength:length];
        if (![host.device sendDeviceRequest:request data:data bytesTransferred:&actual
                completionTimeout:0.25 error:NULL] || actual > length) return 0;
        if (actual) memcpy(output, data.bytes, actual);
        return actual;
    }
}

static int32_t linuxStatus(IOReturn status) {
    if (status == kIOReturnSuccess || status == kIOReturnUnderrun) return 0;
    if (status == kIOReturnAborted) return -104;
    if (status == kIOReturnTimeout) return -110;
    if (status == kIOReturnNoDevice || status == kIOReturnNotAttached) return -19;
    if (status == kUSBHostReturnPipeStalled) return -32;
    if (status == kIOReturnOverrun) return -75;
    if (status == kIOReturnNoMemory) return -12;
    return -5;
}

static BOOL enqueueIso(IOUSBHostPipe *pipe, NSMutableData *data, const UTPacket *packets,
        size_t count, UTEventSink *sink, uint32_t seq, bool input, NSError **error) {
    NSMutableData *records = [NSMutableData dataWithBytes:packets length:sizeof(UTPacket) * count];
    NSMutableData *storage = [NSMutableData dataWithLength:sizeof(IOUSBHostIsochronousTransaction) * count];
    IOUSBHostIsochronousTransaction *transactions = storage.mutableBytes;
    for (size_t i = 0; i < count; ++i) {
        transactions[i].requestCount = packets[i].length;
        transactions[i].offset = packets[i].offset;
    }
    return [pipe enqueueIORequestWithData:data transactionList:transactions
        transactionListCount:count firstFrameNumber:0 options:IOUSBHostIsochronousTransferOptionsNone
        error:error completionHandler:^(IOReturn status, IOUSBHostIsochronousTransaction *list) {
            UTPacket *out = records.mutableBytes;
            NSUInteger length = 0;
            if (list != storage.mutableBytes) {
                ut_mac_disconnected(sink.context);
                return;
            }
            for (size_t i = 0; i < count; ++i) {
                out[i].actual = MIN(list[i].completeCount, out[i].length);
                out[i].status = linuxStatus(list[i].status);
                if (input && out[i].actual)
                    memmove((uint8_t *)data.mutableBytes + length,
                            (uint8_t *)data.mutableBytes + out[i].offset, out[i].actual);
                length += out[i].actual;
            }
            ut_mac_complete(sink.context, seq, linuxStatus(status), length,
                            input ? data.bytes : NULL, out, count);
        }];
}

static const uint32_t USBIP_URB_ZERO_PACKET = 0x0040;

bool ut_mac_needs_zlp(uint32_t flags, uint8_t endpoint, uint32_t length, uint8_t attributes,
                      uint16_t packetSize) {
    packetSize &= 0x7ff;
    return (flags & USBIP_URB_ZERO_PACKET) && endpoint > 0 && endpoint <= 15 &&
        (attributes & kIOUSBEndpointDescriptorTransferType) == kIOUSBEndpointDescriptorTransferTypeBulk &&
        length && packetSize && length % packetSize == 0;
}

static IOReturn enqueueError(NSError *error) {
    return error.code ? (IOReturn)error.code : kIOReturnError;
}

// Only a write awaiting its terminating packet holds up later submissions on
// this pipe. The same pending URB and byte limits in serve() cover the waiters.
static BOOL enqueueWrite(UTPhysicalDevice *host, NSNumber *key, NSMutableData *data, bool terminate,
                         IOUSBHostCompletionHandler done, NSError **error) {
    NSMutableArray<UTDeferredWrite> *waiting = host.writes[key];
    if (waiting) {
        [waiting addObject:^(UTPhysicalDevice *device) {
            NSError *failure = nil;
            if (!device) done(kIOReturnAborted, 0);
            else if (!enqueueWrite(device, key, data, terminate, done, &failure))
                done(enqueueError(failure), 0);
        }];
        return YES;
    }
    IOUSBHostPipe *pipe = host.pipes[key];
    if (!terminate)
        return [pipe enqueueIORequestWithData:data.length ? data : nil completionTimeout:0
            error:error completionHandler:done];

    waiting = [NSMutableArray array];
    __weak UTPhysicalDevice *owner = host;
    BOOL queued = [pipe enqueueIORequestWithData:data completionTimeout:0 error:error
        completionHandler:^(IOReturn status, NSUInteger actual) {
            // Close and synchronous abort can wait for the interface queue.
            // Leave that queue before taking the device monitor.
            dispatch_async(dispatch_get_global_queue(QOS_CLASS_DEFAULT, 0), ^{
                UTPhysicalDevice *device = owner;
                @synchronized (device) {
                    if (device.writes[key] != waiting) {
                        done(status == kIOReturnSuccess ? kIOReturnAborted : status, actual);
                        return;
                    }
                    [device.writes removeObjectForKey:key];
                    if (status == kIOReturnSuccess && actual == data.length) {
                        NSError *failure = nil;
                        if (![device.pipes[key] enqueueIORequestWithData:nil completionTimeout:0
                                error:&failure completionHandler:^(IOReturn result, NSUInteger bytes) {
                                    done(bytes ? kIOReturnOverrun : result, actual);
                                }]) done(enqueueError(failure), actual);
                    } else {
                        done(status, actual);
                    }
                    for (UTDeferredWrite write in waiting) write(device);
                }
            });
        }];
    if (queued) host.writes[key] = waiting;
    return queued;
}

int32_t ut_mac_submit(void *handle, uint32_t seq, uint8_t endpoint, const uint8_t *setup,
                     uint32_t length, const uint8_t *payload, const UTPacket *packets, size_t count,
                     uint32_t flags) {
    @autoreleasepool {
        UTPhysicalDevice *host = (__bridge UTPhysicalDevice *)handle;
        @synchronized (host) {
            if (!host.device) return -19;
            UTEventSink *sink = host.sink;
            bool input = endpoint & 0x80;
            NSMutableData *data = [NSMutableData dataWithLength:length];
            if (!input && length) memcpy(data.mutableBytes, payload, length);
            IOUSBHostCompletionHandler done = ^(IOReturn status, NSUInteger actual) {
                if (actual > data.length) {
                    ut_mac_disconnected(sink.context);
                    return;
                }
                ut_mac_complete(sink.context, seq, linuxStatus(status), actual,
                                input ? data.bytes : NULL, NULL, 0);
            };
            NSError *error = nil;
            BOOL queued;
            if (!(endpoint & 15)) {
                IOUSBDeviceRequest req;
                memcpy(&req, setup, sizeof(req));
                if (req.bmRequestType == 0 && req.bRequest == 9) {
                    if (req.wIndex || req.wLength || req.wValue > 255) return -22;
                    queued = [host configure:req.wValue error:&error];
                    if (queued) done(kIOReturnSuccess, 0);
                } else if (req.bmRequestType == 1 && req.bRequest == 11) {
                    if (req.wLength || req.wValue > 255 || req.wIndex > 255) return -22;
                    [host openInterfaces];
                    IOUSBHostInterface *interface = host.interfaces[@(req.wIndex)];
                    for (NSNumber *key in host.pipes.allKeys)
                        if (host.pipes[key].hostInterface == interface) {
                            [host cancelWrites:key];
                            [host.pipes removeObjectForKey:key];
                        }
                    queued = [interface selectAlternateSetting:req.wValue error:&error];
                    if (queued) done(kIOReturnSuccess, 0);
                } else if (req.bmRequestType == 2 && req.bRequest == 1 && !req.wValue) {
                    if (req.wLength || req.wIndex > 255) return -22;
                    queued = [[host pipe:req.wIndex] clearStallWithError:&error];
                    if (queued) done(kIOReturnSuccess, 0);
                } else if (req.bmRequestType == 0 && req.bRequest == 5) {
                    // The physical address belongs to the local bus.
                    if (req.wIndex || req.wLength || req.wValue > 127) return -22;
                    done(kIOReturnSuccess, 0);
                    queued = YES;
                } else {
                    queued = [host.device enqueueDeviceRequest:req data:length ? data : nil
                        completionTimeout:2 error:&error completionHandler:done];
                }
            } else {
                IOUSBHostPipe *pipe = [host pipe:endpoint];
                if (!pipe) return -32;
                if (count) {
                    queued = enqueueIso(pipe, data, packets, count, sink, seq, input, &error);
                } else if (!input && ((flags & USBIP_URB_ZERO_PACKET) || host.writes[@(endpoint)])) {
                    const IOUSBEndpointDescriptor *desc = &pipe.descriptors->descriptor;
                    bool terminate = ut_mac_needs_zlp(flags, endpoint, length, desc->bmAttributes,
                                                       CFSwapInt16LittleToHost(desc->wMaxPacketSize));
                    queued = enqueueWrite(host, @(endpoint), data, terminate, done, &error);
                } else {
                    queued = [pipe enqueueIORequestWithData:length ? data : nil completionTimeout:0
                        error:&error completionHandler:done];
                }
            }
            if (queued) return 0;
            return error.code ? linuxStatus((IOReturn)error.code) : -5;
        }
    }
}

bool ut_mac_abort(void *handle, uint8_t endpoint) {
    @autoreleasepool {
        UTPhysicalDevice *host = (__bridge UTPhysicalDevice *)handle;
        @synchronized (host) {
            if (!(endpoint & 15))
                return [host.device abortDeviceRequestsWithOption:IOUSBHostAbortOptionAsynchronous error:NULL];
            BOOL aborted = [host.pipes[@(endpoint)] abortWithOption:IOUSBHostAbortOptionAsynchronous error:NULL];
            if (aborted) [host cancelWrites:@(endpoint)];
            return aborted;
        }
    }
}

bool ut_mac_abort_inputs(void *handle, uint16_t inputs, int16_t interfaceNumber, bool bulkOnly) {
    @autoreleasepool {
        UTPhysicalDevice *host = (__bridge UTPhysicalDevice *)handle;
        @synchronized (host) {
            if (!host.device) return false;
            IOUSBHostInterface *interface = host.interfaces[@(interfaceNumber)];
            for (uint8_t ep = 1; ep <= 15; ++ep) {
                if (!(inputs & (1u << ep))) continue;
                IOUSBHostPipe *pipe = host.pipes[@(0x80 | ep)];
                if (!pipe || (interfaceNumber >= 0 && pipe.hostInterface != interface)) continue;
                if (bulkOnly && (pipe.descriptors->descriptor.bmAttributes &
                        kIOUSBEndpointDescriptorTransferType) != kIOUSBEndpointDescriptorTransferTypeBulk)
                    continue;
                // The blocking worker is separate from the interface queue.
                // Completions only post to the sink and never take this monitor.
                if (![pipe abortWithOption:IOUSBHostAbortOptionSynchronous error:NULL]) return false;
            }
            return true;
        }
    }
}
