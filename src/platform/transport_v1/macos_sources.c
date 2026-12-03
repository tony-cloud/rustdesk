#include <CoreFoundation/CoreFoundation.h>
#include <SystemConfiguration/SystemConfiguration.h>
#include <dispatch/dispatch.h>
#include <libproc.h>
#include <mach-o/dyld.h>
#include <stdbool.h>
#include <stdatomic.h>
#include <stdint.h>
#include <stdlib.h>
#include <sys/proc_info.h>
#include <sys/stat.h>
#include <unistd.h>

typedef void (*console_lost_fn)(void *);
typedef void (*console_drop_fn)(void *, bool);
typedef void (*console_uid_fn)(void *, uint32_t);

struct console_watch {
    _Atomic unsigned int refs;
    SCDynamicStoreRef store;
    CFStringRef key;
    dispatch_queue_t queue;
    console_lost_fn lost;
    console_drop_fn release;
    void *context;
    bool changed;
    bool scheduled;
    bool cleanup_failed;
};

bool tcdesk_console_transition(bool has_keys, bool has_console_key) {
    return !has_keys || has_console_key;
}

static const void *console_retain(const void *context) {
    struct console_watch *watch = (void *)context;
    atomic_fetch_add(&watch->refs, 1);
    return context;
}

static void console_release(const void *context) {
    struct console_watch *watch = (void *)context;
    if (atomic_fetch_sub(&watch->refs, 1) != 1) return;
    if (watch->key) CFRelease(watch->key);
    if (watch->queue) dispatch_release(watch->queue);
    watch->release(watch->context, watch->cleanup_failed);
    free(watch);
}

static void console_changed(SCDynamicStoreRef store, CFArrayRef keys, void *context) {
    (void)store;
    struct console_watch *watch = context;
    const CFIndex count = keys ? CFArrayGetCount(keys) : 0;
    const bool has_console_key = count > 0 &&
        CFArrayContainsValue(keys, CFRangeMake(0, count), watch->key);
    if (tcdesk_console_transition(count > 0, has_console_key)) {
        watch->changed = true;
        watch->lost(watch->context);
    }
}

void tcdesk_console_watch_close(struct console_watch *watch) {
    dispatch_async(dispatch_get_global_queue(QOS_CLASS_UTILITY, 0), ^{
        if (watch->scheduled) {
            watch->cleanup_failed = !SCDynamicStoreSetDispatchQueue(watch->store, NULL);
            dispatch_sync(watch->queue, ^{});
        }
        if (watch->store) CFRelease(watch->store);
        console_release(watch);
    });
}

struct console_watch *tcdesk_console_watch_open(console_lost_fn lost, console_drop_fn release, void *context) {
    struct console_watch *watch = calloc(1, sizeof(*watch));
    if (!watch) {
        release(context, false);
        return NULL;
    }
    atomic_init(&watch->refs, 1);
    watch->lost = lost;
    watch->release = release;
    watch->context = context;
    SCDynamicStoreContext options = { .info = watch, .retain = console_retain, .release = console_release };
    watch->store = SCDynamicStoreCreate(NULL, CFSTR("TcDesk Desktop"), console_changed, &options);
    watch->key = SCDynamicStoreKeyCreateConsoleUser(NULL);
    if (!watch->store || !watch->key) goto fail;
    const void *key = watch->key;
    CFArrayRef keys = CFArrayCreate(NULL, &key, 1, &kCFTypeArrayCallBacks);
    if (!keys) goto fail;
    bool registered = SCDynamicStoreSetNotificationKeys(watch->store, keys, NULL);
    CFRelease(keys);
    if (!registered) goto fail;
    watch->queue = dispatch_queue_create("com.tcdesk.desktop.console", DISPATCH_QUEUE_SERIAL);
    if (!watch->queue) goto fail;
    watch->scheduled = SCDynamicStoreSetDispatchQueue(watch->store, watch->queue);
    if (!watch->scheduled) goto fail;
    return watch;
fail:
    tcdesk_console_watch_close(watch);
    return NULL;
}

static uint32_t console_uid(struct console_watch *watch) {
    if (watch->changed) return 0;
    uid_t current = 0;
    struct stat console;
    CFStringRef user = SCDynamicStoreCopyConsoleUser(watch->store, &current, NULL);
    if (!user) return 0;
    bool qualified = CFStringGetLength(user) > 0 && !CFEqual(user, CFSTR("loginwindow")) &&
        current != 0 && stat("/dev/console", &console) == 0 && console.st_uid == current;
    CFRelease(user);
    return qualified ? current : 0;
}

void tcdesk_console_watch_request_uid(struct console_watch *watch, console_uid_fn reply, void *context) {
    dispatch_async(watch->queue, ^{
        reply(context, console_uid(watch));
    });
}

bool tcdesk_running_executable_matches(uint64_t device, uint64_t inode) {
    const struct mach_header *image = _dyld_get_image_header(0);
    struct proc_regionwithpathinfo info = {0};
    if (!image || proc_pidinfo(getpid(), PROC_PIDREGIONPATHINFO, (uintptr_t)image,
                             &info, sizeof(info)) != sizeof(info)) return false;
    const struct vinfo_stat *stat = &info.prp_vip.vip_vi.vi_stat;
    return stat->vst_dev == device && stat->vst_ino == inode;
}
