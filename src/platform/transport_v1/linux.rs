use super::{
    observer::{bounded_query, check_query_live, Query, QueryResult, WorkerError},
    BootInstant, Hint, IdentifiedRoute, Prefix, RouteError, RouteIdentity, RouteKey, RouteNextHop,
    ScopedIp,
};
use hbb_common::libc;
use std::{
    io,
    mem::{size_of, zeroed},
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, UdpSocket},
    os::{
        fd::{AsRawFd, FromRawFd, OwnedFd, RawFd},
        unix::net::UnixDatagram,
    },
    sync::{atomic::AtomicBool, Arc},
};

const NS_PER_SECOND: u64 = 1_000_000_000;
const DATAGRAM_SIZE: usize = 64 * 1024;
const DRAIN_LIMIT: usize = 32;
const QUERY_POLL_MS: libc::c_int = 5;
const NETLINK_HEADER: usize = 16;
const ATTR_HEADER: usize = 4;
const ROUTE_HEADER: usize = 12;
const LINK_HEADER: usize = 16;
const ADDRESS_HEADER: usize = 8;

// These Linux UAPI values are unavailable in the minimum libc bindings.
const RTM_F_LOOKUP_TABLE: u32 = 0x1000;
const RTM_F_FIB_MATCH: u32 = 0x2000;
const RTM_NEWNEXTHOP: u16 = 104;
const RTM_DELNEXTHOP: u16 = 105;
const RTM_NEWNEXTHOPBUCKET: u16 = 116;
const RTM_DELNEXTHOPBUCKET: u16 = 117;
const RTA_VIA: u16 = 18;
const RTA_NEWDST: u16 = 19;
const RTA_ENCAP_TYPE: u16 = 21;
const RTA_ENCAP: u16 = 22;
const RTA_UID: u16 = 25;
const RTA_IP_PROTO: u16 = 27;
const RTA_SPORT: u16 = 28;
const RTA_DPORT: u16 = 29;
const RTA_NH_ID: u16 = 30;
const NLA_TYPE_MASK: u16 = 0x3fff;

pub(super) fn supports_relay(relay: SocketAddr) -> bool {
    if relay.port() == 0 || relay.ip().is_unspecified() || relay.ip().is_multicast() {
        return false;
    }
    match relay {
        SocketAddr::V4(relay) => !relay.ip().is_broadcast(),
        SocketAddr::V6(relay) => {
            relay.ip().to_ipv4_mapped().is_none()
                && relay.flowinfo() == 0
                && (link_local(relay.ip()) == (relay.scope_id() != 0))
                && relay.scope_id() <= i32::MAX as u32
        }
    }
}

fn link_local(ip: &Ipv6Addr) -> bool {
    ip.segments()[0] & 0xffc0 == 0xfe80
}

fn scoped(ip: IpAddr, interface: u32) -> ScopedIp {
    let scope = match ip {
        IpAddr::V6(ip) if link_local(&ip) => interface,
        _ => 0,
    };
    ScopedIp { ip, scope }
}

pub(super) fn now() -> Result<BootInstant, RouteError> {
    let mut value = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    if unsafe { libc::clock_gettime(libc::CLOCK_BOOTTIME, &mut value) } != 0 {
        return Err(RouteError::Clock);
    }
    let secs = u64::try_from(value.tv_sec).map_err(|_| RouteError::Clock)?;
    let nanos = u64::try_from(value.tv_nsec).map_err(|_| RouteError::Clock)?;
    if nanos >= NS_PER_SECOND {
        return Err(RouteError::Clock);
    }
    secs.checked_mul(NS_PER_SECOND)
        .and_then(|secs| secs.checked_add(nanos))
        .map(BootInstant)
        .ok_or(RouteError::Clock)
}

pub(super) struct NativeObserver {
    wake: UnixDatagram,
    events: OwnedFd,
    timer: OwnedFd,
    events_buf: Vec<u8>,
    event_offset: usize,
    event_len: usize,
    event_at: BootInstant,
}

impl NativeObserver {
    pub(super) fn start(
        wake: UnixDatagram,
        _callback_writer: UnixDatagram,
    ) -> Result<Self, WorkerError> {
        let groups = [
            libc::RTNLGRP_LINK,
            libc::RTNLGRP_IPV4_IFADDR,
            libc::RTNLGRP_IPV6_IFADDR,
            libc::RTNLGRP_IPV4_ROUTE,
            libc::RTNLGRP_IPV6_ROUTE,
            libc::RTNLGRP_IPV4_RULE,
            libc::RTNLGRP_IPV6_RULE,
            libc::RTNLGRP_NEXTHOP,
        ]
        .into_iter()
        .fold(0, |mask, group| mask | (1u32 << (group - 1)));
        let events = netlink(groups).map_err(|_| WorkerError::Unavailable)?;
        RouteQuery::open()?;
        let timer = new_fd(unsafe {
            libc::timerfd_create(libc::CLOCK_BOOTTIME, libc::TFD_CLOEXEC | libc::TFD_NONBLOCK)
        })
        .map_err(|_| WorkerError::Alarm)?;
        let event_at = now().map_err(|_| WorkerError::Clock)?;
        let owner = Self {
            wake,
            events,
            timer,
            events_buf: vec![0; DATAGRAM_SIZE],
            event_offset: 0,
            event_len: 0,
            event_at,
        };
        owner.arm(None)?;
        Ok(owner)
    }

