use super::{
    observer::{bounded_query, check_query_live, wake, Query, QueryResult, WorkerError},
    BootInstant, Hint, IdentifiedRoute, Prefix, RouteError, RouteIdentity, RouteKey, RouteNextHop,
    ScopedIp,
};
use hbb_common::libc;
use std::{
    ffi::c_void,
    io,
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, UdpSocket},
    os::{
        fd::{AsRawFd, FromRawFd, OwnedFd, RawFd},
        unix::net::UnixDatagram,
    },
    ptr::NonNull,
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc::{self, Receiver, SyncSender, TrySendError},
        Arc, OnceLock,
    },
    time::Duration,
};

const CALLBACKS: usize = 32;
const DRAIN_BUDGET: usize = 32;
const NO_GAP: u64 = u64::MAX;

#[repr(C)]
#[derive(Default)]
struct Address {
    family: u8,
    bytes: [u8; 16],
    scope: u32,
}

#[repr(C)]
#[derive(Default)]
struct RawRoute {
    interface: u32,
    prefix: Address,
    source: Address,
    gateway: Address,
    prefix_length: u8,
    via_gateway: u8,
}

#[repr(C)]
struct Timebase {
    numerator: u32,
    denominator: u32,
}

extern "C" {
    fn mach_continuous_time() -> u64;
    fn mach_timebase_info(info: *mut Timebase) -> libc::c_int;
    fn rd_route_monitor_start(
        context: *const c_void,
        callback: extern "C" fn(*const c_void),
    ) -> *mut c_void;
    fn rd_route_monitor_stop(monitor: *mut c_void);
    fn rd_route_open() -> RawFd;
    fn rd_route_udp_bind(family: u8) -> RawFd;
    fn rd_route_kqueue(wake: RawFd, routes: RawFd) -> RawFd;
    fn rd_route_check_timer(ticks: u64) -> libc::c_int;
    fn rd_route_timer(queue: RawFd, ticks: u64) -> libc::c_int;
    fn rd_route_wait(queue: RawFd) -> libc::c_int;
    fn rd_route_recv(fd: RawFd, route: *mut RawRoute) -> libc::c_int;
    fn rd_route_query(
        fd: RawFd,
        relay: *const Address,
        relay_port: u16,
        sequence: libc::c_int,
        deadline: u64,
        cancelled: extern "C" fn(*const c_void) -> bool,
        context: *const c_void,
        route: *mut RawRoute,
    ) -> libc::c_int;
}

struct Ingress {
    sender: SyncSender<BootInstant>,
    wake: UnixDatagram,
    gap: AtomicU64,
    clock_failed: AtomicBool,
}

pub(super) struct NativeObserver {
    monitor: NonNull<c_void>,
    ingress: Box<Ingress>,
    callback: Receiver<BootInstant>,
    wake: UnixDatagram,
    routes: OwnedFd,
    queue: OwnedFd,
    armed: Option<BootInstant>,
    sequence: i32,
}

impl NativeObserver {
    pub(super) fn start(
        wake: UnixDatagram,
        callback_writer: UnixDatagram,
    ) -> Result<Self, WorkerError> {
        let timer_test = now()
            .map_err(|_| WorkerError::Clock)?
            .checked_add(Duration::from_millis(5))
            .ok_or(WorkerError::Clock)?;
        let ticks = to_ticks(timer_test).map_err(|_| WorkerError::Clock)?;
        if unsafe { rd_route_check_timer(ticks) } != 0 {
            return Err(WorkerError::Unsupported);
        }

        let routes = fd(unsafe { rd_route_open() }).map_err(|_| WorkerError::Unavailable)?;
        let queue = fd(unsafe { rd_route_kqueue(wake.as_raw_fd(), routes.as_raw_fd()) })
            .map_err(|_| WorkerError::Unavailable)?;
        let (sender, callback) = mpsc::sync_channel(CALLBACKS);
        let ingress = Box::new(Ingress {
            sender,
            wake: callback_writer,
            gap: AtomicU64::new(NO_GAP),
            clock_failed: AtomicBool::new(false),
        });
        // Native cancellation fences callbacks before this allocation is dropped.
        let monitor = NonNull::new(unsafe {
            rd_route_monitor_start((&*ingress as *const Ingress).cast(), path_changed)
        })
        .ok_or_else(|| match io::Error::last_os_error().raw_os_error() {
            Some(libc::ENOTSUP) => WorkerError::Unsupported,
            _ => WorkerError::Unavailable,
        })?;
        Ok(Self {
            monitor,
            ingress,
            callback,
            wake,
            routes,
            queue,
            armed: None,
            sequence: 0,
        })
    }

