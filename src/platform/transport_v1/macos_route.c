#include <Network/Network.h>
#include <dispatch/dispatch.h>
#include <errno.h>
#include <fcntl.h>
#include <mach/mach_time.h>
#include <net/if.h>
#include <net/if_dl.h>
#include <net/route.h>
#include <netinet/in.h>
#include <poll.h>
#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>
#include <stdlib.h>
#include <string.h>
#include <sys/event.h>
#include <sys/socket.h>
#include <unistd.h>

struct rd_address {
    uint8_t family;
    uint8_t bytes[16];
    uint32_t scope;
};

struct rd_route {
    uint32_t interface;
    struct rd_address prefix;
    struct rd_address source;
    struct rd_address gateway;
    uint8_t bits;
    uint8_t via_gateway;
};

struct rd_monitor {
    nw_path_monitor_t monitor;
    dispatch_queue_t queue;
    dispatch_semaphore_t cancelled;
};

struct rd_monitor *rd_route_monitor_start(void *context, void (*update)(void *)) {
    if (!__builtin_available(macOS 10.14, *)) {
        errno = ENOTSUP;
        return NULL;
    }
    struct rd_monitor *owner = calloc(1, sizeof(*owner));
    if (!owner) {
        return NULL;
    }
    dispatch_queue_t queue = dispatch_queue_create("org.rustdesk.route-observer", DISPATCH_QUEUE_SERIAL);
    dispatch_semaphore_t cancelled = dispatch_semaphore_create(0);
    nw_path_monitor_t monitor = nw_path_monitor_create();
    if (!queue || !cancelled || !monitor) {
        if (monitor) nw_release(monitor);
        if (cancelled) dispatch_release(cancelled);
        if (queue) dispatch_release(queue);
        free(owner);
        errno = ENOMEM;
        return NULL;
    }

    owner->monitor = monitor;
    owner->queue = queue;
    owner->cancelled = cancelled;
    nw_path_monitor_set_queue(monitor, queue);
    nw_path_monitor_set_cancel_handler(monitor, ^{
        dispatch_semaphore_signal(cancelled);
    });
    nw_path_monitor_set_update_handler(monitor, ^(nw_path_t path) {
        (void)path;
        update(context);
    });
    nw_path_monitor_start(monitor);
    return owner;
}

void rd_route_monitor_stop(struct rd_monitor *owner) {
    if (__builtin_available(macOS 10.14, *)) {
        nw_path_monitor_cancel(owner->monitor);
        dispatch_semaphore_wait(owner->cancelled, DISPATCH_TIME_FOREVER);
        dispatch_sync(owner->queue, ^{});
        nw_release(owner->monitor);
        dispatch_release(owner->cancelled);
        dispatch_release(owner->queue);
        free(owner);
    }
}

static int fd_flags(int fd, bool nonblocking) {
    if (fd < 0) return -1;
    if (fcntl(fd, F_SETFD, FD_CLOEXEC) == 0 &&
        (!nonblocking || fcntl(fd, F_SETFL, O_NONBLOCK) == 0)) {
        return fd;
    }
    int error = errno;
    close(fd);
    errno = error;
    return -1;
}

int rd_route_open(void) {
    return fd_flags(socket(PF_ROUTE, SOCK_RAW, AF_UNSPEC), true);
}

int rd_route_udp_bind(uint8_t family) {
    int fd = fd_flags(socket(family, SOCK_DGRAM, IPPROTO_UDP), true);
    if (fd < 0) return -1;
    int result;
    if (family == AF_INET6) {
        int value = 1;
        struct sockaddr_in6 address = {.sin6_len = sizeof(address), .sin6_family = AF_INET6};
        result = setsockopt(fd, IPPROTO_IPV6, IPV6_V6ONLY, &value, sizeof(value));
        if (result == 0) result = bind(fd, (const struct sockaddr *)&address, sizeof(address));
    } else {
        struct sockaddr_in address = {.sin_len = sizeof(address), .sin_family = AF_INET};
        result = bind(fd, (const struct sockaddr *)&address, sizeof(address));
    }
    if (result == 0) return fd;
    int error = errno;
    close(fd);
    errno = error;
    return -1;
}

int rd_route_kqueue(int wake, int routes) {
    int fd = fd_flags(kqueue(), false);
    if (fd < 0) return -1;
    struct kevent registration[2];
    EV_SET(&registration[0], wake, EVFILT_READ, EV_ADD, 0, 0, NULL);
    EV_SET(&registration[1], routes, EVFILT_READ, EV_ADD, 0, 0, NULL);
    if (kevent(fd, registration, 2, NULL, 0, NULL) == 0) return fd;
    int error = errno;
    close(fd);
    errno = error;
    return -1;
}

