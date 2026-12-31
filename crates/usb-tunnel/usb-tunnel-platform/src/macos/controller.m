#import <IOUSBHost/IOUSBHost.h>
#import <Security/SecCode.h>
#import <Security/SecTask.h>
#include <mach/mach_time.h>
#include <sys/socket.h>
#include <unistd.h>

// The helper runs one controller with one root port. Only this serial queue may
// inspect transfer rings. The Rust callback copies OUT bytes before returning.
extern bool usb_tunnel_request(uint32_t sequence, uint32_t target, uint8_t endpoint,
                               uint64_t setup, bool iso, uint8_t interval,
                               const void *buffer, uint32_t length);

bool usb_tunnel_entitled(void) {
    SecCodeRef code = NULL;
    SecRequirementRef requirement = NULL;
    if (SecCodeCopySelf(kSecCSDefaultFlags, &code) != errSecSuccess) return false;
    bool trusted = SecRequirementCreateWithString(CFSTR("anchor apple generic"),
                       kSecCSDefaultFlags, &requirement) == errSecSuccess &&
                   SecCodeCheckValidity(code, kSecCSDefaultFlags, requirement) == errSecSuccess;
    if (requirement) CFRelease(requirement);
    CFRelease(code);
    if (!trusted) return false;
    SecTaskRef task = SecTaskCreateFromSelf(NULL);
    if (!task) return false;
    CFTypeRef value = SecTaskCopyValueForEntitlement(
        task, CFSTR("com.apple.developer.usb.host-controller-interface"), NULL);
    CFRelease(task);
    bool granted = value == kCFBooleanTrue;
    if (value) CFRelease(value);
    return granted;
}

bool usb_tunnel_root_peer(void) {
    uid_t uid;
    gid_t gid;
    return getuid() == 0 && geteuid() == 0 &&
           getpeereid(STDIN_FILENO, &uid, &gid) == 0 && uid == 0;
}

static void interest(__unused void *context, __unused io_service_t service,
                     uint32_t type, __unused void *argument) {
    if (type == kUSBHostMessageControllerException || type == kIOMessageServiceIsTerminated)
        shutdown(STDIN_FILENO, SHUT_RDWR);
}

static IOUSBHostCIMessageStatus transferStatus(int32_t status) {
    switch (status) {
        case 0: return IOUSBHostCIMessageStatusSuccess;
        case -32: return IOUSBHostCIMessageStatusStallError;
        case -19:
        case -108: return IOUSBHostCIMessageStatusOffline;
        case -110: return IOUSBHostCIMessageStatusTimeout;
        case -75: return IOUSBHostCIMessageStatusOverrunError;
        case -71: return IOUSBHostCIMessageStatusProtocolError;
        case -18: return IOUSBHostCIMessageStatusMissedServiceError;
        default: return IOUSBHostCIMessageStatusTransactionError;
    }
}

static const IOUSBEndpointDescriptor *endpointDescriptor(const IOUSBDescriptorHeader *header) {
    if (!header || header->bLength < sizeof(*header)) return NULL;
    if (header->bDescriptorType == kIOUSBDescriptorTypeConfiguration) {
        const IOUSBConfigurationDescriptor *config = (const IOUSBConfigurationDescriptor *)header;
        if (header->bLength < sizeof(*config)) return NULL;
        size_t total = OSSwapLittleToHostInt16(config->wTotalLength);
        size_t offset = header->bLength;
        header = NULL;
        while (offset < total) {
            const IOUSBDescriptorHeader *item =
                (const IOUSBDescriptorHeader *)((const uint8_t *)config + offset);
            if (total - offset < sizeof(*item) || item->bLength < sizeof(*item) ||
                item->bLength > total - offset) return NULL;
            if (item->bDescriptorType == kIOUSBDescriptorTypeEndpoint) {
                if (header) return NULL;
                header = item;
            }
            offset += item->bLength;
        }
    }
    if (!header || header->bDescriptorType != kIOUSBDescriptorTypeEndpoint ||
        header->bLength < sizeof(IOUSBEndpointDescriptor)) return NULL;
    return (const IOUSBEndpointDescriptor *)header;
}