    pub(super) fn drain(
        &mut self,
        mut emit: impl FnMut(Hint, BootInstant),
    ) -> Result<bool, WorkerError> {
        for _ in 0..DRAIN_LIMIT {
            match self.wake.recv(&mut [0]) {
                Ok(_) => {}
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => break,
                Err(_) => return Err(WorkerError::Unavailable),
            }
        }

        for _ in 0..DRAIN_LIMIT {
            if self.event_offset == self.event_len {
                match recv_netlink(self.events.as_raw_fd(), &mut self.events_buf) {
                    Ok(Datagram::Kernel { len, .. }) => {
                        self.event_offset = 0;
                        self.event_len = len;
                        self.event_at = now().map_err(|_| WorkerError::Clock)?;
                    }
                    Ok(Datagram::Gap) => {
                        emit(Hint::Gap, now().map_err(|_| WorkerError::Clock)?);
                        continue;
                    }
                    Ok(Datagram::Other) => continue,
                    Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                    Err(error) if error.kind() == io::ErrorKind::WouldBlock => return Ok(false),
                    Err(_) => return Err(WorkerError::Unavailable),
                }
            }
            let mut pending = &self.events_buf[self.event_offset..self.event_len];
            let hint = match take_message(&mut pending) {
                Ok(message) => {
                    self.event_offset = self.event_len - pending.len();
                    classify(message).unwrap_or(Some(Hint::Gap))
                }
                Err(_) => {
                    self.event_offset = self.event_len;
                    Some(Hint::Gap)
                }
            };
            if let Some(hint) = hint {
                emit(hint, self.event_at);
            }
        }
        Ok(true)
    }

    fn arm(&self, deadline: Option<BootInstant>) -> Result<(), WorkerError> {
        // A zero it_value disarms timerfd, so retain an absolute wake for instant zero.
        let nanos = deadline.map_or(0, |when| when.0.max(1));
        let spec = libc::itimerspec {
            it_interval: libc::timespec {
                tv_sec: 0,
                tv_nsec: 0,
            },
            it_value: libc::timespec {
                tv_sec: libc::time_t::try_from(nanos / NS_PER_SECOND)
                    .map_err(|_| WorkerError::Alarm)?,
                tv_nsec: (nanos % NS_PER_SECOND) as _,
            },
        };
        cvt(unsafe {
            libc::timerfd_settime(
                self.timer.as_raw_fd(),
                libc::TFD_TIMER_ABSTIME,
                &spec,
                std::ptr::null_mut(),
            )
        })
        .map_err(|_| WorkerError::Alarm)?;
        Ok(())
    }

    pub(super) fn wait(&mut self, deadline: Option<BootInstant>) -> Result<(), WorkerError> {
        self.arm(deadline)?;
        let mut fds = [
            poll_fd(self.events.as_raw_fd()),
            poll_fd(self.wake.as_raw_fd()),
            poll_fd(self.timer.as_raw_fd()),
        ];
        match poll(&mut fds, -1) {
            Err(error) if error.kind() == io::ErrorKind::Interrupted => return Ok(()),
            Err(_) => return Err(WorkerError::Unavailable),
            Ok(()) => {}
        }
        let closed = libc::POLLHUP | libc::POLLNVAL;
        if fds[2].revents & (closed | libc::POLLERR) != 0 {
            return Err(WorkerError::Alarm);
        }
        // POLLERR on NETLINK_ROUTE can be ENOBUFS, which drain reports as a gap.
        if (fds[0].revents & closed) != 0 || fds[1].revents & (closed | libc::POLLERR) != 0 {
            return Err(WorkerError::Unavailable);
        }
        if fds[2].revents & libc::POLLIN != 0 {
            let mut expirations = [0u8; 8];
            match cvt(unsafe {
                libc::read(
                    self.timer.as_raw_fd(),
                    expirations.as_mut_ptr().cast(),
                    expirations.len(),
                )
            }) {
                Ok(8) => {}
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                _ => return Err(WorkerError::Alarm),
            }
        }
        Ok(())
    }

    pub(super) fn query(
        &mut self,
        relay: SocketAddr,
        query: Query,
        cancelled: &Arc<AtomicBool>,
    ) -> QueryResult {
        if !supports_relay(relay) {
            return Err(RouteError::Unsupported);
        }
        // Sending to rtnetlink can take kernel routing locks synchronously.
        bounded_query(cancelled, move |deadline, cancelled| {
            look_up(relay, query, deadline, cancelled)
        })
    }
}

fn look_up(
    relay: SocketAddr,
    query: Query,
    deadline: BootInstant,
    cancelled: &AtomicBool,
) -> QueryResult {
    let mut netlink = RouteQuery::open()?;
    check_query_live(deadline, cancelled)?;
    let (port, socket) = match query {
        Query::Inspect(0) => return Err(RouteError::Unsupported),
        Query::Inspect(port) => (port, None),
        Query::Select => {
            let socket = wildcard_socket(relay).map_err(RouteError::Socket)?;
            let local = socket.local_addr().map_err(RouteError::Socket)?;
            if !local.ip().is_unspecified() || local.is_ipv4() != relay.is_ipv4() {
                return Err(RouteError::Unsupported);
            }
            require_default_context(&socket, relay)?;
            (local.port(), Some(socket))
        }
    };
    // Linux uses the filesystem UID when creating a socket. An invalid UID
    // reads that credential without changing it.
    let uid = unsafe { libc::setfsuid(libc::uid_t::MAX) } as libc::uid_t;
    if uid == libc::uid_t::MAX {
        return Err(RouteError::Unsupported);
    }
    let resolved = netlink.route(relay, port, uid, false, deadline, cancelled)?;
    let matched = netlink.route(relay, port, uid, true, deadline, cancelled)?;
    let route = resolve(relay, resolved, matched)?;
    if netlink.link(route.key.interface, deadline, cancelled)?.down {
        return Err(RouteError::NoRoute);
    }
    if route.identity.interface != route.key.interface {
        netlink.link(route.identity.interface, deadline, cancelled)?;
    }
    Ok((route, port, socket))
}

