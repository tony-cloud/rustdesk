#![allow(dead_code)]

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "macos")]
mod macos;
#[cfg(target_os = "macos")]
pub(crate) mod macos_sources;
mod observer;
#[cfg(any(target_os = "windows", test))]
mod windows;

#[allow(unused_imports)]
pub(crate) use observer::{subscribe, RouteLease};

use std::{
    fmt, io,
    net::{IpAddr, SocketAddr, UdpSocket},
    time::Duration,
};

pub(crate) fn supports_recovery_relay(relay: SocketAddr) -> bool {
    #[cfg(target_os = "linux")]
    {
        linux::supports_relay(relay)
    }
    #[cfg(target_os = "macos")]
    {
        macos::supports_relay(relay)
    }
    #[cfg(target_os = "windows")]
    {
        windows::supports_relay(relay)
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "windows")))]
    {
        let _ = relay;
        false
    }
}

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub(crate) struct BootInstant(u64);

impl BootInstant {
    pub(crate) fn now() -> Result<Self, RouteError> {
        #[cfg(target_os = "linux")]
        {
            linux::now()
        }
        #[cfg(target_os = "macos")]
        {
            macos::now()
        }
        #[cfg(target_os = "windows")]
        {
            windows::now()
        }
        #[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "windows")))]
        {
            Err(RouteError::Unsupported)
        }
    }

    pub(crate) fn checked_add(self, delay: Duration) -> Option<Self> {
        let nanos = u64::try_from(delay.as_nanos()).ok()?;
        self.0.checked_add(nanos).map(Self)
    }

    pub(crate) fn saturating_duration_since(self, earlier: Self) -> Duration {
        Duration::from_nanos(self.0.saturating_sub(earlier.0))
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum RoutePolicyDecision {
    /// The exact relay and purpose are authorized in a system-routed context.
    System,
    Denied,
    Unsupported,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct ScopedIp {
    pub(crate) ip: IpAddr,
    pub(crate) scope: u32,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum RouteNextHop {
    Direct,
    Gateway(ScopedIp),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct RouteKey {
    pub(crate) relay: SocketAddr,
    pub(crate) source: ScopedIp,
    pub(crate) interface: u32,
    #[cfg(target_os = "windows")]
    pub(crate) interface_luid: u64,
    pub(crate) next_hop: RouteNextHop,
    pub(crate) table: Option<u32>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct RouteBinding {
    pub(crate) key: RouteKey,
    pub(crate) local_port: u16,
    pub(crate) revision: u64,
    lease: u64,
    policy_generation: u64,
}

#[derive(Debug)]
pub(crate) struct RouteCandidate {
    pub(crate) socket: UdpSocket,
    pub(crate) binding: RouteBinding,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) struct RouteNotice {
    pub(crate) revision: u64,
    pub(crate) observed_at: Option<BootInstant>,
    pub(crate) invalidated_at: Option<BootInstant>,
    pub(crate) gap_at: Option<BootInstant>,
    pub(crate) alarm: Option<BootInstant>,
}

#[derive(Debug)]
pub(crate) enum RouteError {
    NoRoute,
    PolicyDenied,
    Unsupported,
    ObserverUnavailable,
    Clock,
    Alarm,
    Busy,
    Stale,
    Transient,
    Socket(io::Error),
}

impl fmt::Display for RouteError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NoRoute => f.write_str("No usable route to the relay"),
            Self::PolicyDenied => f.write_str("Relay routing is disallowed by policy"),
            Self::Unsupported => f.write_str("Relay routing context is unsupported"),
            Self::ObserverUnavailable => f.write_str("Route observation is unavailable"),
            Self::Clock => f.write_str("The boot clock is unavailable"),
            Self::Alarm => f.write_str("The route alarm is unavailable"),
            Self::Busy => f.write_str("A relay route query is already in progress"),
            Self::Stale => f.write_str("The relay route selection changed"),
            Self::Transient => f.write_str("The relay route query could not complete"),
            Self::Socket(error) => write!(f, "Relay socket error: {error}"),
        }
    }
}

impl std::error::Error for RouteError {}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct Prefix {
    ip: IpAddr,
    bits: u8,
}

impl Prefix {
    fn covers(self, address: IpAddr) -> bool {
        let (prefix, address, width) = match (self.ip, address) {
            (IpAddr::V4(prefix), IpAddr::V4(address)) => (
                u128::from(u32::from(prefix)),
                u128::from(u32::from(address)),
                32,
            ),
            (IpAddr::V6(prefix), IpAddr::V6(address)) => {
                (u128::from(prefix), u128::from(address), 128)
            }
            _ => return false,
        };
        self.bits == 0 || (self.bits <= width && (prefix ^ address) >> (width - self.bits) == 0)
    }
}

#[derive(Clone, Copy, Debug)]
struct RouteIdentity {
    prefix: Prefix,
    interface: u32,
    #[cfg(target_os = "windows")]
    pub(crate) interface_luid: u64,
    next_hop: Option<RouteNextHop>,
    table: Option<u32>,
}

#[derive(Clone, Copy, Debug)]
struct IdentifiedRoute {
    key: RouteKey,
    identity: RouteIdentity,
}

#[derive(Clone, Copy, Debug)]
enum Hint {
    Lookup,
    #[cfg(not(target_os = "windows"))]
    InterfaceDown(u32),
    #[cfg(target_os = "windows")]
    InterfaceDown {
        interface: u32,
        interface_luid: u64,
        ipv4: bool,
    },
    AddressRemoved {
        interface: u32,
        #[cfg(target_os = "windows")]
        interface_luid: u64,
        source: ScopedIp,
    },
    RouteChanged(Prefix),
    RouteRemoved(RouteIdentity),
    Gap,
}