typedef NS_ENUM(uint8_t, ControlPhase) {
    ControlIdle,
    ControlDataPending,
    ControlStatusPending,
};

@interface TunnelEndpoint : NSObject
@property IOUSBHostCIEndpointStateMachine *machine;
@property uint32_t sequence;
@property const IOUSBHostCIMessage *slot;
@property IOUSBHostCIMessage transfer;
@property uint64_t setup;
@property ControlPhase phase;
@property uint8_t interval;
@property uint8_t transferType;
@property IOUSBHostCIMessage pendingPause;
@end

@implementation TunnelEndpoint
@end

@interface TunnelController : NSObject
@property IOUSBHostControllerInterface *controller;
@property IOUSBHostCIDeviceStateMachine *device;
@property NSMutableDictionary<NSNumber *, TunnelEndpoint *> *endpoints;
@property IOUSBHostCIDeviceSpeed speed;
@property uint32_t sequence;
@property BOOL stopped;
@property dispatch_semaphore_t ready;
@end

@implementation TunnelController

- (BOOL)service:(TunnelEndpoint *)ep {
    IOUSBHostCIEndpointStateMachine *machine = ep.machine;
    while (!ep.sequence && machine.endpointState == IOUSBHostCIEndpointStateActive) {
        const IOUSBHostCIMessage *message = machine.currentTransferMessage;
        if (!message || !(message->control & IOUSBHostCIMessageControlValid)) return YES;
        if (message->control & IOUSBHostCIMessageControlNoResponse) return YES;
        IOUSBHostCIMessageType type = IOUSBHostCIMessageTypeFromMessage(message);
        uint8_t endpoint = machine.endpointAddress;
        uint32_t length = 0;
        if (type == IOUSBHostCIMessageTypeSetupTransfer) {
            if (endpoint != 0) return NO;
            ep.setup = message->data1;
            ep.phase = (ep.setup >> 48) ? ControlDataPending : ControlStatusPending;
            if (![machine enqueueTransferCompletionForMessage:message
                          status:IOUSBHostCIMessageStatusSuccess transferLength:0 error:NULL])
                return NO;
            continue;
        }
        if (type == IOUSBHostCIMessageTypeStatusTransfer) {
            if (endpoint != 0 || ep.phase != ControlStatusPending) return NO;
            // USB/IP performs all three control phases in one request. A
            // data-bearing request has already completed at its normal stage.
            if ((ep.setup >> 48) != 0 || (ep.setup & 0xffff) == 0x0500) {
                ep.phase = ControlIdle;
                if (![machine enqueueTransferCompletionForMessage:message
                              status:IOUSBHostCIMessageStatusSuccess transferLength:0 error:NULL])
                    return NO;
                continue;
            }
        } else if (type == IOUSBHostCIMessageTypeNormalTransfer ||
                   type == IOUSBHostCIMessageTypeIsochronousTransfer) {
            length = message->data0 & IOUSBHostCINormalTransferData0Length;
            if ((length && !message->data1) ||
                (!endpoint && (type != IOUSBHostCIMessageTypeNormalTransfer ||
                               ep.phase != ControlDataPending || length != ep.setup >> 48))) return NO;
        } else {
            return NO;
        }
        if (!endpoint) endpoint = ep.setup & 0x80;
        if (++_sequence == 0) return NO;
        ep.sequence = _sequence;
        ep.slot = message;
        ep.transfer = *message;
        return usb_tunnel_request(ep.sequence, 0, endpoint, ep.setup,
                                  type == IOUSBHostCIMessageTypeIsochronousTransfer,
                                  ep.interval, (const void *)message->data1, length);
    }
    return YES;
}

