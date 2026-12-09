use super::{BootInstant, Hint, Prefix, RouteError, RouteIdentity, RouteNextHop, ScopedIp};
use std::net::{IpAddr, Ipv4Addr, SocketAddr};

#[cfg(target_os = "windows")]
pub(super) use native::{now, require_system_compartment, NativeObserver, WakeEvent};

const NANOS_PER_MILLI: u64 = 1_000_000;
const INFINITE: u32 = u32::MAX;

pub(super) fn supports_relay(relay: SocketAddr) -> bool {
    relay.port() != 0
        && usable_ip(relay.ip())
        && match relay {
            SocketAddr::V4(_) => true,
            SocketAddr::V6(addr) => {
                addr.flowinfo() == 0
                    && (addr.ip().is_unicast_link_local() == (addr.scope_id() != 0))
            }
        }
}

fn usable_ip(ip: IpAddr) -> bool {
    !ip.is_unspecified()
        && !ip.is_multicast()
        && match ip {
            IpAddr::V4(ip) => ip != Ipv4Addr::BROADCAST,
            IpAddr::V6(ip) => ip.to_ipv4_mapped().is_none(),
        }
}

fn boot_instant_from_millis(ms: u64) -> Result<BootInstant, RouteError> {
    ms.checked_mul(NANOS_PER_MILLI)
        .map(BootInstant)
        .ok_or(RouteError::Clock)
}

fn wait_timeout_ms(now: BootInstant, deadline: Option<BootInstant>) -> u32 {
    deadline.map_or(INFINITE, |deadline| {
        (deadline.0.saturating_sub(now.0).div_ceil(NANOS_PER_MILLI)).min(u64::from(INFINITE - 1))
            as u32
    })
}

fn parse_prefix(ip: IpAddr, bits: u8) -> Option<Prefix> {
    let width = if ip.is_ipv4() { 32 } else { 128 };
    (bits <= width).then_some(Prefix { ip, bits })
}

fn scoped_ip(addr: ScopedIp, interface: u32) -> Option<ScopedIp> {
    if !usable_ip(addr.ip) {
        return None;
    }
    match addr.ip {
        IpAddr::V6(ip) if ip.is_unicast_link_local() => {
            (addr.scope == 0 || addr.scope == interface).then_some(ScopedIp {
                scope: interface,
                ..addr
            })
        }
        _ => (addr.scope == 0).then_some(addr),
    }
}

fn parse_next_hop(addr: ScopedIp, prefix: Prefix, interface: u32) -> Option<RouteNextHop> {
    if addr.ip.is_ipv4() != prefix.ip.is_ipv4() {
        return None;
    }
    if addr.ip.is_unspecified() && addr.scope == 0 {
        return Some(RouteNextHop::Direct);
    }
    scoped_ip(addr, interface).map(RouteNextHop::Gateway)
}

#[derive(Clone, Copy)]
struct Interface {
    index: u32,
    luid: u64,
}

impl Interface {
    fn is_valid(self) -> bool {
        self.index != 0 && self.luid != 0
    }
}

#[derive(Clone, Copy)]
struct RawRoute {
    interface: Interface,
    prefix: Option<ScopedIp>,
    prefix_len: u8,
    next_hop: Option<ScopedIp>,
}

impl RawRoute {
    fn prefix(self) -> Option<Prefix> {
        parse_prefix(self.prefix?.ip, self.prefix_len)
    }

    fn identity(self, compartment: u32) -> Option<RouteIdentity> {
        if !self.interface.is_valid() {
            return None;
        }
        let prefix = self.prefix()?;
        Some(RouteIdentity {
            prefix,
            interface: self.interface.index,
            #[cfg(target_os = "windows")]
            interface_luid: self.interface.luid,
            next_hop: Some(parse_next_hop(
                self.next_hop?,
                prefix,
                self.interface.index,
            )?),
            table: Some(compartment),
        })
    }
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum Change {
    Parameter,
    Add,
    Delete,
}

impl Change {
    fn from_notification(kind: i32, has_row: bool) -> Option<Self> {
        if !has_row {
            return None;
        }
        match kind {
            0 => Some(Self::Parameter),
            1 => Some(Self::Add),
            2 => Some(Self::Delete),
            _ => None,
        }
    }
}

#[derive(Clone, Copy)]
enum EventRow {
    Route(RawRoute),
    Address(Interface, Option<ScopedIp>),
    Interface(Interface, Option<bool>),
}

#[derive(Clone, Copy)]
struct RouteEvent {
    change: Change,
    row: EventRow,
}

impl RouteEvent {
    fn hint(self, compartment: u32, connected: Option<bool>) -> Hint {
        match (self.row, self.change) {
            (EventRow::Route(row), Change::Delete) => row
                .identity(compartment)
                .map_or(Hint::Gap, Hint::RouteRemoved),
            (EventRow::Route(row), _) => row.prefix().map_or(Hint::Gap, Hint::RouteChanged),
            (EventRow::Address(interface, source), Change::Delete) => {
                if !interface.is_valid() {
                    return Hint::Gap;
                }
                source
                    .and_then(|addr| scoped_ip(addr, interface.index))
                    .map_or(Hint::Gap, |source| Hint::AddressRemoved {
                        interface: interface.index,
                        #[cfg(target_os = "windows")]
                        interface_luid: interface.luid,
                        source,
                    })
            }
            (EventRow::Interface(interface, ipv4), change)
                if change == Change::Delete || connected == Some(false) =>
            {
                if !interface.is_valid() || ipv4.is_none() {
                    return Hint::Gap;
                }
                #[cfg(target_os = "windows")]
                {
                    Hint::InterfaceDown {
                        interface: interface.index,
                        interface_luid: interface.luid,
                        ipv4: ipv4 == Some(true),
                    }
                }
                #[cfg(not(target_os = "windows"))]
                {
                    Hint::InterfaceDown(interface.index)
                }
            }
            _ => Hint::Lookup,
        }
    }
}

struct PowerRegistry<T> {
    generation: usize,
    active: Option<T>,
}

impl<T> PowerRegistry<T> {
    const fn new() -> Self {
        Self {
            generation: 0,
            active: None,
        }
    }