    pub(super) fn drain(
        &mut self,
        mut emit: impl FnMut(Hint, BootInstant),
    ) -> Result<bool, WorkerError> {
        let mut more = true;
        for _ in 0..DRAIN_BUDGET {
            match self.wake.recv(&mut [0]) {
                Ok(_) => {}
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                    more = false;
                    break;
                }
                Err(_) => return Err(WorkerError::Unavailable),
            }
        }
        if self.ingress.clock_failed.load(Ordering::Acquire) {
            return Err(WorkerError::Clock);
        }
        let gap = self.ingress.gap.swap(NO_GAP, Ordering::AcqRel);
        if gap != NO_GAP {
            emit(Hint::Gap, BootInstant(gap));
        }
        for _ in 0..DRAIN_BUDGET {
            let Ok(at) = self.callback.try_recv() else {
                break;
            };
            emit(Hint::Lookup, at);
        }
        for _ in 0..DRAIN_BUDGET {
            let mut route = RawRoute::default();
            let code = unsafe { rd_route_recv(self.routes.as_raw_fd(), &mut route) };
            match code {
                -1 => return Err(WorkerError::Unavailable),
                0 => return Ok(more),
                7 => continue,
                _ => emit(route.hint(code), now().map_err(|_| WorkerError::Clock)?),
            }
        }
        Ok(true)
    }

    pub(super) fn wait(&mut self, deadline: Option<BootInstant>) -> Result<(), WorkerError> {
        if self.armed != deadline {
            let ticks = deadline
                .map(to_ticks)
                .transpose()
                .map_err(|_| WorkerError::Clock)?
                .unwrap_or_default();
            if unsafe { rd_route_timer(self.queue.as_raw_fd(), ticks) } != 0 {
                return Err(WorkerError::Alarm);
            }
            self.armed = deadline;
        }
        if unsafe { rd_route_wait(self.queue.as_raw_fd()) } != 0 {
            return Err(WorkerError::Unavailable);
        }
        Ok(())
    }

    pub(super) fn query(
        &mut self,
        relay: SocketAddr,
        query: Query,
        cancelled: &Arc<AtomicBool>,
    ) -> QueryResult {
        self.sequence = self.sequence.wrapping_add(1);
        let sequence = self.sequence;
        bounded_query(cancelled, move |deadline, cancelled| {
            Self::query_route(relay, query, sequence, deadline, cancelled)
        })
    }

    fn query_route(
        relay: SocketAddr,
        query: Query,
        sequence: i32,
        deadline: BootInstant,
        cancelled: &AtomicBool,
    ) -> QueryResult {
        check_query_live(deadline, cancelled)?;
        let relay_address = Address::from(relay);
        let (local_port, socket) = match query {
            Query::Inspect(port) => (port, None),
            Query::Select => {
                let candidate = udp_bind(relay_address.family)?;
                let local_port = candidate.local_addr().map_err(RouteError::Socket)?.port();
                (local_port, Some(candidate))
            }
        };

        let route_query = fd(unsafe { rd_route_open() }).map_err(RouteError::Socket)?;
        let mut route = RawRoute::default();
        let result = unsafe {
            rd_route_query(
                route_query.as_raw_fd(),
                &relay_address,
                relay.port(),
                sequence,
                to_ticks(deadline)?,
                is_cancelled,
                (cancelled as *const AtomicBool).cast(),
                &mut route,
            )
        };
        if result != 0 {
            return Err(query_error(io::Error::from_raw_os_error(result)));
        }
        let route = route.identify(relay)?;
        check_query_live(deadline, cancelled)?;

        // RTM_GET provides the system destination route. The separate UDP probe
        // checks its source for a destination-routed context without binding the
        // candidate to an interface or changing the candidate's local port.
        let probe = udp_bind(relay_address.family)?;
        check_query_live(deadline, cancelled)?;
        probe.connect(relay).map_err(query_error)?;
        let source = Address::from(probe.local_addr().map_err(RouteError::Socket)?)
            .scoped(route.key.interface);
        if source != Some(route.key.source) {
            return Err(RouteError::Unsupported);
        }
        Ok((route, local_port, socket))
    }
}