int rd_route_timer(int queue, uint64_t ticks) {
    if (ticks > INTPTR_MAX) return EINVAL;
    struct kevent alarm;
    const uint32_t flags = NOTE_MACHTIME | NOTE_ABSOLUTE | NOTE_MACH_CONTINUOUS_TIME;
    EV_SET(&alarm, 1, EVFILT_TIMER, ticks ? EV_ADD | EV_ONESHOT : EV_DELETE,
           ticks ? flags : 0, (intptr_t)ticks, NULL);
    if (kevent(queue, &alarm, 1, NULL, 0, NULL) == 0) return 0;
    return errno == ENOENT && !ticks ? 0 : errno;
}

int rd_route_check_timer(uint64_t ticks) {
    int queue = fd_flags(kqueue(), false);
    if (queue < 0) return errno;
    int result = rd_route_timer(queue, ticks);
    if (!result) {
        const struct timespec timeout = {.tv_nsec = 100000000};
        struct kevent event;
        int count = kevent(queue, NULL, 0, &event, 1, &timeout);
        if (count == 0 || (count == 1 &&
                (event.flags & EV_ERROR || mach_continuous_time() < ticks))) {
            result = ENOTSUP;
        } else if (count < 0) {
            result = errno;
        }
    }
    close(queue);
    return result;
}

int rd_route_wait(int queue) {
    struct kevent event;
    int count;
    do {
        count = kevent(queue, NULL, 0, &event, 1, NULL);
    } while (count < 0 && errno == EINTR);
    if (count < 0) return errno;
    return (event.flags & (EV_ERROR | EV_EOF)) ? EIO : 0;
}

static bool address(const struct sockaddr *raw, struct rd_address *out) {
    if (!raw || raw->sa_len < 2) return false;
    *out = (struct rd_address){.family = raw->sa_family};
    if (raw->sa_family == AF_INET && raw->sa_len >= sizeof(struct sockaddr_in)) {
        struct sockaddr_in ip;
        memcpy(&ip, raw, sizeof(ip));
        memcpy(out->bytes, &ip.sin_addr, sizeof(ip.sin_addr));
        return true;
    }
    if (raw->sa_family == AF_INET6 && raw->sa_len >= sizeof(struct sockaddr_in6)) {
        struct sockaddr_in6 ip;
        memcpy(&ip, raw, sizeof(ip));
        memcpy(out->bytes, &ip.sin6_addr, sizeof(ip.sin6_addr));
        out->scope = ip.sin6_scope_id;
        if (IN6_IS_ADDR_LINKLOCAL(&ip.sin6_addr)) {
            uint32_t embedded_scope = ((uint32_t)out->bytes[2] << 8) | out->bytes[3];
            if (out->scope && embedded_scope && out->scope != embedded_scope) return false;
            if (!out->scope) out->scope = embedded_scope;
            out->bytes[2] = out->bytes[3] = 0;
        }
        return true;
    }
    return false;
}

static size_t aligned_size(size_t size) {
    return size ? (size + 3) & ~(size_t)3 : 4;
}

static bool sockaddrs(
    const uint8_t *pos, const uint8_t *end, int addrs, const struct sockaddr *out[RTAX_MAX]
) {
    if (addrs & ~((1 << RTAX_MAX) - 1)) return false;
    for (unsigned slot = 0; slot < RTAX_MAX; slot++) {
        if (!(addrs & (1 << slot))) continue;
        if (pos == end) return false;
        size_t remaining = end - pos;
        size_t aligned = aligned_size(pos[0]);
        if (pos[0] == remaining && !(addrs >> (slot + 1))) {
            aligned = remaining;
        }
        if (aligned > remaining) return false;
        out[slot] = (const struct sockaddr *)pos;
        pos += aligned;
    }
    return pos == end;
}