fn wildcard_socket(relay: SocketAddr) -> io::Result<UdpSocket> {
    if relay.is_ipv4() {
        let socket = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0))?;
        socket.set_nonblocking(true)?;
        return Ok(socket);
    }
    let fd = new_fd(unsafe {
        libc::socket(
            libc::AF_INET6,
            libc::SOCK_DGRAM | libc::SOCK_CLOEXEC | libc::SOCK_NONBLOCK,
            libc::IPPROTO_UDP,
        )
    })?;
    set_option(fd.as_raw_fd(), libc::IPPROTO_IPV6, libc::IPV6_V6ONLY, 1)?;
    let addr = libc::sockaddr_in6 {
        sin6_family: libc::AF_INET6 as _,
        sin6_port: 0,
        sin6_flowinfo: 0,
        sin6_addr: libc::in6_addr { s6_addr: [0; 16] },
        sin6_scope_id: 0,
    };
    cvt(unsafe {
        libc::bind(
            fd.as_raw_fd(),
            (&addr as *const libc::sockaddr_in6).cast(),
            size_of::<libc::sockaddr_in6>() as _,
        )
    })?;
    Ok(UdpSocket::from(fd))
}

fn require_default_context(socket: &UdpSocket, relay: SocketAddr) -> Result<(), RouteError> {
    let fd = socket.as_raw_fd();
    let mut device = [0u8; libc::IFNAMSIZ];
    let mut len = device.len() as libc::socklen_t;
    cvt(unsafe {
        libc::getsockopt(
            fd,
            libc::SOL_SOCKET,
            libc::SO_BINDTODEVICE,
            device.as_mut_ptr().cast(),
            &mut len,
        )
    })
    .map_err(RouteError::Socket)?;
    let (level, traffic_class) = if relay.is_ipv4() {
        (libc::IPPROTO_IP, libc::IP_TOS)
    } else {
        (libc::IPPROTO_IPV6, libc::IPV6_TCLASS)
    };
    if len != 0
        || get_option(fd, libc::SOL_SOCKET, libc::SO_MARK).map_err(RouteError::Socket)? != 0
        || get_option(fd, level, traffic_class).map_err(RouteError::Socket)? != 0
    {
        return Err(RouteError::Unsupported);
    }
    Ok(())
}

struct RouteQuery {
    fd: OwnedFd,
    port_id: u32,
    sequence: u32,
    buf: Vec<u8>,
}

impl RouteQuery {
    fn open() -> Result<Self, WorkerError> {
        let fd = netlink(0).map_err(|_| WorkerError::Unavailable)?;
        // Strict checking makes kernels that cannot consume every flow field fail the request.
        set_option(
            fd.as_raw_fd(),
            libc::SOL_NETLINK,
            libc::NETLINK_GET_STRICT_CHK,
            1,
        )
        .map_err(|error| match error.raw_os_error() {
            Some(libc::ENOPROTOOPT | libc::EINVAL) => WorkerError::Unsupported,
            _ => WorkerError::Unavailable,
        })?;
        let mut addr = netlink_addr(0);
        let mut len = size_of::<libc::sockaddr_nl>() as libc::socklen_t;
        cvt(unsafe {
            libc::getsockname(
                fd.as_raw_fd(),
                (&mut addr as *mut libc::sockaddr_nl).cast(),
                &mut len,
            )
        })
        .map_err(|_| WorkerError::Unavailable)?;
        if len as usize != size_of::<libc::sockaddr_nl>()
            || i32::from(addr.nl_family) != libc::AF_NETLINK
            || addr.nl_pid == 0
        {
            return Err(WorkerError::Unavailable);
        }
        Ok(Self {
            fd,
            port_id: addr.nl_pid,
            sequence: 0,
            buf: vec![0; DATAGRAM_SIZE],
        })
    }

    fn route(
        &mut self,
        relay: SocketAddr,
        port: u16,
        uid: libc::uid_t,
        fib_match: bool,
        deadline: BootInstant,
        cancelled: &AtomicBool,
    ) -> Result<RouteMessage, RouteError> {
        let mut request = vec![0; NETLINK_HEADER + ROUTE_HEADER];
        let mut flags = if fib_match { RTM_F_FIB_MATCH } else { 0 };
        if relay.is_ipv4() {
            flags |= RTM_F_LOOKUP_TABLE;
        }
        request[NETLINK_HEADER + 8..NETLINK_HEADER + 12].copy_from_slice(&flags.to_ne_bytes());
        match relay {
            SocketAddr::V4(relay) => {
                request[NETLINK_HEADER] = libc::AF_INET as u8;
                request[NETLINK_HEADER + 1] = 32;
                push_attr(&mut request, libc::RTA_DST, &relay.ip().octets());
            }
            SocketAddr::V6(relay) => {
                request[NETLINK_HEADER] = libc::AF_INET6 as u8;
                request[NETLINK_HEADER + 1] = 128;
                push_attr(&mut request, libc::RTA_DST, &relay.ip().octets());
                if relay.scope_id() != 0 {
                    push_attr(&mut request, libc::RTA_OIF, &relay.scope_id().to_ne_bytes());
                }
            }
        }
        push_attr(&mut request, RTA_UID, &uid.to_ne_bytes());
        push_attr(&mut request, libc::RTA_MARK, &0u32.to_ne_bytes());
        push_attr(&mut request, RTA_IP_PROTO, &[libc::IPPROTO_UDP as u8]);
        push_attr(&mut request, RTA_SPORT, &port.to_be_bytes());
        push_attr(&mut request, RTA_DPORT, &relay.port().to_be_bytes());

        let reply = self.request(
            &mut request,
            libc::RTM_GETROUTE,
            libc::RTM_NEWROUTE,
            deadline,
            cancelled,
        )?;
        RouteMessage::parse(reply).map_err(|_| RouteError::Transient)
    }

    fn link(
        &mut self,
        interface: u32,
        deadline: BootInstant,
        cancelled: &AtomicBool,
    ) -> Result<LinkMessage, RouteError> {
        let mut request = [0; NETLINK_HEADER + LINK_HEADER];
        request[NETLINK_HEADER + 4..NETLINK_HEADER + 8].copy_from_slice(&interface.to_ne_bytes());
        let reply = self.request(
            &mut request,
            libc::RTM_GETLINK,
            libc::RTM_NEWLINK,
            deadline,
            cancelled,
        )?;
        let link = LinkMessage::parse(reply).map_err(|_| RouteError::Transient)?;
        if interface != link.interface {
            return Err(RouteError::Transient);
        }
        if link.unsupported {
            return Err(RouteError::Unsupported);
        }
        Ok(link)
    }