impl Drop for NativeObserver {
    fn drop(&mut self) {
        unsafe { rd_route_monitor_stop(self.monitor.as_ptr()) };
    }
}

fn fd(fd: RawFd) -> io::Result<OwnedFd> {
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

fn udp_bind(family: u8) -> Result<UdpSocket, RouteError> {
    fd(unsafe { rd_route_udp_bind(family) })
        .map(UdpSocket::from)
        .map_err(RouteError::Socket)
}

pub(super) fn supports_relay(relay: SocketAddr) -> bool {
    if relay.port() == 0 || relay.ip().is_unspecified() || relay.ip().is_multicast() {
        return false;
    }
    match relay {
        SocketAddr::V4(addr) => *addr.ip() != Ipv4Addr::BROADCAST,
        SocketAddr::V6(addr) => {
            addr.flowinfo() == 0
                && addr.ip().to_ipv4_mapped().is_none()
                && (addr.ip().is_unicast_link_local() == (addr.scope_id() != 0))
                && addr.scope_id() <= u32::from(u16::MAX)
        }
    }
}

extern "C" fn path_changed(context: *const c_void) {
    let ingress = unsafe { &*context.cast::<Ingress>() };
    match now() {
        Ok(at) => {
            if let Err(TrySendError::Full(_)) = ingress.sender.try_send(at) {
                ingress.gap.fetch_min(at.0, Ordering::Release);
            }
        }
        Err(_) => ingress.clock_failed.store(true, Ordering::Release),
    }
    wake(&ingress.wake);
}

extern "C" fn is_cancelled(context: *const c_void) -> bool {
    unsafe { &*context.cast::<AtomicBool>() }.load(Ordering::Acquire)
}

fn query_error(error: io::Error) -> RouteError {
    match error.raw_os_error() {
        Some(
            libc::ENETUNREACH
            | libc::ENETDOWN
            | libc::EHOSTUNREACH
            | libc::EHOSTDOWN
            | libc::ESRCH
            | libc::EADDRNOTAVAIL,
        ) => RouteError::NoRoute,
        Some(libc::ENOTSUP | libc::EAFNOSUPPORT | libc::EPERM | libc::EACCES) => {
            RouteError::Unsupported
        }
        Some(
            libc::ETIMEDOUT
            | libc::ENOBUFS
            | libc::EMSGSIZE
            | libc::EAGAIN
            | libc::EINTR
            | libc::EINPROGRESS,
        ) => RouteError::Transient,
        Some(libc::ECANCELED) => RouteError::Stale,
        _ => RouteError::Socket(error),
    }
}

fn timebase() -> Result<(u64, u64), RouteError> {
    static TIMEBASE: OnceLock<Option<(u64, u64)>> = OnceLock::new();
    TIMEBASE
        .get_or_init(|| {
            let mut info = Timebase {
                numerator: 0,
                denominator: 0,
            };
            let status = unsafe { mach_timebase_info(&mut info) };
            (status == 0 && info.numerator != 0 && info.denominator != 0)
                .then_some((u64::from(info.numerator), u64::from(info.denominator)))
        })
        .ok_or(RouteError::Clock)
}

pub(super) fn now() -> Result<BootInstant, RouteError> {
    let (numerator, denominator) = timebase()?;
    let ticks = unsafe { mach_continuous_time() };
    let nanos = u128::from(ticks) * u128::from(numerator) / u128::from(denominator);
    u64::try_from(nanos)
        .map(BootInstant)
        .map_err(|_| RouteError::Clock)
}

fn to_ticks(instant: BootInstant) -> Result<u64, RouteError> {
    let (numerator, denominator) = timebase()?;
    let ticks = (u128::from(instant.0) * u128::from(denominator)).div_ceil(u128::from(numerator));
    u64::try_from(ticks.max(1)).map_err(|_| RouteError::Clock)
}

impl From<SocketAddr> for Address {
    fn from(addr: SocketAddr) -> Self {
        let mut bytes = [0; 16];
        match addr {
            SocketAddr::V4(addr) => {
                bytes[..4].copy_from_slice(&addr.ip().octets());
                Self {
                    family: libc::AF_INET as u8,
                    bytes,
                    scope: 0,
                }
            }
            SocketAddr::V6(addr) => Self {
                family: libc::AF_INET6 as u8,
                bytes: addr.ip().octets(),
                scope: addr.scope_id(),
            },
        }
    }
}

impl Address {
    fn ip(&self) -> Option<IpAddr> {
        match libc::c_int::from(self.family) {
            libc::AF_INET => Some(
                Ipv4Addr::new(self.bytes[0], self.bytes[1], self.bytes[2], self.bytes[3]).into(),
            ),
            libc::AF_INET6 => Some(Ipv6Addr::from(self.bytes).into()),
            _ => None,
        }
    }

    fn scoped(&self, interface: u32) -> Option<ScopedIp> {
        let ip = self.ip()?;
        let scope = match ip {
            IpAddr::V6(addr) if addr.is_unicast_link_local() => {
                if self.scope != 0 && self.scope != interface {
                    return None;
                }
                interface
            }
            _ if self.scope == 0 => 0,
            _ => return None,
        };
        Some(ScopedIp { ip, scope })
    }
}

impl RawRoute {
    fn prefix(&self) -> Option<Prefix> {
        Some(Prefix {
            ip: self.prefix.ip()?,
            bits: self.prefix_length,
        })
    }

    fn next_hop(&self) -> Option<RouteNextHop> {
        if self.via_gateway == 0 {
            return Some(RouteNextHop::Direct);
        }
        self.gateway
            .scoped(self.interface)
            .map(RouteNextHop::Gateway)
    }

    fn hint(&self, code: libc::c_int) -> Hint {
        match code {
            1 => Hint::Lookup,
            2 => Hint::InterfaceDown(self.interface),
            3 => self
                .source
                .scoped(self.interface)
                .map(|source| Hint::AddressRemoved {
                    interface: self.interface,
                    source,
                })
                .unwrap_or(Hint::Gap),
            4 => self.prefix().map(Hint::RouteChanged).unwrap_or(Hint::Gap),
            5 => self
                .prefix()
                .map(|prefix| {
                    Hint::RouteRemoved(RouteIdentity {
                        prefix,
                        interface: self.interface,
                        next_hop: self.next_hop(),
                        table: None,
                    })
                })
                .unwrap_or(Hint::Gap),
            _ => Hint::Gap,
        }
    }

    fn identify(&self, relay: SocketAddr) -> Result<IdentifiedRoute, RouteError> {
        let prefix = self.prefix().ok_or(RouteError::Unsupported)?;
        let source = self
            .source
            .scoped(self.interface)
            .ok_or(RouteError::Unsupported)?;
        let next_hop = self.next_hop().ok_or(RouteError::Unsupported)?;
        if !prefix.covers(relay.ip()) || source.ip.is_unspecified() {
            return Err(RouteError::Unsupported);
        }
        if let SocketAddr::V6(addr) = relay {
            if addr.scope_id() != 0 && addr.scope_id() != self.interface {
                return Err(RouteError::Unsupported);
            }
        }
        Ok(IdentifiedRoute {
            key: RouteKey {
                relay,
                source,
                interface: self.interface,
                next_hop,
                table: None,
            },
            identity: RouteIdentity {
                prefix,
                interface: self.interface,
                next_hop: Some(next_hop),
                table: None,
            },
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn callback_overflow_keeps_the_first_gap_across_successful_enqueues() {
        let (writer, _reader) = UnixDatagram::pair().unwrap();
        writer.set_nonblocking(true).unwrap();
        let (sender, callback) = mpsc::sync_channel(1);
        let ingress = Ingress {
            sender,
            wake: writer,
            gap: AtomicU64::new(NO_GAP),
            clock_failed: AtomicBool::new(false),
        };
        let context = (&ingress as *const Ingress).cast();
        path_changed(context);
        let before = now().unwrap();
        path_changed(context);
        let first_gap = BootInstant(ingress.gap.load(Ordering::Acquire));
        assert!(before <= first_gap && first_gap <= now().unwrap());

        callback.try_recv().unwrap();
        path_changed(context);
        assert!(callback.try_recv().unwrap() >= first_gap);
        assert_eq!(ingress.gap.load(Ordering::Acquire), first_gap.0);
    }
}