- (BOOL)finish:(uint32_t)sequence status:(int32_t)status
        buffer:(const uint8_t *)bytes length:(uint32_t)length {
    if (_stopped) return NO;
    for (TunnelEndpoint *ep in _endpoints.allValues) {
        if (ep.sequence != sequence) continue;
        IOUSBHostCIEndpointStateMachine *machine = ep.machine;
        if (machine.endpointState != IOUSBHostCIEndpointStateActive) return NO;
        const IOUSBHostCIMessage *message = machine.currentTransferMessage;
        // A controller timeout can retire a ring slot during the WAN round trip.
        IOUSBHostCIMessage issued = ep.transfer;
        if (!message || message != ep.slot || memcmp(message, &issued, sizeof(issued))) return NO;
        ep.sequence = 0;
        if (IOUSBHostCIMessageTypeFromMessage(message) == IOUSBHostCIMessageTypeStatusTransfer) {
            if (length) return NO;
            ep.phase = ControlIdle;
        } else {
            if (length > (message->data0 & IOUSBHostCINormalTransferData0Length)) return NO;
            if (length && ((machine.endpointAddress | ep.setup) & 0x80)) {
                if (!bytes || !message->data1) return NO;
                memcpy((void *)message->data1, bytes, length);
            }
            if (ep.phase == ControlDataPending)
                ep.phase = status == 0 ? ControlStatusPending : ControlIdle;
        }
        IOUSBHostCIMessage pause = ep.pendingPause;
        IOUSBHostCIMessageStatus result = transferStatus(status);
        if (pause.control && status == -104 && !length)
            result = IOUSBHostCIMessageStatusEndpointStopped;
        if (![machine enqueueTransferCompletionForMessage:message status:result
                                         transferLength:length error:NULL]) return NO;
        if (pause.control) {
            ep.pendingPause = (IOUSBHostCIMessage){0};
            // A transfer error can halt the endpoint before the pause response.
            IOUSBHostCIEndpointState state = machine.endpointState;
            if (state != IOUSBHostCIEndpointStateActive && state != IOUSBHostCIEndpointStateHalted)
                return NO;
            IOUSBHostCIMessageStatus response = state == IOUSBHostCIEndpointStateActive
                ? IOUSBHostCIMessageStatusSuccess : IOUSBHostCIMessageStatusNotPermitted;
            return [machine respondToCommand:&pause status:response error:NULL];
        }
        return [self service:ep];
    }
    // Endpoint pause or destruction won the race. Never dereference a retired ring.
    return YES;
}

- (BOOL)stopEndpoint:(TunnelEndpoint *)ep {
    if (!ep.sequence) return YES;
    IOUSBHostCIEndpointStateMachine *machine = ep.machine;
    uint32_t target = ep.sequence;
    ep.sequence = 0;
    if (++_sequence == 0 ||
        !usb_tunnel_request(_sequence, target, machine.endpointAddress, 0, false, 0, NULL, 0))
        return NO;
    if (machine.endpointState != IOUSBHostCIEndpointStateActive) return YES;
    const IOUSBHostCIMessage *message = machine.currentTransferMessage;
    return message && message == ep.slot && [machine enqueueTransferCompletionForMessage:message
                          status:IOUSBHostCIMessageStatusEndpointStopped transferLength:0 error:NULL];
}

- (void)connectIfReady {
    if (_controller.controllerStateMachine.controllerState != IOUSBHostCIControllerStateActive)
        return;
    IOUSBHostCIPortStateMachine *port = [_controller getPortStateMachineForPort:1 error:NULL];
    if (!port.powered) return;
    if (_speed != IOUSBHostCIDeviceSpeedNone && !port.connected) port.connected = YES;
    if (_ready) {
        dispatch_semaphore_signal(_ready);
        _ready = nil;
    }
}