    fn request(
        &mut self,
        request: &mut [u8],
        kind: u16,
        response: u16,
        deadline: BootInstant,
        cancelled: &AtomicBool,
    ) -> Result<&[u8], RouteError> {
        self.sequence = self.sequence.wrapping_add(1).max(1);
        let sequence = self.sequence;
        let len = request.len() as u32;
        request[..4].copy_from_slice(&len.to_ne_bytes());
        request[4..6].copy_from_slice(&kind.to_ne_bytes());
        request[6..8].copy_from_slice(&(libc::NLM_F_REQUEST as u16).to_ne_bytes());
        request[8..12].copy_from_slice(&sequence.to_ne_bytes());
        request[12..16].copy_from_slice(&self.port_id.to_ne_bytes());
        check_query_live(deadline, cancelled)?;
        let kernel = netlink_addr(0);
        let sent = cvt(unsafe {
            libc::sendto(
                self.fd.as_raw_fd(),
                request.as_ptr().cast(),
                request.len(),
                0,
                (&kernel as *const libc::sockaddr_nl).cast(),
                size_of::<libc::sockaddr_nl>() as _,
            )
        })
        .map_err(query_io_error)?;
        if sent as usize != request.len() {
            return Err(RouteError::Transient);
        }

        loop {
            check_query_live(deadline, cancelled)?;
            match recv_netlink(self.fd.as_raw_fd(), &mut self.buf) {
                Ok(Datagram::Kernel { len, groups: 0 }) => {
                    if let Some(range) =
                        match_reply(&self.buf[..len], self.port_id, sequence, kind, response)?
                    {
                        return Ok(&self.buf[range]);
                    }
                }
                Ok(Datagram::Gap) => return Err(RouteError::Transient),
                Ok(_) => {}
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                    match poll(&mut [poll_fd(self.fd.as_raw_fd())], QUERY_POLL_MS) {
                        Ok(()) => {}
                        Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                        Err(error) => return Err(query_io_error(error)),
                    }
                }
                Err(error) => return Err(query_io_error(error)),
            }
        }
    }
}

fn query_io_error(error: io::Error) -> RouteError {
    match error.raw_os_error() {
        Some(
            libc::ENETUNREACH
            | libc::EHOSTUNREACH
            | libc::ENETDOWN
            | libc::ENODEV
            | libc::EADDRNOTAVAIL,
        ) => RouteError::NoRoute,
        Some(libc::EACCES | libc::EPERM) => RouteError::PolicyDenied,
        Some(libc::ENOBUFS | libc::EAGAIN | libc::EINTR) => RouteError::Transient,
        Some(libc::EINVAL | libc::EOPNOTSUPP | libc::EAFNOSUPPORT) => RouteError::Unsupported,
        _ => RouteError::Socket(error),
    }
}

fn match_reply(
    bytes: &[u8],
    port_id: u32,
    sequence: u32,
    request: u16,
    response: u16,
) -> Result<Option<std::ops::Range<usize>>, RouteError> {
    let mut pending = bytes;
    let mut reply = None;
    while !pending.is_empty() {
        let start = bytes.len() - pending.len() + NETLINK_HEADER;
        let message = take_message(&mut pending).map_err(|_| RouteError::Transient)?;
        if message.kind == libc::NLMSG_OVERRUN as u16 {
            return Err(RouteError::Transient);
        }
        if message.port_id != port_id || message.sequence != sequence {
            continue;
        }
        if message.flags & (libc::NLM_F_MULTI | libc::NLM_F_DUMP_INTR) as u16 != 0
            || reply.is_some()
        {
            return Err(RouteError::Transient);
        }
        if message.kind == libc::NLMSG_ERROR as u16 {
            let (errno, original) = parse_error(message.body).map_err(|_| RouteError::Transient)?;
            if original != (request, sequence, port_id) || errno >= 0 {
                return Err(RouteError::Transient);
            }
            let errno = errno.checked_neg().ok_or(RouteError::Transient)?;
            return Err(query_io_error(io::Error::from_raw_os_error(errno)));
        }
        if message.kind != response {
            return Err(RouteError::Transient);
        }
        reply = Some(start..start + message.body.len());
    }
    Ok(reply)
}

fn parse_error(bytes: &[u8]) -> Parsed<(i32, (u16, u32, u32))> {
    let errno = i32::from_ne_bytes(read_bytes(bytes, 0)?);
    if u32_at(bytes, 4)? < NETLINK_HEADER as u32 {
        return Err(Malformed);
    }
    Ok((
        errno,
        (u16_at(bytes, 8)?, u32_at(bytes, 12)?, u32_at(bytes, 16)?),
    ))
}

