#import <Foundation/Foundation.h>
#import <IOKit/IOCFPlugIn.h>
#import <IOKit/IOKitLib.h>
#import <IOKit/usb/IOUSBLib.h>
#include <ifaddrs.h>
#include <net/if.h>
#include <net/route.h>
#include <sys/sysctl.h>

extern void ut_mac_device(void *, uint64_t, uint32_t, uint32_t, uint32_t, const uint8_t *, const char *);
extern void ut_mac_descriptor(void *, uint8_t, uint8_t, uint16_t, const uint8_t *, size_t);
extern void ut_mac_usage(void *, uint8_t, uint16_t, uint16_t);
extern void ut_mac_evidence(void *, int, bool, bool, bool, bool);
extern bool ut_mac_running(void *);
extern void ut_mac_arrived(void *);

static id property(io_registry_entry_t item, NSString *key) {
    return CFBridgingRelease(IORegistryEntryCreateCFProperty(item, (__bridge CFStringRef)key, NULL, 0));
}

static int ancestry(io_service_t service) {
    IOObjectRetain(service);
    for (int i = 0; i < 64; ++i) {
        io_registry_entry_t parent = 0;
        kern_return_t result = IORegistryEntryGetParentEntry(service, kIOServicePlane, &parent);
        IOObjectRelease(service);
        if (result != KERN_SUCCESS) return -1;
        service = parent;
        io_name_t name = {};
        if (IOObjectGetClass(service, name) != KERN_SUCCESS) break;
        if (IOObjectConformsTo(service, "AppleUSBUserHCI") || strstr(name, "USBUserHCI") ||
            strstr(name, "IOUSBHostControllerInterface")) {
            IOObjectRelease(service);
            return 1;
        }
        if (strstr(name, "USBXHCI") || strstr(name, "USBEHCI") || strstr(name, "USBOHCI")) {
            IOObjectRelease(service);
            return 0;
        }
    }
    IOObjectRelease(service);
    return -1;
}

static bool networkState(NSString *name, bool *hasIP, bool *hasRoute) {
    const char *bsd = name.UTF8String;
    unsigned index = bsd ? if_nametoindex(bsd) : 0;
    struct ifaddrs *list = NULL;
    if (!index || getifaddrs(&list)) return false;
    bool found = false, idle = true;
    for (struct ifaddrs *entry = list; entry; entry = entry->ifa_next) {
        if (strcmp(bsd, entry->ifa_name)) continue;
        found = true;
        if (entry->ifa_flags & (IFF_UP | IFF_RUNNING)) idle = false;
        if (entry->ifa_addr &&
            (entry->ifa_addr->sa_family == AF_INET || entry->ifa_addr->sa_family == AF_INET6))
            *hasIP = true;
    }
    freeifaddrs(list);

    int mib[] = { CTL_NET, PF_ROUTE, 0, AF_UNSPEC, NET_RT_DUMP2, 0 };
    size_t length = 0;
    if (sysctl(mib, 6, NULL, &length, NULL, 0) || length > (16 << 20)) return false;
    NSMutableData *routes = [NSMutableData dataWithLength:length];
    if (sysctl(mib, 6, routes.mutableBytes, &length, NULL, 0)) return false;
    for (size_t offset = 0; offset < length;) {
        struct rt_msghdr2 route;
        if (length - offset < sizeof(route)) return false;
        memcpy(&route, (const uint8_t *)routes.bytes + offset, sizeof(route));
        if (route.rtm_msglen < sizeof(route) || route.rtm_msglen > length - offset) return false;
        if ((route.rtm_flags & RTF_UP) && route.rtm_index == index) *hasRoute = true;
        offset += route.rtm_msglen;
    }
    // A bridge member can carry the session without its own IP or route.
    // Only a confirmed down, non-running interface can qualify as idle.
    return found && idle && if_nametoindex(bsd) == index;
}

typedef struct {
    bool nic, ip, route;
    uint32_t count;
} Network;