- (BOOL)portCommand:(const IOUSBHostCIMessage *)command {
    IOUSBHostCIPortStateMachine *port = [_controller getPortStateMachineForCommand:command error:NULL];
    if (![port inspectCommand:command error:NULL]) return NO;
    IOUSBHostCILinkState link = port.linkState;
    switch (IOUSBHostCIMessageTypeFromMessage(command)) {
        case IOUSBHostCIMessageTypePortPowerOn:
            port.powered = YES;
            link = IOUSBHostCILinkStateRxDetect;
            break;
        case IOUSBHostCIMessageTypePortPowerOff:
            port.connected = NO;
            port.powered = NO;
            break;
        case IOUSBHostCIMessageTypePortResume:
            link = IOUSBHostCILinkStateU0;
            break;
        case IOUSBHostCIMessageTypePortReset:
            // Enumeration resets the virtual link before DeviceCreate. Later
            // the kernel may destroy the device before issuing a reset. A
            // nonzero sequence means this generation has already issued I/O.
            if (_device || _sequence) {
                _stopped = YES;
                if (![port respondToCommand:command status:IOUSBHostCIMessageStatusNotPermitted
                                       error:NULL]) return NO;
                port.connected = NO;
                return NO; // Close the socket and retire this generation.
            }
            link = IOUSBHostCILinkStateU0;
            break;
        case IOUSBHostCIMessageTypePortSuspend:
            link = IOUSBHostCILinkStateU3;
            break;
        case IOUSBHostCIMessageTypePortDisable:
            link = IOUSBHostCILinkStateDisabled;
            break;
        default: break;
    }
    if (port.connected && ![port updateLinkState:link speed:_speed
                             inhibitLinkStateChange:YES error:NULL]) return NO;
    if (![port respondToCommand:command status:IOUSBHostCIMessageStatusSuccess error:NULL]) return NO;
    [self connectIfReady];
    return YES;
}