static bool route_fields(
    const uint8_t *message, const struct rt_msghdr *header, struct rd_route *route
) {
    const struct sockaddr *sa[RTAX_MAX] = {0};
    if (!sockaddrs(message + sizeof(*header), message + header->rtm_msglen, header->rtm_addrs, sa)
        || !address(sa[RTAX_DST], &route->prefix)) {
        return false;
    }
    route->interface = header->rtm_index;
    const unsigned width = route->prefix.family == AF_INET ? 4 : 16;
    const struct sockaddr *mask = sa[RTAX_NETMASK];
    if (header->rtm_flags & RTF_HOST) {
        route->bits = width * 8;
    } else if (mask) {
        unsigned offset = route->prefix.family == AF_INET
            ? offsetof(struct sockaddr_in, sin_addr) : offsetof(struct sockaddr_in6, sin6_addr);
        const uint8_t *data = (const uint8_t *)mask;
        bool saw_zero = false;
        for (unsigned i = 0; i < width; i++) {
            uint8_t byte = offset + i < mask->sa_len ? data[offset + i] : 0;
            route->prefix.bytes[i] &= byte;
            for (unsigned bit = 128; bit; bit >>= 1) {
                if (byte & bit) {
                    if (saw_zero) return false;
                    route->bits++;
                } else {
                    saw_zero = true;
                }
            }
        }
    } else {
        return false;
    }
    address(sa[RTAX_IFA], &route->source);
    if (sa[RTAX_IFP] && sa[RTAX_IFP]->sa_len >= offsetof(struct sockaddr_dl, sdl_type) &&
        sa[RTAX_IFP]->sa_family == AF_LINK) {
        uint16_t index;
        memcpy(&index, (const uint8_t *)sa[RTAX_IFP] + offsetof(struct sockaddr_dl, sdl_index),
               sizeof(index));
        if (route->interface && index != route->interface) return false;
        route->interface = index;
    }
    route->via_gateway = (header->rtm_flags & RTF_GATEWAY) != 0;
    if (route->via_gateway) address(sa[RTAX_GATEWAY], &route->gateway);
    return true;
}

enum {
    RD_HINT_LOOKUP = 1,
    RD_HINT_INTERFACE_DOWN,
    RD_HINT_ADDRESS_REMOVED,
    RD_HINT_ROUTE_CHANGED,
    RD_HINT_ROUTE_REMOVED,
    RD_HINT_GAP,
    RD_HINT_IGNORED,
};

#define RD_MESSAGE_SIZE 4096

static ssize_t recv_route(int fd, uint8_t *message) {
    struct iovec buffer = {.iov_base = message, .iov_len = RD_MESSAGE_SIZE};
    struct msghdr datagram = {.msg_iov = &buffer, .msg_iovlen = 1};
    ssize_t bytes = recvmsg(fd, &datagram, MSG_DONTWAIT);
    if (bytes >= 0 && (datagram.msg_flags & (MSG_TRUNC | MSG_CTRUNC))) {
        errno = EMSGSIZE;
        return -1;
    }
    return bytes;
}

static bool valid_message(const uint8_t *message, ssize_t bytes) {
    uint16_t length;
    if (bytes < 4) return false;
    memcpy(&length, message, sizeof(length));
    return length == bytes && message[2] == RTM_VERSION;
}

int rd_route_recv(int fd, struct rd_route *route) {
    _Alignas(uint64_t) uint8_t message[RD_MESSAGE_SIZE];
    ssize_t bytes = recv_route(fd, message);
    if (bytes < 0) {
        if (errno == EAGAIN || errno == EWOULDBLOCK) return 0;
        if (errno == ENOBUFS || errno == EMSGSIZE) return RD_HINT_GAP;
        if (errno == EINTR) return RD_HINT_IGNORED;
        return -1;
    }
    if (bytes == 0) return -1;
    if (!valid_message(message, bytes)) return RD_HINT_GAP;
    switch (message[3]) {
        case RTM_IFINFO:
        case RTM_IFINFO2: {
            struct if_msghdr header;
            const size_t fields = offsetof(struct if_msghdr, ifm_data);
            if (bytes < (ssize_t)fields) return RD_HINT_GAP;
            memcpy(&header, message, fields);
            route->interface = header.ifm_index;
            const int available = IFF_UP | IFF_RUNNING;
            return (header.ifm_flags & available) == available
                ? RD_HINT_LOOKUP : RD_HINT_INTERFACE_DOWN;
        }
        case RTM_NEWADDR:
            return RD_HINT_LOOKUP;
        case RTM_DELADDR: {
            struct ifa_msghdr header;
            if (bytes < (ssize_t)sizeof(header)) return RD_HINT_GAP;
            memcpy(&header, message, sizeof(header));
            const struct sockaddr *sa[RTAX_MAX] = {0};
            if (!sockaddrs(message + sizeof(header), message + bytes, header.ifam_addrs, sa)
                || !address(sa[RTAX_IFA], &route->source)) {
                return RD_HINT_GAP;
            }
            route->interface = header.ifam_index;
            return RD_HINT_ADDRESS_REMOVED;
        }
        case RTM_ADD:
        case RTM_CHANGE:
        case RTM_OLDADD:
        case RTM_OLDDEL:
        case RTM_DELETE:
        case RTM_REDIRECT: {
            struct rt_msghdr header;
            if (bytes < (ssize_t)sizeof(header)) return RD_HINT_GAP;
            memcpy(&header, message, sizeof(header));
            if (header.rtm_errno || (header.rtm_flags & RTF_LLINFO)) return RD_HINT_IGNORED;
            if (!route_fields(message, &header, route)) return RD_HINT_GAP;
            if (message[3] == RTM_DELETE || message[3] == RTM_OLDDEL) return RD_HINT_ROUTE_REMOVED;
            if (header.rtm_flags & (RTF_REJECT | RTF_BLACKHOLE | RTF_CONDEMNED)) {
                return RD_HINT_ROUTE_REMOVED;
            }
            return RD_HINT_ROUTE_CHANGED;
        }
        default:
            return RD_HINT_IGNORED;
    }
}