static bool inspect(void *context, io_service_t service, int interface, Network *net, unsigned depth) {
    if (depth > 32 || ++net->count > 4096) return false;
    if (IOObjectConformsTo(service, "IOUSBHostInterface")) {
        NSNumber *number = property(service, @"bInterfaceNumber");
        interface = [number isKindOfClass:NSNumber.class] ? number.intValue : -1;
    }
    NSString *name = property(service, @"BSD Name");
    if (![name isKindOfClass:NSString.class]) name = nil;
    bool complete = true;
    if (IOObjectConformsTo(service, "IONetworkInterface") || [name hasPrefix:@"en"]) {
        net->nic = true;
        if (!networkState(name, &net->ip, &net->route)) complete = false;
    }
    if (interface >= 0 && interface <= UINT8_MAX) {
        NSArray *pairs = property(service, @"DeviceUsagePairs");
        if ([pairs isKindOfClass:NSArray.class]) {
            for (NSDictionary *pair in pairs) {
                if (![pair isKindOfClass:NSDictionary.class]) continue;
                NSNumber *page = pair[@"DeviceUsagePage"], *usage = pair[@"DeviceUsage"];
                if ([page isKindOfClass:NSNumber.class] && [usage isKindOfClass:NSNumber.class] &&
                    page.unsignedLongLongValue <= UINT16_MAX && usage.unsignedLongLongValue <= UINT16_MAX)
                    ut_mac_usage(context, interface, page.unsignedShortValue, usage.unsignedShortValue);
                else
                    ut_mac_usage(context, interface, 0, 0);
            }
        }
        NSData *report = property(service, @"ReportDescriptor");
        if ([report isKindOfClass:NSData.class] && report.length && report.length <= UINT16_MAX)
            ut_mac_descriptor(context, 0x22, 0, interface, report.bytes, report.length);
    }
    io_iterator_t children = 0;
    if (IORegistryEntryGetChildIterator(service, kIOServicePlane, &children) != KERN_SUCCESS)
        return false;
    io_service_t child;
    while ((child = IOIteratorNext(children))) {
        if (!IOObjectConformsTo(child, "IOUSBHostDevice") &&
            !inspect(context, child, interface, net, depth + 1)) complete = false;
        IOObjectRelease(child);
    }
    if (!IOIteratorIsValid(children)) complete = false;
    IOObjectRelease(children);
    return complete;
}

// IOUSBLib exposes cached configurations without opening the device. Taking an
// exclusive IOUSBHost client just to list a device could displace its driver.
static void configurations(void *context, io_service_t service, uint8_t count) {
    IOCFPlugInInterface **plugin = NULL;
    SInt32 score;
    if (IOCreatePlugInInterfaceForService(service, kIOUSBDeviceUserClientTypeID,
            kIOCFPlugInInterfaceID, &plugin, &score) != KERN_SUCCESS || !plugin) return;
    IOUSBDeviceInterface **device = NULL;
    HRESULT result = (*plugin)->QueryInterface(plugin,
        CFUUIDGetUUIDBytes(kIOUSBDeviceInterfaceID), (LPVOID *)&device);
    (*plugin)->Release(plugin);
    if (result || !device) return;
    size_t total = 0;
    for (unsigned i = 0; i < count; ++i) {
        IOUSBConfigurationDescriptorPtr config = NULL;
        if ((*device)->GetConfigurationDescriptorPtr(device, i, &config) != KERN_SUCCESS ||
            !config || config->bLength < 9 || config->wTotalLength < 9) break;
        total += config->wTotalLength;
        if (total > (1 << 20)) break;
        ut_mac_descriptor(context, 2, i, 0, (const uint8_t *)config, config->wTotalLength);
    }
    (*device)->Release(device);
}