fn resolve(
    relay: SocketAddr,
    resolved: RouteMessage,
    matched: RouteMessage,
) -> Result<IdentifiedRoute, RouteError> {
    let destination = relay.ip();
    let width = if relay.is_ipv4() { 32 } else { 128 };
    if resolved.prefix.bits != width
        || resolved.prefix.ip != destination
        || !matched.prefix.covers(destination)
    {
        return Err(RouteError::Transient);
    }
    if resolved.unsupported || matched.unsupported || matched.source_prefix != 0 {
        return Err(RouteError::Unsupported);
    }
    if !resolved.usable() || !matched.usable() {
        return Err(RouteError::NoRoute);
    }
    if matched.flags & libc::RTM_F_CLONED != 0 || matched.table.is_none() {
        return Err(RouteError::Unsupported);
    }
    let interface = resolved.interface.ok_or(RouteError::NoRoute)?;
    let source = resolved.source.ok_or(RouteError::NoRoute)?;
    if source.is_unspecified() || source.is_multicast() {
        return Err(RouteError::NoRoute);
    }
    let scope = match relay {
        SocketAddr::V4(_) => 0,
        SocketAddr::V6(relay) => relay.scope_id(),
    };
    let source = scoped(source, interface);
    if (scope != 0 && scope != interface) || source.scope != scope {
        return Err(RouteError::Unsupported);
    }
    let next_hop = resolved.next_hop(interface);
    let matched_interface = matched.interface.ok_or(RouteError::Unsupported)?;
    // IPv4 local output uses loopback while the FIB entry belongs to the
    // interface that owns the destination address.
    let local_delivery = relay.is_ipv4()
        && resolved.kind == libc::RTN_LOCAL
        && matched.kind == libc::RTN_LOCAL
        && next_hop == RouteNextHop::Direct;
    if resolved.table != matched.table
        || (matched_interface != interface && !local_delivery)
        || matched.next_hop(matched_interface) != next_hop
    {
        return Err(RouteError::Unsupported);
    }
    let key = RouteKey {
        relay,
        source,
        interface,
        next_hop,
        table: resolved.table,
    };
    Ok(IdentifiedRoute {
        key,
        identity: RouteIdentity {
            prefix: matched.prefix,
            interface: matched_interface,
            next_hop: Some(next_hop),
            table: matched.table,
        },
    })
}

fn classify(message: Message<'_>) -> Parsed<Option<Hint>> {
    let hint = match message.kind {
        kind if kind == libc::NLMSG_OVERRUN as u16 || kind == libc::NLMSG_ERROR as u16 => Hint::Gap,
        libc::RTM_NEWLINK | libc::RTM_DELLINK => {
            let link = LinkMessage::parse(message.body)?;
            if message.kind == libc::RTM_DELLINK || link.down {
                Hint::InterfaceDown(link.interface)
            } else {
                Hint::Lookup
            }
        }
        libc::RTM_NEWADDR | libc::RTM_DELADDR => {
            let header = message.body.get(..ADDRESS_HEADER).ok_or(Malformed)?;
            let Some(family) = Family::parse(header[0]) else {
                return Ok(None);
            };
            let interface = positive_index(u32_at(header, 4)?)?;
            let mut local = None;
            let mut address = None;
            let mut flags = u32::from(header[2]);
            for_attrs(&message.body[ADDRESS_HEADER..], |kind, value| {
                match kind {
                    libc::IFA_LOCAL => put_once(&mut local, family.address(value)?)?,
                    libc::IFA_ADDRESS => put_once(&mut address, family.address(value)?)?,
                    libc::IFA_FLAGS => flags = u32_at_exact(value)?,
                    _ => {}
                }
                Ok(())
            })?;
            if message.kind == libc::RTM_DELADDR || flags & libc::IFA_F_DADFAILED != 0 {
                let source = scoped(local.or(address).ok_or(Malformed)?, interface);
                Hint::AddressRemoved { interface, source }
            } else {
                Hint::Lookup
            }
        }
        libc::RTM_NEWROUTE | libc::RTM_DELROUTE => {
            let header = message.body.get(..ROUTE_HEADER).ok_or(Malformed)?;
            if Family::parse(header[0]).is_none() {
                return Ok(None);
            }
            let route = RouteMessage::parse(message.body)?;
            match route.interface {
                Some(interface)
                    if message.kind == libc::RTM_DELROUTE
                        && route.usable()
                        && !route.unsupported
                        && route.source_prefix == 0 =>
                {
                    Hint::RouteRemoved(RouteIdentity {
                        prefix: route.prefix,
                        interface,
                        next_hop: Some(route.next_hop(interface)),
                        table: route.table,
                    })
                }
                _ => Hint::RouteChanged(route.prefix),
            }
        }
        libc::RTM_NEWRULE
        | libc::RTM_DELRULE
        | RTM_NEWNEXTHOP
        | RTM_DELNEXTHOP
        | RTM_NEWNEXTHOPBUCKET
        | RTM_DELNEXTHOPBUCKET => Hint::Lookup,
        _ => return Ok(None),
    };
    Ok(Some(hint))
}

struct RouteMessage {
    prefix: Prefix,
    source_prefix: u8,
    kind: u8,
    flags: u32,
    interface: Option<u32>,
    source: Option<IpAddr>,
    gateway: Option<IpAddr>,
    table: Option<u32>,
    unsupported: bool,
}

impl RouteMessage {
    fn parse(body: &[u8]) -> Parsed<Self> {
        let header = body.get(..ROUTE_HEADER).ok_or(Malformed)?;
        let family = Family::parse(header[0]).ok_or(Malformed)?;
        let (bits, source_prefix) = (header[1], header[2]);
        if bits > family.width() || source_prefix > family.width() {
            return Err(Malformed);
        }
        let mut destination = None;
        let mut interface = None;
        let mut source = None;
        let mut gateway = None;
        let mut table = None;
        let mut unsupported = false;
        for_attrs(&body[ROUTE_HEADER..], |kind, value| {
            match kind {
                libc::RTA_DST => put_once(&mut destination, family.address(value)?)?,
                libc::RTA_OIF => put_once(&mut interface, positive_index(u32_at_exact(value)?)?)?,
                libc::RTA_PREFSRC => put_once(&mut source, family.address(value)?)?,
                libc::RTA_GATEWAY => put_once(&mut gateway, family.address(value)?)?,
                libc::RTA_TABLE => put_once(&mut table, u32_at_exact(value)?)?,
                libc::RTA_MULTIPATH
                | RTA_NH_ID
                | RTA_VIA
                | RTA_NEWDST
                | RTA_ENCAP
                | RTA_ENCAP_TYPE => {
                    unsupported = true;
                }
                _ => {}
            }
            Ok(())
        })?;
        let ip = match destination {
            Some(ip) => ip,
            None if bits == 0 => family.unspecified(),
            None => return Err(Malformed),
        };
        let table = table.unwrap_or(u32::from(header[4]));
        Ok(Self {
            prefix: Prefix { ip, bits },
            source_prefix,
            kind: header[7],
            flags: u32_at(header, 8)?,
            interface,
            source,
            gateway,
            table: (table != 0).then_some(table),
            unsupported,
        })
    }