int rd_route_query(
    int fd, const struct rd_address *relay, uint16_t relay_port, int sequence,
    uint64_t deadline, bool (*cancelled)(const void *), const void *context,
    struct rd_route *route
) {
    struct {
        struct rt_msghdr header;
        uint8_t addrs[sizeof(struct sockaddr_in6) + sizeof(struct sockaddr_dl)];
    } request = {
        .header = {
            .rtm_version = RTM_VERSION,
            .rtm_type = RTM_GET,
            .rtm_addrs = RTA_DST | RTA_IFP,
            .rtm_seq = sequence,
        },
    };
    if (relay->scope != 0) {
        if (relay->scope > UINT16_MAX) return ENOTSUP;
        request.header.rtm_flags = RTF_IFSCOPE;
        request.header.rtm_index = (uint16_t)relay->scope;
    }
    size_t dest_len;
    if (relay->family == AF_INET) {
        struct sockaddr_in dest = {
            .sin_len = sizeof(dest), .sin_family = AF_INET, .sin_port = htons(relay_port),
        };
        memcpy(&dest.sin_addr, relay->bytes, sizeof(dest.sin_addr));
        memcpy(request.addrs, &dest, sizeof(dest));
        dest_len = sizeof(dest);
    } else {
        struct sockaddr_in6 dest = {
            .sin6_len = sizeof(dest), .sin6_family = AF_INET6,
            .sin6_port = htons(relay_port), .sin6_scope_id = relay->scope,
        };
        memcpy(&dest.sin6_addr, relay->bytes, sizeof(dest.sin6_addr));
        memcpy(request.addrs, &dest, sizeof(dest));
        dest_len = sizeof(dest);
    }
    struct sockaddr_dl interface = {.sdl_len = sizeof(interface), .sdl_family = AF_LINK};
    memcpy(request.addrs + dest_len, &interface, sizeof(interface));
    request.header.rtm_msglen = sizeof(request.header) + dest_len + sizeof(interface);
    if (cancelled(context)) return ECANCELED;
    if (mach_continuous_time() >= deadline) return ETIMEDOUT;
    ssize_t written = write(fd, &request, request.header.rtm_msglen);
    if (written < 0) return errno;
    if (written != request.header.rtm_msglen) return EIO;

    _Alignas(uint64_t) uint8_t message[RD_MESSAGE_SIZE];
    const pid_t pid = getpid();
    while (mach_continuous_time() < deadline) {
        if (cancelled(context)) return ECANCELED;
        struct pollfd incoming = {.fd = fd, .events = POLLIN};
        int ready = poll(&incoming, 1, 5);
        if (ready < 0 && errno != EINTR) return errno;
        if (ready <= 0) continue;
        if (incoming.revents & (POLLERR | POLLHUP | POLLNVAL)) return EIO;
        ssize_t bytes = recv_route(fd, message);
        if (bytes < 0 && (errno == EINTR || errno == EAGAIN || errno == EWOULDBLOCK)) continue;
        if (bytes < 0) return errno;
        struct rt_msghdr reply;
        if (bytes < (ssize_t)sizeof(reply) || !valid_message(message, bytes)) continue;
        memcpy(&reply, message, sizeof(reply));
        if (reply.rtm_type != RTM_GET || reply.rtm_pid != pid || reply.rtm_seq != sequence) continue;
        if (reply.rtm_errno) return reply.rtm_errno;
        const int forbidden = RTF_REJECT | RTF_BLACKHOLE | RTF_CONDEMNED;
        if (!(reply.rtm_flags & RTF_UP) || (reply.rtm_flags & forbidden)) return ENETUNREACH;
        if (!route_fields(message, &reply, route) || route->interface == 0 ||
            route->prefix.family != relay->family || route->source.family != relay->family ||
            (route->via_gateway && route->gateway.family != relay->family)) {
            return ENOTSUP;
        }
        return 0;
    }
    return ETIMEDOUT;
}