- (BOOL)command:(const IOUSBHostCIMessage *)command {
    IOUSBHostCIMessageType type = IOUSBHostCIMessageTypeFromMessage(command);
    const IOUSBHostCIMessageStatus success = IOUSBHostCIMessageStatusSuccess;
    if (type <= IOUSBHostCIMessageTypeControllerFrameNumber) {
        IOUSBHostCIControllerStateMachine *machine = _controller.controllerStateMachine;
        if (![machine inspectCommand:command error:NULL]) return NO;
        if (type == IOUSBHostCIMessageTypeControllerFrameNumber) {
            mach_timebase_info_data_t timebase;
            if (mach_timebase_info(&timebase) != KERN_SUCCESS) return NO;
            uint64_t ticks = mach_absolute_time();
            uint64_t divisor = 1000000ull * timebase.denom;
            uint64_t frame = (__uint128_t)ticks * timebase.numer / divisor;
            uint64_t timestamp = (__uint128_t)frame * divisor / timebase.numer;
            return [machine respondToCommand:command status:success frame:frame
                                   timestamp:timestamp error:NULL];
        }
        if (![machine respondToCommand:command status:success error:NULL]) return NO;
        [self connectIfReady];
        return YES;
    }
    if (type <= IOUSBHostCIMessageTypePortStatus) return [self portCommand:command];
    if (type == IOUSBHostCIMessageTypeDeviceCreate) {
        if (_device || (command->data0 & IOUSBHostCIDeviceCreateCommandData0Route)) return NO;
        _device = [[IOUSBHostCIDeviceStateMachine alloc] initWithInterface:_controller
                                                                  command:command error:NULL];
        return [_device respondToCommand:command status:success deviceAddress:1 error:NULL];
    }
    if (type <= IOUSBHostCIMessageTypeDeviceUpdate) {
        if (![_device inspectCommand:command error:NULL]) return NO;
        if (type == IOUSBHostCIMessageTypeDeviceDestroy) {
            for (TunnelEndpoint *ep in _endpoints.allValues)
                if (![self stopEndpoint:ep]) return NO;
            [_endpoints removeAllObjects];
        }
        if (![_device respondToCommand:command status:success error:NULL]) return NO;
        if (type == IOUSBHostCIMessageTypeDeviceDestroy) _device = nil;
        return YES;
    }
    if (!_device || (command->data0 & IOUSBHostCICommandMessageData0StreamID)) return NO;
    NSNumber *key = @(command->data0 & 0xffff);
    TunnelEndpoint *ep = _endpoints[key];
    if (type == IOUSBHostCIMessageTypeEndpointCreate) {
        if (ep) return NO;
        ep = [TunnelEndpoint new];
        ep.machine = [[IOUSBHostCIEndpointStateMachine alloc] initWithInterface:_controller
                                                                      command:command error:NULL];
        _endpoints[key] = ep;
    } else if (![ep.machine inspectCommand:command error:NULL]) {
        return NO;
    }
    if (type == IOUSBHostCIMessageTypeEndpointCreate || type == IOUSBHostCIMessageTypeEndpointUpdate) {
        const IOUSBEndpointDescriptor *descriptor =
            endpointDescriptor((const IOUSBDescriptorHeader *)command->data1);
        // The state machine publishes its address only after the Create response.
        uint8_t address = (command->data0 & IOUSBHostCICommandMessageData0EndpointAddress) >>
                          IOUSBHostCICommandMessageData0EndpointAddressPhase;
        if (!descriptor || descriptor->bEndpointAddress != address) return NO;
        ep.interval = descriptor->bInterval;
        ep.transferType = IOUSBGetEndpointType(descriptor);
    }
    if (type == IOUSBHostCIMessageTypeEndpointPause && ep.sequence &&
        ep.transferType == kIOUSBEndpointTypeBulk &&
        ep.machine.endpointState == IOUSBHostCIEndpointStateActive) {
        uint8_t address = ep.machine.endpointAddress;
        IOUSBHostCIMessage issued = ep.transfer;
        if ((address & 0x80) && (address & 0x0f) &&
            IOUSBHostCIMessageTypeFromMessage(&issued) == IOUSBHostCIMessageTypeNormalTransfer) {
            // Keep the slot mapped until the local proxy decides whether the read won.
            ep.pendingPause = *command;
            return ++_sequence && usb_tunnel_request(_sequence, ep.sequence, address, 0,
                                                     false, 0, NULL, 0);
        }
    }
    if ((type == IOUSBHostCIMessageTypeEndpointPause ||
         type == IOUSBHostCIMessageTypeEndpointDestroy) && ![self stopEndpoint:ep]) return NO;
    if (type == IOUSBHostCIMessageTypeEndpointReset ||
        type == IOUSBHostCIMessageTypeEndpointSetNextTransfer) ep.phase = ControlIdle;
    if (![ep.machine respondToCommand:command status:success error:NULL]) return NO;
    if (type == IOUSBHostCIMessageTypeEndpointDestroy) [_endpoints removeObjectForKey:key];
    return YES;
}

- (BOOL)doorbell:(IOUSBHostCIDoorbell)doorbell {
    if (doorbell & IOUSBHostCIDoorbellStreamID) return NO;
    TunnelEndpoint *ep = _endpoints[@(doorbell & 0xffff)];
    if (!ep) return YES;
    return [ep.machine processDoorbell:doorbell error:NULL] && [self service:ep];
}

@end

// The owning thread creates and destroys this object. All callbacks and
// completions synchronize on its queue before touching framework state.
static TunnelController *session;
static dispatch_queue_t queue;
void usb_tunnel_close(void);