    fn usable(&self) -> bool {
        matches!(self.kind, libc::RTN_UNICAST | libc::RTN_LOCAL)
    }

    fn next_hop(&self, interface: u32) -> RouteNextHop {
        self.gateway.map_or(RouteNextHop::Direct, |gateway| {
            RouteNextHop::Gateway(scoped(gateway, interface))
        })
    }
}

struct LinkMessage {
    interface: u32,
    down: bool,
    unsupported: bool,
}

impl LinkMessage {
    fn parse(body: &[u8]) -> Parsed<Self> {
        let header = body.get(..LINK_HEADER).ok_or(Malformed)?;
        let interface = positive_index(u32_at(header, 4)?)?;
        let mut down = u32_at(header, 8)? & libc::IFF_UP as u32 == 0;
        let mut unsupported = false;
        for_attrs(&body[LINK_HEADER..], |kind, value| {
            match kind {
                // Linux IF_OPER_NOTPRESENT, DOWN, LOWERLAYERDOWN and DORMANT.
                libc::IFLA_OPERSTATE => {
                    down |= matches!(read_bytes::<1>(value, 0)?[0], 1 | 2 | 3 | 5)
                }
                libc::IFLA_MASTER => unsupported |= u32_at_exact(value)? != 0,
                libc::IFLA_LINKINFO => {
                    for_attrs(value, |kind, value| {
                        unsupported |= kind == libc::IFLA_INFO_KIND && value == b"vrf\0";
                        Ok(())
                    })?;
                }
                _ => {}
            }
            Ok(())
        })?;
        Ok(Self {
            interface,
            down,
            unsupported,
        })
    }
}

#[derive(Clone, Copy)]
enum Family {
    V4,
    V6,
}

impl Family {
    fn parse(value: u8) -> Option<Self> {
        match i32::from(value) {
            libc::AF_INET => Some(Self::V4),
            libc::AF_INET6 => Some(Self::V6),
            _ => None,
        }
    }

    fn width(self) -> u8 {
        match self {
            Self::V4 => 32,
            Self::V6 => 128,
        }
    }

    fn unspecified(self) -> IpAddr {
        match self {
            Self::V4 => Ipv4Addr::UNSPECIFIED.into(),
            Self::V6 => Ipv6Addr::UNSPECIFIED.into(),
        }
    }

    fn address(self, bytes: &[u8]) -> Parsed<IpAddr> {
        match self {
            Self::V4 => {
                Ok(Ipv4Addr::from(<[u8; 4]>::try_from(bytes).map_err(|_| Malformed)?).into())
            }
            Self::V6 => {
                Ok(Ipv6Addr::from(<[u8; 16]>::try_from(bytes).map_err(|_| Malformed)?).into())
            }
        }
    }
}

#[derive(Debug)]
struct Malformed;
type Parsed<T> = Result<T, Malformed>;

fn positive_index(index: u32) -> Parsed<u32> {
    if index == 0 || index > i32::MAX as u32 {
        return Err(Malformed);
    }
    Ok(index)
}

fn put_once<T: Copy + PartialEq>(field: &mut Option<T>, value: T) -> Parsed<()> {
    if field.is_some_and(|previous| previous != value) {
        return Err(Malformed);
    }
    *field = Some(value);
    Ok(())
}

fn read_bytes<const N: usize>(bytes: &[u8], offset: usize) -> Parsed<[u8; N]> {
    bytes
        .get(offset..offset + N)
        .and_then(|bytes| bytes.try_into().ok())
        .ok_or(Malformed)
}

fn u16_at(bytes: &[u8], offset: usize) -> Parsed<u16> {
    Ok(u16::from_ne_bytes(read_bytes(bytes, offset)?))
}

fn u32_at(bytes: &[u8], offset: usize) -> Parsed<u32> {
    Ok(u32::from_ne_bytes(read_bytes(bytes, offset)?))
}

fn u32_at_exact(bytes: &[u8]) -> Parsed<u32> {
    Ok(u32::from_ne_bytes(bytes.try_into().map_err(|_| Malformed)?))
}

fn aligned(size: usize) -> usize {
    (size + 3) & !3
}

fn take_item<'a>(pending: &mut &'a [u8], len: usize, header: usize) -> Parsed<&'a [u8]> {
    if len < header || len > pending.len() {
        return Err(Malformed);
    }
    let (item, rest) = pending.split_at(len);
    *pending = if rest.is_empty() {
        rest
    } else {
        rest.get(aligned(len) - len..).ok_or(Malformed)?
    };
    Ok(item)
}

fn for_attrs(mut bytes: &[u8], mut attr: impl FnMut(u16, &[u8]) -> Parsed<()>) -> Parsed<()> {
    while !bytes.is_empty() {
        let len = usize::from(u16_at(bytes, 0)?);
        let item = take_item(&mut bytes, len, ATTR_HEADER)?;
        attr(u16_at(item, 2)? & NLA_TYPE_MASK, &item[ATTR_HEADER..])?;
    }
    Ok(())
}

fn push_attr(request: &mut Vec<u8>, kind: u16, value: &[u8]) {
    let len = ATTR_HEADER + value.len();
    request.extend_from_slice(&(len as u16).to_ne_bytes());
    request.extend_from_slice(&kind.to_ne_bytes());
    request.extend_from_slice(value);
    request.resize(aligned(request.len()), 0);
}

struct Message<'a> {
    kind: u16,
    flags: u16,
    sequence: u32,
    port_id: u32,
    body: &'a [u8],
}

fn take_message<'a>(pending: &mut &'a [u8]) -> Parsed<Message<'a>> {
    let len = u32_at(pending, 0)? as usize;
    let item = take_item(pending, len, NETLINK_HEADER)?;
    Ok(Message {
        kind: u16_at(item, 4)?,
        flags: u16_at(item, 6)?,
        sequence: u32_at(item, 8)?,
        port_id: u32_at(item, 12)?,
        body: &item[NETLINK_HEADER..],
    })
}