    fn register(&mut self, wake: T) -> Option<usize> {
        if self.active.is_some() {
            return None;
        }
        self.generation = self.generation.checked_add(1)?;
        self.active = Some(wake);
        Some(self.generation)
    }

    fn wake_for(&self, generation: usize) -> Option<&T> {
        self.active
            .as_ref()
            .filter(|_| self.generation == generation)
    }

    fn unregister(&mut self, generation: usize) {
        if self.generation == generation {
            self.active = None;
        }
    }
}

#[cfg(target_os = "windows")]
mod native {
    use super::{
        boot_instant_from_millis, parse_next_hop, scoped_ip, wait_timeout_ms, BootInstant, Change,
        EventRow, Hint, Interface, RawRoute, RouteError, RouteEvent, ScopedIp,
    };
    use crate::platform::transport_v1::{
        observer::{bounded_query, check_query_live, Query, QueryResult, WorkerError},
        IdentifiedRoute, RouteKey,
    };
    use hbb_common::log;
    use std::{
        ffi::c_void,
        io, mem,
        net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, UdpSocket},
        os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle},
        ptr::{self, addr_of},
        sync::{
            atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
            mpsc::{self, Receiver, SyncSender, TryRecvError, TrySendError},
            Arc, Mutex, OnceLock,
        },
    };
    use winapi::um::{
        libloaderapi::{GetProcAddress, LoadLibraryW},
        sysinfoapi::GetSystemDirectoryW,
    };
    use windows::{
        core::PCWSTR,
        Win32::{
            Foundation::{
                GetLastError, ERROR_FILE_NOT_FOUND, ERROR_HOST_UNREACHABLE,
                ERROR_NETWORK_UNREACHABLE, ERROR_NOT_FOUND, ERROR_NO_DATA, ERROR_PROC_NOT_FOUND,
                ERROR_SUCCESS, HANDLE, WAIT_EVENT, WAIT_OBJECT_0, WAIT_TIMEOUT, WIN32_ERROR,
            },
            NetworkManagement::{
                IpHelper::{
                    CancelMibChangeNotify2, GetBestInterfaceEx, GetBestRoute2,
                    GetCurrentThreadCompartmentId, GetIpInterfaceEntry, NotifyIpInterfaceChange,
                    NotifyRouteChange2, NotifyUnicastIpAddressChange, MIB_IPFORWARD_ROW2,
                    MIB_IPINTERFACE_ROW, MIB_NOTIFICATION_TYPE, MIB_UNICASTIPADDRESS_ROW,
                },
                Ndis::{NET_IF_COMPARTMENT_ID_PRIMARY, NET_LUID_LH},
            },
            Networking::WinSock::{
                AF_INET, AF_INET6, AF_UNSPEC, IN6_ADDR, IN6_ADDR_0, IN_ADDR, IN_ADDR_0,
                SOCKADDR_IN, SOCKADDR_IN6, SOCKADDR_IN6_0, SOCKADDR_INET,
            },
            System::{
                Power::{DEVICE_NOTIFY_SUBSCRIBE_PARAMETERS, HPOWERNOTIFY},
                SystemInformation::GetTickCount64,
                Threading::{CreateEventW, SetEvent, WaitForMultipleObjects, WaitForSingleObject},
            },
            UI::WindowsAndMessaging::{
                DEVICE_NOTIFY_CALLBACK, PBT_APMRESUMEAUTOMATIC, PBT_APMRESUMESUSPEND,
                REGISTER_NOTIFICATION_FLAGS,
            },
        },
    };

    const INGRESS_CAPACITY: usize = 64;
    const NO_GAP: u64 = u64::MAX;
    static MIB_DISABLED: AtomicBool = AtomicBool::new(false);

    pub(in super::super) fn now() -> Result<BootInstant, RouteError> {
        boot_instant_from_millis(unsafe { GetTickCount64() })
    }

    pub(in super::super) fn require_system_compartment() -> Result<(), RouteError> {
        if unsafe { GetCurrentThreadCompartmentId() }.0 != NET_IF_COMPARTMENT_ID_PRIMARY {
            return Err(RouteError::Unsupported);
        }
        Ok(())
    }

    pub(in super::super) struct WakeEvent {
        handle: OwnedHandle,
        failed: AtomicBool,
    }

    impl WakeEvent {
        pub(in super::super) fn new() -> Result<Self, RouteError> {
            let handle = unsafe { CreateEventW(None, false, false, PCWSTR::null()) }
                .map_err(|error| RouteError::Socket(error.into()))?;
            Ok(Self {
                handle: unsafe { OwnedHandle::from_raw_handle(handle.0) },
                failed: AtomicBool::new(false),
            })
        }

        fn handle(&self) -> HANDLE {
            HANDLE(self.handle.as_raw_handle())
        }

        pub(in super::super) fn signal(&self) {
            if unsafe { SetEvent(self.handle()) }.is_err() {
                self.failed.store(true, Ordering::Release);
            }
        }

        fn check(&self) -> Result<(), WorkerError> {
            if self.failed.load(Ordering::Acquire) {
                return Err(WorkerError::Unavailable);
            }
            Ok(())
        }
    }

    struct Ingress {
        events: SyncSender<(RouteEvent, u64)>,
        wake: Arc<WakeEvent>,
        gap_ms: AtomicU64,
        enabled: AtomicBool,
    }

    impl Ingress {
        fn push(&self, event: RouteEvent, at: u64) {
            if !self.enabled.load(Ordering::Acquire) {
                return;
            }
            if let Err(TrySendError::Full(_)) = self.events.try_send((event, at)) {
                self.gap_ms.fetch_min(at.min(NO_GAP - 1), Ordering::AcqRel);
            }
            self.wake.signal();
        }
    }

    pub(in super::super) struct NativeObserver {
        ingress: Option<Arc<Ingress>>,
        events: Receiver<(RouteEvent, u64)>,
        registrations: [HANDLE; 3],
        power: Option<PowerNotification>,
        wake: Arc<WakeEvent>,
        interface_query_cancelled: Arc<AtomicBool>,
    }

    impl NativeObserver {
        pub(in super::super) fn start(wake: Arc<WakeEvent>) -> Result<Self, WorkerError> {
            if MIB_DISABLED.load(Ordering::Acquire) {
                return Err(WorkerError::Unavailable);
            }
            require_system_compartment().map_err(|_| WorkerError::Unsupported)?;
            now().map_err(|_| WorkerError::Clock)?;
            let (event_tx, events) = mpsc::sync_channel(INGRESS_CAPACITY);
            let ingress = Arc::new(Ingress {
                events: event_tx,
                wake: wake.clone(),
                gap_ms: AtomicU64::new(NO_GAP),
                enabled: AtomicBool::new(true),
            });
            let context = Arc::as_ptr(&ingress).cast();
            let mut observer = Self {
                ingress: Some(ingress),
                events,
                registrations: [HANDLE::default(); 3],
                power: None,
                wake,
                interface_query_cancelled: Arc::new(AtomicBool::new(false)),
            };

            unsafe {
                mib_status(NotifyRouteChange2(
                    AF_UNSPEC,
                    Some(route_changed),
                    context,
                    false,
                    &mut observer.registrations[0],
                ))?;
                mib_status(NotifyUnicastIpAddressChange(
                    AF_UNSPEC,
                    Some(address_changed),
                    Some(context),
                    false,
                    &mut observer.registrations[1],
                ))?;
                mib_status(NotifyIpInterfaceChange(
                    AF_UNSPEC,
                    Some(interface_changed),
                    Some(context),
                    false,
                    &mut observer.registrations[2],
                ))?;
            }
            observer.power = PowerNotification::start()?;
            Ok(observer)
        }

        pub(in super::super) fn drain(
            &mut self,
            mut emit: impl FnMut(Hint, BootInstant),
        ) -> Result<bool, WorkerError> {
            let ingress = self.ingress.as_ref().ok_or(WorkerError::Unavailable)?;
            self.wake.check()?;
            let gap = ingress.gap_ms.swap(NO_GAP, Ordering::AcqRel);
            if gap != NO_GAP {
                emit(Hint::Gap, event_time(gap)?);
            }
            for _ in 0..INGRESS_CAPACITY {
                let (event, at) = match self.events.try_recv() {
                    Ok(event) => event,
                    Err(TryRecvError::Empty) => return Ok(false),
                    Err(TryRecvError::Disconnected) => return Err(WorkerError::Unavailable),
                };
                let at = event_time(at)?;
                if let (EventRow::Interface(interface, Some(ipv4)), Change::Parameter) =
                    (event.row, event.change)
                {
                    if interface.is_valid() {
                        // Only the interface key is populated in the notification row.
                        let connected =
                            interface_connected(interface, ipv4, &self.interface_query_cancelled)?;
                        emit(event.hint(NET_IF_COMPARTMENT_ID_PRIMARY, connected), at);
                        return Ok(true);
                    }
                }
                emit(event.hint(NET_IF_COMPARTMENT_ID_PRIMARY, None), at);
            }
            Ok(true)
        }

        pub(in super::super) fn wait(
            &mut self,
            deadline: Option<BootInstant>,
        ) -> Result<(), WorkerError> {
            self.wake.check()?;
            if let Some(power) = &self.power {
                power.wake.check()?;
            }
            let now = now().map_err(|_| WorkerError::Clock)?;
            let timeout = wait_timeout_ms(now, deadline);
            if let Some(power) = &self.power {
                let handles = [self.wake.handle(), power.wake.handle()];
                let result = unsafe { WaitForMultipleObjects(&handles, false, timeout) };
                if result == WAIT_OBJECT_0
                    || result == WAIT_EVENT(WAIT_OBJECT_0.0 + 1)
                    || result == WAIT_TIMEOUT
                {
                    return Ok(());
                }
                return Err(WorkerError::Alarm);
            }
            match unsafe { WaitForSingleObject(self.wake.handle(), timeout) } {
                WAIT_OBJECT_0 | WAIT_TIMEOUT => Ok(()),
                _ => Err(WorkerError::Alarm),
            }
        }

        pub(in super::super) fn query(
            &mut self,
            relay: SocketAddr,
            query: Query,
            cancelled: &Arc<AtomicBool>,
        ) -> QueryResult {
            if !super::supports_relay(relay) {
                return Err(RouteError::Unsupported);
            }
            bounded_query(cancelled, move |deadline, cancelled| {
                select_route(relay, query, deadline, cancelled)
            })
        }
    }

    impl Drop for NativeObserver {
        fn drop(&mut self) {
            self.interface_query_cancelled
                .store(true, Ordering::Release);
            let Some(ingress) = self.ingress.take() else {
                return;
            };
            ingress.enabled.store(false, Ordering::Release);
            drop(self.power.take());
            let mut failed = false;
            for handle in self.registrations {
                if handle.is_invalid() {
                    continue;
                }
                let status = unsafe { CancelMibChangeNotify2(handle) };
                if status != ERROR_SUCCESS {
                    log::warn!("Failed to cancel Windows route notification ({})", status.0);
                    failed = true;
                }
            }
            if failed {
                // A callback can still hold the original context pointer.
                MIB_DISABLED.store(true, Ordering::Release);
                mem::forget(ingress);
            }
        }
    }

    fn mib_status(status: WIN32_ERROR) -> Result<(), WorkerError> {
        if status == ERROR_SUCCESS {
            Ok(())
        } else {
            log::warn!(
                "Failed to register Windows route notification ({})",
                status.0
            );
            Err(WorkerError::Unavailable)
        }
    }

    fn event_time(ms: u64) -> Result<BootInstant, WorkerError> {
        boot_instant_from_millis(ms).map_err(|_| WorkerError::Clock)
    }

    unsafe extern "system" fn route_changed(
        context: *const c_void,
        row: *const MIB_IPFORWARD_ROW2,
        notification: MIB_NOTIFICATION_TYPE,
    ) {
        let at = unsafe { GetTickCount64() };
        let Some(change) = Change::from_notification(notification.0, !row.is_null()) else {
            return;
        };
        let ingress = unsafe { &*context.cast::<Ingress>() };
        let route = unsafe { read_route(row) };
        ingress.push(
            RouteEvent {
                change,
                row: EventRow::Route(route),
            },
            at,
        );
    }

    unsafe extern "system" fn address_changed(
        context: *const c_void,
        row: *const MIB_UNICASTIPADDRESS_ROW,
        notification: MIB_NOTIFICATION_TYPE,
    ) {
        let at = unsafe { GetTickCount64() };
        let Some(change) = Change::from_notification(notification.0, !row.is_null()) else {
            return;
        };
        let ingress = unsafe { &*context.cast::<Ingress>() };
        let (index, luid, address) = unsafe {
            (
                (*row).InterfaceIndex,
                (*row).InterfaceLuid.Value,
                (*row).Address,
            )
        };
        let interface = Interface { index, luid };
        let row = EventRow::Address(interface, sockaddr_ip(address));
        ingress.push(RouteEvent { change, row }, at);
    }

    unsafe extern "system" fn interface_changed(
        context: *const c_void,
        row: *const MIB_IPINTERFACE_ROW,
        notification: MIB_NOTIFICATION_TYPE,
    ) {
        let at = unsafe { GetTickCount64() };
        let Some(change) = Change::from_notification(notification.0, !row.is_null()) else {
            return;
        };
        let ingress = unsafe { &*context.cast::<Ingress>() };
        let (index, luid, family) = unsafe {
            (
                (*row).InterfaceIndex,
                (*row).InterfaceLuid.Value,
                (*row).Family,
            )
        };
        let interface = Interface { index, luid };
        let ipv4 = match family {
            AF_INET => Some(true),
            AF_INET6 => Some(false),
            _ => None,
        };
        let row = EventRow::Interface(interface, ipv4);
        ingress.push(RouteEvent { change, row }, at);
    }

    unsafe fn read_route(row: *const MIB_IPFORWARD_ROW2) -> RawRoute {
        unsafe {
            RawRoute {
                interface: Interface {
                    index: (*row).InterfaceIndex,
                    luid: (*row).InterfaceLuid.Value,
                },
                prefix: sockaddr_ip((*row).DestinationPrefix.Prefix),
                prefix_len: (*row).DestinationPrefix.PrefixLength,
                next_hop: sockaddr_ip((*row).NextHop),
            }
        }
    }

    fn interface_connected(
        interface: Interface,
        ipv4: bool,
        cancelled: &Arc<AtomicBool>,
    ) -> Result<Option<bool>, WorkerError> {
        let result = bounded_query(cancelled, move |deadline, cancelled| {
            check_query_live(deadline, cancelled)?;
            require_system_compartment()?;
            let mut row = MIB_IPINTERFACE_ROW {
                Family: if ipv4 { AF_INET } else { AF_INET6 },
                InterfaceLuid: NET_LUID_LH {
                    Value: interface.luid,
                },
                InterfaceIndex: interface.index,
                ..Default::default()
            };
            check_query_live(deadline, cancelled)?;
            let status = unsafe { GetIpInterfaceEntry(&mut row) };
            check_query_live(deadline, cancelled)?;
            match status {
                ERROR_SUCCESS => Ok(row.Connected
                    && row.InterfaceIndex == interface.index
                    && unsafe { row.InterfaceLuid.Value } == interface.luid),
                ERROR_FILE_NOT_FOUND | ERROR_NOT_FOUND => Ok(false),
                _ => Err(query_error(status)),
            }
        });
        match result {
            Ok(connected) => Ok(Some(connected)),
            Err(RouteError::Clock) => Err(WorkerError::Clock),
            Err(RouteError::ObserverUnavailable) => Err(WorkerError::Unavailable),
            Err(error) => {
                log::trace!("Could not read Windows IP interface status: {error}");
                Ok(None)
            }
        }
    }

    fn select_route(
        relay: SocketAddr,
        query: Query,
        deadline: BootInstant,
        cancelled: &AtomicBool,
    ) -> QueryResult {
        check_query_live(deadline, cancelled)?;
        require_system_compartment()?;
        let route = best_route(relay, deadline, cancelled)?;
        if let Query::Inspect(port) = query {
            return Ok((route, port, None));
        }

        let wildcard = if relay.is_ipv4() {
            IpAddr::V4(Ipv4Addr::UNSPECIFIED)
        } else {
            IpAddr::V6(Ipv6Addr::UNSPECIFIED)
        };
        check_query_live(deadline, cancelled)?;
        let socket = UdpSocket::bind(SocketAddr::new(wildcard, 0));
        check_query_live(deadline, cancelled)?;
        let socket = socket.map_err(RouteError::Socket)?;
        let port = socket.local_addr();
        check_query_live(deadline, cancelled)?;
        let port = port.map_err(RouteError::Socket)?.port();

        let confirmed = best_route(relay, deadline, cancelled)?;
        if confirmed.key != route.key || confirmed.identity.prefix != route.identity.prefix {
            return Err(RouteError::Stale);
        }
        Ok((confirmed, port, Some(socket)))
    }

    fn best_route(
        relay: SocketAddr,
        deadline: BootInstant,
        cancelled: &AtomicBool,
    ) -> Result<IdentifiedRoute, RouteError> {
        let destination = sockaddr(relay);
        let mut index = 0;
        check_query_live(deadline, cancelled)?;
        let status = unsafe { GetBestInterfaceEx(addr_of!(destination).cast(), &mut index) };
        check_query_live(deadline, cancelled)?;
        query_status(WIN32_ERROR(status))?;
        if index == 0 {
            return Err(RouteError::NoRoute);
        }
        let mut route = MIB_IPFORWARD_ROW2::default();
        let mut source = SOCKADDR_INET::default();
        check_query_live(deadline, cancelled)?;
        let status =
            unsafe { GetBestRoute2(None, index, None, &destination, 0, &mut route, &mut source) };
        check_query_live(deadline, cancelled)?;
        query_status(status)?;

        let identity = unsafe { read_route(&route) }
            .identity(NET_IF_COMPARTMENT_ID_PRIMARY)
            .ok_or(RouteError::NoRoute)?;
        let source = sockaddr_ip(source)
            .and_then(|addr| scoped_ip(addr, index))
            .ok_or(RouteError::NoRoute)?;
        let next_hop = identity.next_hop.ok_or(RouteError::NoRoute)?;
        let relay_scope = match relay {
            SocketAddr::V4(_) => 0,
            SocketAddr::V6(addr) => addr.scope_id(),
        };
        if identity.interface != index
            || !identity.prefix.covers(relay.ip())
            || source.ip.is_ipv4() != relay.is_ipv4()
            || source.scope != relay_scope
            || (relay_scope != 0 && relay_scope != index)
        {
            return Err(RouteError::NoRoute);
        }
        Ok(IdentifiedRoute {
            key: RouteKey {
                relay,
                source,
                interface: index,
                interface_luid: identity.interface_luid,
                next_hop,
                table: identity.table,
            },
            identity,
        })
    }

    fn query_status(status: WIN32_ERROR) -> Result<(), RouteError> {
        if status == ERROR_SUCCESS {
            Ok(())
        } else {
            Err(query_error(status))
        }
    }

    fn query_error(status: WIN32_ERROR) -> RouteError {
        match status {
            ERROR_FILE_NOT_FOUND
            | ERROR_NETWORK_UNREACHABLE
            | ERROR_HOST_UNREACHABLE
            | ERROR_NOT_FOUND
            | ERROR_NO_DATA => RouteError::NoRoute,
            _ => RouteError::Socket(io::Error::from_raw_os_error(status.0 as i32)),
        }
    }

    fn sockaddr(addr: SocketAddr) -> SOCKADDR_INET {
        match addr {
            SocketAddr::V4(addr) => SOCKADDR_INET {
                Ipv4: SOCKADDR_IN {
                    sin_family: AF_INET,
                    sin_port: addr.port().to_be(),
                    sin_addr: IN_ADDR {
                        S_un: IN_ADDR_0 {
                            S_addr: u32::from_ne_bytes(addr.ip().octets()),
                        },
                    },
                    sin_zero: [0; 8],
                },
            },
            SocketAddr::V6(addr) => SOCKADDR_INET {
                Ipv6: SOCKADDR_IN6 {
                    sin6_family: AF_INET6,
                    sin6_port: addr.port().to_be(),
                    sin6_flowinfo: 0,
                    sin6_addr: IN6_ADDR {
                        u: IN6_ADDR_0 {
                            Byte: addr.ip().octets(),
                        },
                    },
                    Anonymous: SOCKADDR_IN6_0 {
                        sin6_scope_id: addr.scope_id(),
                    },
                },
            },
        }
    }

    fn sockaddr_ip(addr: SOCKADDR_INET) -> Option<ScopedIp> {
        unsafe {
            match addr.si_family {
                AF_INET => Some(ScopedIp {
                    ip: Ipv4Addr::from(addr.Ipv4.sin_addr.S_un.S_addr.to_ne_bytes()).into(),
                    scope: 0,
                }),
                AF_INET6 => Some(ScopedIp {
                    ip: Ipv6Addr::from(addr.Ipv6.sin6_addr.u.Byte).into(),
                    scope: addr.Ipv6.Anonymous.sin6_scope_id,
                }),
                _ => None,
            }
        }
    }

    type PowerRegister = unsafe extern "system" fn(
        REGISTER_NOTIFICATION_FLAGS,
        HANDLE,
        *mut *mut c_void,
    ) -> WIN32_ERROR;
    type PowerUnregister = unsafe extern "system" fn(HPOWERNOTIFY) -> WIN32_ERROR;
    static POWER_FUNCTIONS: OnceLock<
        Result<Option<(PowerRegister, PowerUnregister)>, WorkerError>,
    > = OnceLock::new();
    static POWER_WAKE: OnceLock<Result<WakeEvent, WorkerError>> = OnceLock::new();
    static POWER_GENERATION: Mutex<super::PowerRegistry<()>> =
        Mutex::new(super::PowerRegistry::new());
    static POWER_ACTIVE_GENERATION: AtomicUsize = AtomicUsize::new(0);
    static POWER_DISABLED: AtomicBool = AtomicBool::new(false);

    fn power_wake() -> Result<&'static WakeEvent, WorkerError> {
        POWER_WAKE
            .get_or_init(|| WakeEvent::new().map_err(|_| WorkerError::Alarm))
            .as_ref()
            .map_err(|error| *error)
    }

    struct PowerNotification {
        generation: usize,
        handle: HPOWERNOTIFY,
        unregister: PowerUnregister,
        wake: &'static WakeEvent,
    }

    impl PowerNotification {
        fn start() -> Result<Option<Self>, WorkerError> {
            let Some((register, unregister)) =
                (*POWER_FUNCTIONS.get_or_init(load_power_functions))?
            else {
                return Ok(None);
            };
            if POWER_DISABLED.load(Ordering::Acquire) {
                return Err(WorkerError::Alarm);
            }
            let wake = power_wake()?;
            let mut registry = POWER_GENERATION.lock().unwrap();
            let generation = registry.register(()).ok_or(WorkerError::Alarm)?;
            POWER_ACTIVE_GENERATION.store(generation, Ordering::Release);
            let mut params = DEVICE_NOTIFY_SUBSCRIBE_PARAMETERS {
                Callback: Some(power_changed),
                Context: ptr::without_provenance_mut(generation),
            };
            let mut handle = ptr::null_mut();
            let status = unsafe {
                register(
                    DEVICE_NOTIFY_CALLBACK,
                    HANDLE(ptr::from_mut(&mut params).cast()),
                    &mut handle,
                )
            };
            if status != ERROR_SUCCESS {
                POWER_ACTIVE_GENERATION.store(0, Ordering::Release);
                registry.unregister(generation);
                log::warn!(
                    "Failed to register Windows suspend/resume notification ({})",
                    status.0
                );
                return Err(WorkerError::Alarm);
            }
            Ok(Some(Self {
                generation,
                handle: HPOWERNOTIFY(handle as isize),
                unregister,
                wake,
            }))
        }
    }

    impl Drop for PowerNotification {
        fn drop(&mut self) {
            let mut registry = POWER_GENERATION.lock().unwrap();
            POWER_ACTIVE_GENERATION.store(0, Ordering::Release);
            let status = unsafe { (self.unregister)(self.handle) };
            if status != ERROR_SUCCESS {
                POWER_DISABLED.store(true, Ordering::Release);
                log::warn!(
                    "Failed to cancel Windows suspend/resume notification ({})",
                    status.0
                );
            }
            registry.unregister(self.generation);
        }
    }

    fn load_power_functions() -> Result<Option<(PowerRegister, PowerUnregister)>, WorkerError> {
        let mut directory = [0_u16; 260];
        let length =
            unsafe { GetSystemDirectoryW(directory.as_mut_ptr(), directory.len() as u32) } as usize;
        if length == 0 || length >= directory.len() {
            return Err(WorkerError::Alarm);
        }
        let mut path = directory[..length].to_vec();
        path.extend("\\powrprof.dll\0".encode_utf16());
        // Keep the module loaded for the lifetime of the cached entry points.
        let module = unsafe { LoadLibraryW(path.as_ptr()) };
        if module.is_null() {
            return Err(WorkerError::Alarm);
        }
        let register =
            unsafe { GetProcAddress(module, c"PowerRegisterSuspendResumeNotification".as_ptr()) };
        let register_missing =
            register.is_null() && unsafe { GetLastError() } == ERROR_PROC_NOT_FOUND;
        let unregister =
            unsafe { GetProcAddress(module, c"PowerUnregisterSuspendResumeNotification".as_ptr()) };
        let unregister_missing =
            unregister.is_null() && unsafe { GetLastError() } == ERROR_PROC_NOT_FOUND;
        if register_missing && unregister_missing {
            return Ok(None);
        }
        if register.is_null() || unregister.is_null() {
            return Err(WorkerError::Alarm);
        }
        Ok(Some(unsafe {
            (
                mem::transmute::<_, PowerRegister>(register),
                mem::transmute::<_, PowerUnregister>(unregister),
            )
        }))
    }

    unsafe extern "system" fn power_changed(
        context: *const c_void,
        event: u32,
        _setting: *const c_void,
    ) -> u32 {
        if matches!(event, PBT_APMRESUMEAUTOMATIC | PBT_APMRESUMESUSPEND) {
            let token = context.addr();
            if token != 0 && POWER_ACTIVE_GENERATION.load(Ordering::Acquire) == token {
                if let Some(Ok(wake)) = POWER_WAKE.get() {
                    wake.signal();
                }
            }
        }
        ERROR_SUCCESS.0
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{cell::Cell, net::SocketAddrV6};

    #[test]
    fn relay_support_requires_a_unicast_address_and_matching_scope() {
        for relay in [
            "192.0.2.7:21117",
            "[2001:db8::7]:21117",
            "[fe80::7%12]:21117",
        ] {
            assert!(supports_relay(relay.parse().unwrap()), "{relay}");
        }
        for relay in [
            "192.0.2.7:0",
            "0.0.0.0:21117",
            "255.255.255.255:21117",
            "224.0.0.1:21117",
            "[::]:21117",
            "[ff02::1%12]:21117",
            "[::ffff:192.0.2.7]:21117",
            "[fe80::7]:21117",
            "[2001:db8::7%12]:21117",
        ] {
            assert!(!supports_relay(relay.parse().unwrap()), "{relay}");
        }
        let flowinfo = SocketAddrV6::new("2001:db8::7".parse().unwrap(), 21117, 1, 0);
        assert!(!supports_relay(flowinfo.into()));
    }

    #[test]
    fn boot_clock_conversion_is_checked_and_finite_waits_round_up() {
        assert_eq!(boot_instant_from_millis(3).unwrap(), BootInstant(3_000_000));
        assert!(matches!(
            boot_instant_from_millis(u64::MAX / NANOS_PER_MILLI + 1),
            Err(RouteError::Clock)
        ));

        let now = BootInstant(9_000_000);
        assert_eq!(wait_timeout_ms(now, None), INFINITE);
        assert_eq!(wait_timeout_ms(now, Some(BootInstant(now.0 - 1))), 0);
        assert_eq!(wait_timeout_ms(now, Some(now)), 0);
        assert_eq!(wait_timeout_ms(now, Some(BootInstant(now.0 + 1))), 1);
        assert_eq!(
            wait_timeout_ms(now, Some(BootInstant(u64::MAX))),
            INFINITE - 1
        );
    }

    fn address(ip: &str, scope: u32) -> ScopedIp {
        ScopedIp {
            ip: ip.parse().unwrap(),
            scope,
        }
    }

    #[test]
    fn prefix_and_next_hop_preserve_family_and_interface_scope() {
        let ipv6 = address("2001:db8::", 0).ip;
        let prefix = parse_prefix(ipv6, 64).unwrap();
        assert_eq!(prefix.bits, 64);
        assert!(prefix.covers(address("2001:db8::8", 0).ip));
        assert!(parse_prefix(ipv6, 129).is_none());
        assert!(parse_prefix(address("192.0.2.0", 0).ip, 33).is_none());
        assert_eq!(
            parse_next_hop(address("::", 0), prefix, 12),
            Some(RouteNextHop::Direct)
        );
        assert_eq!(
            parse_next_hop(address("fe80::1", 0), prefix, 12),
            Some(RouteNextHop::Gateway(address("fe80::1", 12)))
        );
        assert!(parse_next_hop(address("fe80::1", 13), prefix, 12).is_none());
        assert!(parse_next_hop(address("192.0.2.1", 0), prefix, 12).is_none());
    }

    #[test]
    fn notification_hints_distinguish_lookups_from_loss() {
        assert!(Change::from_notification(3, false).is_none());
        let interface = Interface {
            index: 12,
            luid: 84,
        };
        let source = address("192.0.2.7", 0);
        let route = RawRoute {
            interface,
            prefix: Some(address("192.0.2.0", 0)),
            prefix_len: 24,
            next_hop: Some(address("0.0.0.0", 0)),
        };
        let route_event = EventRow::Route(route);
        let address_event = EventRow::Address(interface, Some(source));
        let interface_event = EventRow::Interface(interface, Some(true));
        let hint = |row, notification, connected| {
            RouteEvent {
                change: Change::from_notification(notification, true).unwrap(),
                row,
            }
            .hint(1, connected)
        };
        for notification in [0, 1] {
            assert!(matches!(hint(route_event, notification, None),
                Hint::RouteChanged(prefix) if prefix == route.prefix().unwrap()));
        }
        match hint(route_event, 2, None) {
            Hint::RouteRemoved(removed) => {
                assert_eq!(removed.interface, 12);
                assert_eq!(removed.prefix, route.prefix().unwrap());
                assert_eq!(removed.next_hop, Some(RouteNextHop::Direct));
                assert_eq!(removed.table, Some(1));
                #[cfg(target_os = "windows")]
                assert_eq!(removed.interface_luid, 84);
            }
            hint => panic!("Unexpected hint: {hint:?}"),
        }
        assert!(matches!(hint(address_event, 1, None), Hint::Lookup));
        assert!(matches!(hint(address_event, 2, None),
            Hint::AddressRemoved { interface: 12, source: removed, .. } if removed == source));

        assert!(matches!(hint(interface_event, 0, Some(true)), Hint::Lookup));
        assert!(matches!(hint(interface_event, 0, None), Hint::Lookup));
        assert!(matches!(hint(interface_event, 1, None), Hint::Lookup));
        for event in [
            hint(interface_event, 2, None),
            hint(interface_event, 0, Some(false)),
        ] {
            #[cfg(target_os = "windows")]
            assert!(matches!(
                event,
                Hint::InterfaceDown {
                    interface: 12,
                    interface_luid: 84,
                    ipv4: true
                }
            ));
            #[cfg(not(target_os = "windows"))]
            assert!(matches!(event, Hint::InterfaceDown(12)));
        }
    }

    #[test]
    fn delayed_power_notifications_cannot_wake_a_new_generation() {
        let mut registry = PowerRegistry::new();
        let first = Cell::new(0);
        let second = Cell::new(0);
        let dispatch = |registry: &PowerRegistry<&Cell<u32>>, token| {
            if let Some(wake) = registry.wake_for(token) {
                wake.set(wake.get() + 1);
            }
        };

        let retired = registry.register(&first).unwrap();
        dispatch(&registry, retired);
        assert_eq!(first.get(), 1);
        registry.unregister(retired);
        dispatch(&registry, retired);

        let active = registry.register(&second).unwrap();
        assert!(active > retired);
        dispatch(&registry, retired);
        assert_eq!((first.get(), second.get()), (1, 0));
        dispatch(&registry, active);
        assert_eq!(second.get(), 1);
    }
}