bool usb_tunnel_open(uint32_t speed) {
    @autoreleasepool {
        TunnelController *owner = [TunnelController new];
        switch (speed) {
            case 0: owner.speed = IOUSBHostCIDeviceSpeedNone; break; // Probe with an empty port.
            case 1: owner.speed = IOUSBHostCIDeviceSpeedLow; break;
            case 2: owner.speed = IOUSBHostCIDeviceSpeedFull; break;
            case 3: owner.speed = IOUSBHostCIDeviceSpeedHigh; break;
            case 5: owner.speed = IOUSBHostCIDeviceSpeedSuper; break;
            case 6: owner.speed = IOUSBHostCIDeviceSpeedSuperPlus; break;
            default: return false;
        }
        owner.endpoints = [NSMutableDictionary dictionary];
        dispatch_semaphore_t ready = dispatch_semaphore_create(0);
        owner.ready = ready;
        const uint32_t flags = IOUSBHostCIMessageControlNoResponse | IOUSBHostCIMessageControlValid;
        const IOUSBHostCIMessage caps[] = {
            {
                .control = flags | IOUSBHostCIMessageTypeControllerCapabilities |
                           (1 << IOUSBHostCICapabilitiesMessageControlPortCountPhase),
                .data0 = (1 << IOUSBHostCICapabilitiesMessageData0CommandTimeoutThresholdPhase) |
                         (8 << IOUSBHostCICapabilitiesMessageData0ConnectionLatencyPhase),
            },
            {
                .control = flags | IOUSBHostCIMessageTypePortCapabilities |
                           (1 << IOUSBHostCIPortCapabilitiesMessageControlPortNumberPhase),
                .data0 = (113 << IOUSBHostCIPortCapabilitiesMessageData0MaxPowerPhase),
            },
        };
        queue = dispatch_queue_create("usb-tunnel.controller", DISPATCH_QUEUE_SERIAL);
        __weak TunnelController *weakOwner = owner;
        NSData *capabilities = [NSData dataWithBytes:caps length:sizeof(caps)];
        dispatch_sync(queue, ^{
            owner.controller = [[IOUSBHostControllerInterface alloc]
                initWithCapabilities:capabilities
                queue:queue interruptRateHz:0 error:NULL
                commandHandler:^(__unused IOUSBHostControllerInterface *controller, IOUSBHostCIMessage command) {
                    TunnelController *current = weakOwner;
                    if (current && !current.stopped && ![current command:&command])
                        shutdown(STDIN_FILENO, SHUT_RDWR);
                }
                doorbellHandler:^(__unused IOUSBHostControllerInterface *controller,
                                  IOUSBHostCIDoorbell *doorbells, uint32_t count) {
                    TunnelController *current = weakOwner;
                    for (uint32_t i = 0; current && !current.stopped && i < count; ++i) {
                        if (![current doorbell:doorbells[i]]) {
                            shutdown(STDIN_FILENO, SHUT_RDWR);
                            break;
                        }
                    }
                }
                interestHandler:interest];
        });
        if (!owner.controller) return false;
        session = owner;
        if (dispatch_semaphore_wait(ready, dispatch_time(DISPATCH_TIME_NOW, 750 * NSEC_PER_MSEC))) {
            usb_tunnel_close();
            return false;
        }
        return true;
    }
}

bool usb_tunnel_complete(uint32_t sequence, int32_t status,
                         const uint8_t *bytes, uint32_t length) {
    __block BOOL ok = NO;
    dispatch_sync(queue, ^{
        @autoreleasepool {
            ok = [session finish:sequence status:status buffer:bytes length:length];
        }
    });
    return ok;
}

void usb_tunnel_close(void) {
    @autoreleasepool {
        dispatch_sync(queue, ^{
            session.stopped = YES;
            IOUSBHostCIPortStateMachine *port = [session.controller getPortStateMachineForPort:1 error:NULL];
            if (port.connected) port.connected = NO;
            [session.endpoints removeAllObjects];
            session.device = nil;
        });
        [session.controller destroy];
        session = nil;
        queue = nil;
    }
}