fn netlink_addr(groups: u32) -> libc::sockaddr_nl {
    let mut addr: libc::sockaddr_nl = unsafe { zeroed() };
    addr.nl_family = libc::AF_NETLINK as _;
    addr.nl_groups = groups;
    addr
}

fn netlink(groups: u32) -> io::Result<OwnedFd> {
    let fd = new_fd(unsafe {
        libc::socket(
            libc::AF_NETLINK,
            libc::SOCK_RAW | libc::SOCK_CLOEXEC | libc::SOCK_NONBLOCK,
            libc::NETLINK_ROUTE,
        )
    })?;
    let addr = netlink_addr(groups);
    cvt(unsafe {
        libc::bind(
            fd.as_raw_fd(),
            (&addr as *const libc::sockaddr_nl).cast(),
            size_of::<libc::sockaddr_nl>() as _,
        )
    })?;
    Ok(fd)
}

enum Datagram {
    Kernel { len: usize, groups: u32 },
    Gap,
    Other,
}

fn recv_netlink(fd: RawFd, buffer: &mut [u8]) -> io::Result<Datagram> {
    let mut sender = netlink_addr(0);
    let mut iov = libc::iovec {
        iov_base: buffer.as_mut_ptr().cast(),
        iov_len: buffer.len(),
    };
    let mut header: libc::msghdr = unsafe { zeroed() };
    header.msg_name = (&mut sender as *mut libc::sockaddr_nl).cast();
    header.msg_namelen = size_of::<libc::sockaddr_nl>() as _;
    header.msg_iov = &mut iov;
    header.msg_iovlen = 1;
    let len = match cvt(unsafe { libc::recvmsg(fd, &mut header, 0) }) {
        Ok(len) => len as usize,
        Err(error) if error.raw_os_error() == Some(libc::ENOBUFS) => return Ok(Datagram::Gap),
        Err(error) => return Err(error),
    };
    if header.msg_namelen as usize != size_of::<libc::sockaddr_nl>()
        || i32::from(sender.nl_family) != libc::AF_NETLINK
        || sender.nl_pid != 0
    {
        return Ok(Datagram::Other);
    }
    if header.msg_flags & (libc::MSG_TRUNC | libc::MSG_CTRUNC) != 0
        || len == 0
        || len > buffer.len()
    {
        return Ok(Datagram::Gap);
    }
    Ok(Datagram::Kernel {
        len,
        groups: sender.nl_groups,
    })
}

fn new_fd(fd: RawFd) -> io::Result<OwnedFd> {
    cvt(fd).map(|fd| unsafe { OwnedFd::from_raw_fd(fd) })
}

fn cvt<T: PartialOrd + From<i8>>(result: T) -> io::Result<T> {
    if result < 0.into() {
        Err(io::Error::last_os_error())
    } else {
        Ok(result)
    }
}

fn set_option(
    fd: RawFd,
    level: libc::c_int,
    option: libc::c_int,
    value: libc::c_int,
) -> io::Result<()> {
    cvt(unsafe {
        libc::setsockopt(
            fd,
            level,
            option,
            (&value as *const libc::c_int).cast(),
            size_of::<libc::c_int>() as _,
        )
    })?;
    Ok(())
}

fn get_option(fd: RawFd, level: libc::c_int, option: libc::c_int) -> io::Result<libc::c_int> {
    let mut value = 0;
    let mut len = size_of::<libc::c_int>() as libc::socklen_t;
    cvt(unsafe {
        libc::getsockopt(
            fd,
            level,
            option,
            (&mut value as *mut libc::c_int).cast(),
            &mut len,
        )
    })?;
    if len as usize != size_of::<libc::c_int>() {
        return Err(io::Error::from(io::ErrorKind::InvalidData));
    }
    Ok(value)
}

fn poll_fd(fd: RawFd) -> libc::pollfd {
    libc::pollfd {
        fd,
        events: libc::POLLIN,
        revents: 0,
    }
}