static void readDevice(void *context, io_service_t service, uint64_t identity, uint32_t location) {
    CFMutableDictionaryRef raw = NULL;
    if (IORegistryEntryCreateCFProperties(service, &raw, NULL, 0) != KERN_SUCCESS) return;
    NSDictionary *values = CFBridgingRelease(raw);
    NSArray *keys = @[@"bcdUSB", @"bDeviceClass", @"bDeviceSubClass", @"bDeviceProtocol",
                      @"bMaxPacketSize0", @"idVendor", @"idProduct", @"bcdDevice", @"bNumConfigurations",
                      @"Device Speed"];
    for (NSString *key in keys)
        if (![values[key] isKindOfClass:NSNumber.class]) return;
    uint8_t header[18] = {18, 1};
    const uint8_t offsets[] = {2, 4, 5, 6, 7, 8, 10, 12, 17};
    for (unsigned i = 0; i < sizeof(offsets); i++) {
        uint16_t value = [values[keys[i]] unsignedShortValue];
        unsigned offset = offsets[i];
        header[offset] = value;
        if (offset == 2 || offset == 8 || offset == 10 || offset == 12) header[offset+1] = value >> 8;
    }
    static const uint32_t speeds[] = {1, 2, 3, 5, 6, 6};
    unsigned speed = [values[@"Device Speed"] unsignedIntValue];
    if (speed >= sizeof(speeds)/sizeof(*speeds)) return;
    NSString *label = values[@"USB Product Name"];
    if (![label isKindOfClass:NSString.class]) label = nil;
    NSNumber *address = values[@"kUSBAddress"] ?: values[@"USB Address"];
    if (![address isKindOfClass:NSNumber.class] || !address.unsignedIntValue || address.unsignedIntValue > 127)
        return;
    ut_mac_device(context, identity, location, address.unsignedIntValue, speeds[speed], header, label.UTF8String);
    configurations(context, service, header[17]);
    Network net = {};
    bool complete = inspect(context, service, -1, &net, 0);
    ut_mac_evidence(context, ancestry(service), complete, net.nic, net.ip, net.route);
}

int ut_mac_inventory(void *context, uint64_t target, uint32_t port) {
    @autoreleasepool {
        io_iterator_t services = 0;
        if (IOServiceGetMatchingServices(kIOMainPortDefault, IOServiceMatching("IOUSBHostDevice"),
                &services) != KERN_SUCCESS) return EIO;
        io_service_t service;
        while ((service = IOIteratorNext(services))) {
            @autoreleasepool {
                uint64_t identity = 0;
                NSNumber *location = property(service, @"locationID");
                if (IORegistryEntryGetRegistryEntryID(service, &identity) == KERN_SUCCESS &&
                    identity && (!target || identity == target) && [location isKindOfClass:NSNumber.class] &&
                    location.unsignedIntValue && (!port || location.unsignedIntValue == port))
                    readDevice(context, service, identity, location.unsignedIntValue);
                IOObjectRelease(service);
            }
        }
        bool valid = IOIteratorIsValid(services);
        IOObjectRelease(services);
        return valid ? 0 : EAGAIN;
    }
}

static void arrival(void *context, io_iterator_t iterator) {
    io_service_t service;
    while ((service = IOIteratorNext(iterator))) {
        IOObjectRelease(service);
        ut_mac_arrived(context);
    }
}

// The run loop and callback context share a thread. Drain existing matches
// before announcing readiness so a fast bootloader transition cannot be missed.
void ut_mac_monitor(void *context) {
    @autoreleasepool {
        IONotificationPortRef port = IONotificationPortCreate(kIOMainPortDefault);
        if (!port) return;
        CFRunLoopSourceRef source = IONotificationPortGetRunLoopSource(port);
        io_iterator_t iterator = 0;
        if (source && IOServiceAddMatchingNotification(port, kIOFirstMatchNotification,
                IOServiceMatching("IOUSBHostDevice"), arrival, context, &iterator) == KERN_SUCCESS) {
            CFRunLoopAddSource(CFRunLoopGetCurrent(), source, kCFRunLoopDefaultMode);
            arrival(context, iterator);
            ut_mac_arrived(context);
            while (ut_mac_running(context)) {
                @autoreleasepool { CFRunLoopRunInMode(kCFRunLoopDefaultMode, 0.25, true); }
            }
            CFRunLoopRemoveSource(CFRunLoopGetCurrent(), source, kCFRunLoopDefaultMode);
            IOObjectRelease(iterator);
        }
        IONotificationPortDestroy(port);
    }
}