fn poll(fds: &mut [libc::pollfd], timeout: libc::c_int) -> io::Result<()> {
    cvt(unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as _, timeout) })?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{sync::atomic::Ordering, time::Duration};

    fn frame(kind: u16, port: u32, seq: u32, body: &[u8]) -> Vec<u8> {
        let len = NETLINK_HEADER + body.len();
        let mut bytes = vec![0; aligned(len)];
        bytes[..4].copy_from_slice(&(len as u32).to_ne_bytes());
        bytes[4..6].copy_from_slice(&kind.to_ne_bytes());
        bytes[8..12].copy_from_slice(&seq.to_ne_bytes());
        bytes[12..16].copy_from_slice(&port.to_ne_bytes());
        bytes[NETLINK_HEADER..len].copy_from_slice(body);
        bytes
    }

    #[test]
    fn route_reply_requires_one_complete_matching_message() {
        let port = 1234;
        let seq = 6;
        let route = libc::RTM_NEWROUTE;
        let check = |bytes: &[u8]| match_reply(bytes, port, seq, libc::RTM_GETROUTE, route);
        let mut received = frame(route, port, seq - 1, &[0; ROUTE_HEADER]);
        received.extend_from_slice(&frame(route, port + 1, seq, &[0; ROUTE_HEADER]));
        assert_eq!(check(&received).unwrap(), None);
        let start = received.len() + NETLINK_HEADER;
        received.extend_from_slice(&frame(route, port, seq, &[0; ROUTE_HEADER]));
        assert_eq!(check(&received).unwrap(), Some(start..start + ROUTE_HEADER));
        received.push(0);
        assert!(check(&received).is_err());

        let mut malformed_route = vec![0; ROUTE_HEADER];
        malformed_route[0] = libc::AF_INET as u8;
        malformed_route.extend_from_slice(&[8, 0, 4, 0]);
        assert!(RouteMessage::parse(&malformed_route).is_err());
    }

    #[test]
    fn removals_keep_specific_identity_and_overrun_reports_gap() {
        let mut address = vec![0; ADDRESS_HEADER];
        address[0] = libc::AF_INET6 as u8;
        address[4..8].copy_from_slice(&17u32.to_ne_bytes());
        push_attr(
            &mut address,
            libc::IFA_LOCAL,
            &"fe80::99".parse::<Ipv6Addr>().unwrap().octets(),
        );
        let address = frame(libc::RTM_DELADDR, 0, 0, &address);
        let hint = classify(take_message(&mut address.as_slice()).unwrap()).unwrap();
        assert!(matches!(
            hint,
            Some(Hint::AddressRemoved {
                interface: 17,
                source: ScopedIp { ip, scope: 17 },
            }) if ip == "fe80::99".parse::<IpAddr>().unwrap()
        ));

        let mut route = vec![0; ROUTE_HEADER];
        route[0] = libc::AF_INET as u8;
        route[1] = 24;
        route[7] = libc::RTN_UNICAST;
        push_attr(&mut route, libc::RTA_DST, &[192, 0, 2, 0]);
        push_attr(&mut route, libc::RTA_OIF, &17u32.to_ne_bytes());
        push_attr(&mut route, libc::RTA_GATEWAY, &[198, 51, 100, 2]);
        push_attr(&mut route, libc::RTA_TABLE, &500u32.to_ne_bytes());
        let route = frame(libc::RTM_DELROUTE, 0, 0, &route);
        let hint = classify(take_message(&mut route.as_slice()).unwrap()).unwrap();
        assert!(matches!(
            hint,
            Some(Hint::RouteRemoved(RouteIdentity {
                prefix: Prefix { ip, bits: 24 },
                interface: 17,
                next_hop: Some(RouteNextHop::Gateway(ScopedIp { ip: gateway, scope: 0 })),
                table: Some(500),
            })) if ip == "192.0.2.0".parse::<IpAddr>().unwrap()
                && gateway == "198.51.100.2".parse::<IpAddr>().unwrap()
        ));

        let overrun = frame(libc::NLMSG_OVERRUN as u16, 0, 0, &[]);
        assert!(matches!(
            classify(take_message(&mut overrun.as_slice()).unwrap()).unwrap(),
            Some(Hint::Gap),
        ));
    }

    #[test]
    fn ipv4_local_delivery_keeps_egress_and_fib_interface() {
        let relay = "192.0.2.9:49000".parse().unwrap();
        let reply = |kind, interface: u32| {
            let mut route = vec![0; ROUTE_HEADER];
            route[0] = libc::AF_INET as u8;
            route[1] = 32;
            route[4] = libc::RT_TABLE_LOCAL;
            route[7] = kind;
            push_attr(&mut route, libc::RTA_DST, &[192, 0, 2, 9]);
            push_attr(&mut route, libc::RTA_PREFSRC, &[192, 0, 2, 9]);
            push_attr(&mut route, libc::RTA_OIF, &interface.to_ne_bytes());
            RouteMessage::parse(&route).unwrap()
        };
        let local = resolve(relay, reply(libc::RTN_LOCAL, 1), reply(libc::RTN_LOCAL, 17)).unwrap();
        assert_eq!(local.key.interface, 1);
        assert_eq!(local.identity.interface, 17);
        assert!(matches!(
            resolve(
                relay,
                reply(libc::RTN_UNICAST, 1),
                reply(libc::RTN_UNICAST, 17)
            ),
            Err(RouteError::Unsupported),
        ));
    }

    #[test]
    fn loopback_queries_use_the_candidate_port_and_boot_alarm() {
        let (wake, reader) = UnixDatagram::pair().unwrap();
        reader.set_nonblocking(true).unwrap();
        let mut native = NativeObserver::start(reader, wake.try_clone().unwrap())
            .map_err(RouteError::from)
            .unwrap();
        let live = Arc::new(AtomicBool::new(false));
        for relay in
            ["127.0.0.1:49000", "[::1]:49000"].map(|addr| addr.parse::<SocketAddr>().unwrap())
        {
            let (selected, port, candidate) = native.query(relay, Query::Select, &live).unwrap();
            let candidate = candidate.unwrap();
            assert_ne!(port, 0);
            assert_eq!(candidate.local_addr().unwrap().port(), port);
            assert_eq!(candidate.local_addr().unwrap().is_ipv4(), relay.is_ipv4());
            assert!(candidate.local_addr().unwrap().ip().is_unspecified());
            assert!(candidate.peer_addr().is_err());
            assert_eq!(
                selected.key.source,
                ScopedIp {
                    ip: relay.ip(),
                    scope: 0
                }
            );
            assert_eq!(selected.key.next_hop, RouteNextHop::Direct);
            assert!(selected.key.interface > 0);
            let (inspected, _, socket) = native.query(relay, Query::Inspect(port), &live).unwrap();
            assert!(socket.is_none());
            assert_eq!(inspected.key, selected.key);
        }
        live.store(true, Ordering::Release);
        assert!(matches!(
            native.query("127.0.0.1:49000".parse().unwrap(), Query::Select, &live),
            Err(RouteError::Stale),
        ));
        wake.send(&[1]).unwrap();
        native.wait(None).map_err(RouteError::from).unwrap();
        native.drain(|_, _| {}).map_err(RouteError::from).unwrap();
        let alarm = now()
            .unwrap()
            .checked_add(Duration::from_millis(10))
            .unwrap();
        native.arm(Some(alarm)).map_err(RouteError::from).unwrap();
        let mut fd = [poll_fd(native.timer.as_raw_fd())];
        poll(&mut fd, 500).unwrap();
        assert_eq!(fd[0].revents, libc::POLLIN);
        assert!(now().unwrap() >= alarm);
        native.wait(Some(alarm)).map_err(RouteError::from).unwrap();
        drop(native);
    }
}
