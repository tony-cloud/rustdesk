use super::{valid_identity, QUIC_FEATURE};
use base::config::transport::{self, Candidate, Preference, Wire, WireSet};
use hbb_common::{
    anyhow::{anyhow, ensure},
    rendezvous_proto::{ConnType, TransportCapabilities},
    ResultType,
};
use std::net::{IpAddr, SocketAddr};

const RECOVERY_PEER_FEATURES: u64 = QUIC_FEATURE | 0x10;
const FILES_RECOVERY_HOST_FEATURES: u64 = QUIC_FEATURE | 0x20;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum PeerProfile {
    Base,
    Recovery,
}

impl PeerProfile {
    pub(super) fn from_mask(mask: u64) -> ResultType<Self> {
        match mask {
            QUIC_FEATURE => Ok(Self::Base),
            RECOVERY_PEER_FEATURES => Ok(Self::Recovery),
            _ => Err(anyhow!("Unsupported Transport V1 peer features")),
        }
    }

    pub(super) fn mask(self) -> u64 {
        match self {
            Self::Base => QUIC_FEATURE,
            Self::Recovery => RECOVERY_PEER_FEATURES,
        }
    }

    pub(super) fn intersect(self, other: Self) -> Self {
        if self == other {
            self
        } else {
            Self::Base
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum HostAdvertisement {
    Base,
    FilesRecovery,
}

impl HostAdvertisement {
    pub(super) fn for_purpose(self, purpose: Purpose) -> PeerProfile {
        if self == Self::FilesRecovery && purpose == Purpose::Files {
            PeerProfile::Recovery
        } else {
            PeerProfile::Base
        }
    }

    pub(super) fn mask(self) -> u64 {
        match self {
            Self::Base => QUIC_FEATURE,
            Self::FilesRecovery => FILES_RECOVERY_HOST_FEATURES,
        }
    }
}

pub(crate) fn files_recovery_enabled() -> bool {
    #[cfg(all(feature = "flutter", target_os = "macos"))]
    {
        static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        *ENABLED.get_or_init(|| {
            std::env::var_os("TCDESK_QUIC_RECOVERY").is_some_and(|value| value == "files")
                && crate::platform::is_installed()
        })
    }
    #[cfg(not(all(feature = "flutter", target_os = "macos")))]
    {
        false
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Purpose {
    Desktop,
    Files,
}

impl Purpose {
    pub(super) fn recovery_relay_supported(self, relay: SocketAddr) -> bool {
        crate::platform::transport_v1::supports_recovery_relay(relay)
    }

    pub(crate) fn from_conn_type(conn_type: ConnType) -> Option<Self> {
        match conn_type {
            ConnType::DEFAULT_CONN => Some(Self::Desktop),
            ConnType::FILE_TRANSFER => Some(Self::Files),
            _ => None,
        }
    }

    pub(crate) fn conn_type(self) -> ConnType {
        match self {
            Self::Desktop => ConnType::DEFAULT_CONN,
            Self::Files => ConnType::FILE_TRANSFER,
        }
    }
}

pub(crate) fn viewer_purpose(
    target: &str,
    requested: ConnType,
    login: ConnType,
    other_server: bool,
    switch_sides: bool,
    hardware_kvm: bool,
) -> Option<Purpose> {
    if requested != login
        || other_server
        || switch_sides
        || hardware_kvm
        || !valid_identity(target)
        || target.contains('@')
        || hbb_common::is_ip_str(target)
        || hbb_common::is_domain_port_str(target)
        || target.trim_matches(['[', ']']).parse::<IpAddr>().is_ok()
        || target.rsplit_once(':').is_some_and(|(host, port)| {
            !host.is_empty() && !port.is_empty() && port.bytes().all(|b| b.is_ascii_digit())
        })
    {
        return None;
    }
    Purpose::from_conn_type(requested)
}

pub(crate) struct PeerCapabilities {
    purposes: Vec<Purpose>,
    pub(super) profile: PeerProfile,
    pub(crate) preference: Option<Preference>,
    pub(crate) allowed_wires: WireSet,
}

impl PeerCapabilities {
    pub(crate) fn parse(caps: &TransportCapabilities) -> ResultType<Self> {
        ensure!(
            caps.special_fields.unknown_fields().iter().next().is_none()
                && caps.profile_id.is_empty()
                && (1..=2).contains(&caps.purposes.len()),
            "Unsupported Transport V1 capabilities"
        );
        let purposes = caps
            .purposes
            .iter()
            .map(|purpose| purpose.enum_value().ok().and_then(Purpose::from_conn_type))
            .collect::<Option<Vec<_>>>()
            .ok_or_else(|| anyhow!("Unsupported Transport V1 purpose"))?;
        let preference = match caps.preference {
            0 => None,
            1 => Some(Preference::Auto),
            2 => Some(Preference::PreferTcp),
            3 => Some(Preference::PreferUdp),
            _ => return Err(anyhow!("Unknown Transport V1 peer preference")),
        };
        let allowed_wires = match caps.allowed_wires {
            0 => WireSet::Neither,
            1 => WireSet::Tcp,
            2 => WireSet::Udp,
            3 => WireSet::Both,
            _ => return Err(anyhow!("Unsupported Transport V1 wire mask")),
        };
        Ok(Self {
            purposes,
            profile: PeerProfile::from_mask(caps.peer_features)?,
            preference,
            allowed_wires,
        })
    }

    pub(super) fn encode(
        purposes: &[Purpose],
        preference: Option<Preference>,
        allowed_wires: WireSet,
        profile: PeerProfile,
    ) -> TransportCapabilities {
        TransportCapabilities {
            peer_features: profile.mask(),
            purposes: purposes
                .iter()
                .map(|purpose| purpose.conn_type().into())
                .collect(),
            preference: match preference {
                None => 0,
                Some(Preference::Auto) => 1,
                Some(Preference::PreferTcp) => 2,
                Some(Preference::PreferUdp) => 3,
            },
            allowed_wires: match allowed_wires {
                WireSet::Neither => 0,
                WireSet::Tcp => 1,
                WireSet::Udp => 2,
                WireSet::Both => 3,
            },
            ..Default::default()
        }
    }

    pub(crate) fn allows(&self, purpose: Purpose) -> bool {
        self.purposes.contains(&purpose)
    }
}

const QUIC_RELAY: Candidate = Candidate {
    possible_wires: WireSet::Udp,
    selected_wire: Some(Wire::Udp),
    relayed: true,
    uses_required_proxy: false,
};

#[derive(Clone, Copy)]
pub(crate) struct RoutePolicy {
    pub(crate) deployment_wires: WireSet,
    pub(crate) local_wires: WireSet,
    pub(crate) relay_only: bool,
    pub(crate) proxy_required: bool,
    pub(crate) websocket_only: bool,
    pub(crate) masking_required: bool,
    pub(crate) data_origin_required: bool,
    pub(crate) unimplemented_mandatory_rule: bool,
    pub(crate) ipv4: bool,
    pub(crate) ipv6: bool,
}

impl RoutePolicy {
    pub(crate) fn allowed_wires(self, peer: Option<&PeerCapabilities>) -> WireSet {
        self.deployment_wires
            .intersect(self.local_wires)
            .intersect(peer.map_or(WireSet::Both, |caps| caps.allowed_wires))
    }

    pub(crate) fn quic_eligible(
        self,
        purpose: Purpose,
        peer: Option<&PeerCapabilities>,
        relay: Option<SocketAddr>,
    ) -> bool {
        !self.websocket_only
            && !self.masking_required
            && !self.data_origin_required
            && !self.unimplemented_mandatory_rule
            && (self.ipv4 || self.ipv6)
            && relay.map_or(
                true,
                |addr| if addr.is_ipv4() { self.ipv4 } else { self.ipv6 },
            )
            && peer.map_or(true, |caps| caps.allows(purpose))
            && transport::is_eligible(
                QUIC_RELAY,
                self.allowed_wires(peer),
                self.relay_only,
                self.proxy_required,
            )
    }

    pub(crate) fn choose(
        self,
        purpose: Purpose,
        peer: Option<&PeerCapabilities>,
        relay: Option<SocketAddr>,
        preferences: ViewerPreferences,
        legacy: Option<PermittedLegacy>,
    ) -> Option<Choice> {
        let preference = transport::resolve(
            preferences.session,
            preferences.saved_peer,
            peer.and_then(|caps| caps.preference),
            preferences.deployment,
        );
        let quic = self.quic_eligible(purpose, peer, relay);
        let legacy = legacy.filter(|legacy| {
            if (self.relay_only && legacy.route != LegacyRoute::Relay)
                || peer.is_some_and(|caps| !caps.allows(purpose))
            {
                return false;
            }
            transport::is_eligible(
                legacy.candidate(),
                self.allowed_wires(peer),
                self.relay_only,
                self.proxy_required,
            )
        });
        match (quic, legacy) {
            (true, Some(legacy))
                if transport::rank(preference, legacy.candidate())
                    < transport::rank(preference, QUIC_RELAY) =>
            {
                Some(Choice::Legacy)
            }
            (true, _) => Some(Choice::Quic),
            (false, Some(_)) => Some(Choice::Legacy),
            (false, None) => None,
        }
    }
}

#[derive(Default)]
pub(crate) struct ViewerPreferences {
    pub(crate) session: Option<Preference>,
    pub(crate) saved_peer: Option<Preference>,
    pub(crate) deployment: Option<Preference>,
}

#[derive(Clone, Copy, Eq, PartialEq)]
pub(crate) enum LegacyRoute {
    Direct,
    Relay,
    Mixed,
}

#[derive(Clone, Copy)]
pub(crate) struct PermittedLegacy {
    possible_wires: WireSet,
    route: LegacyRoute,
    uses_required_proxy: bool,
}

impl PermittedLegacy {
    /// Pass every wire in the ordinary selector's full setup, including its probes.
    pub(crate) fn new(
        allow_legacy_fallback: bool,
        all_paths_enforce_requirements: bool,
        possible_wires: WireSet,
        route: LegacyRoute,
        uses_required_proxy: bool,
    ) -> Option<Self> {
        (allow_legacy_fallback && all_paths_enforce_requirements).then_some(Self {
            possible_wires,
            route,
            uses_required_proxy,
        })
    }

    fn candidate(self) -> Candidate {
        Candidate {
            possible_wires: self.possible_wires,
            selected_wire: None,
            relayed: self.route != LegacyRoute::Direct,
            uses_required_proxy: self.uses_required_proxy,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Choice {
    Quic,
    Legacy,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn host_only_features_project_to_the_signed_session_purpose() {
        let scoped = HostAdvertisement::FilesRecovery;
        assert_eq!(scoped.mask(), 0x21);
        assert!(PeerProfile::from_mask(scoped.mask()).is_err());
        assert_eq!(scoped.for_purpose(Purpose::Desktop).mask(), 0x01);
        assert_eq!(scoped.for_purpose(Purpose::Files).mask(), 0x11);
        for purpose in [Purpose::Desktop, Purpose::Files] {
            assert_eq!(HostAdvertisement::Base.for_purpose(purpose).mask(), 0x01);
            assert_eq!(
                scoped.for_purpose(purpose).intersect(PeerProfile::Base),
                PeerProfile::Base
            );
        }
    }

    #[test]
    fn recovery_requires_a_relay_supported_by_the_local_observer() {
        let mapped = "[::ffff:127.0.0.1]:21117".parse().unwrap();
        let relay = "127.0.0.1:21117".parse().unwrap();
        for purpose in [Purpose::Desktop, Purpose::Files] {
            assert!(!purpose.recovery_relay_supported(mapped));
            assert_eq!(
                purpose.recovery_relay_supported(relay),
                cfg!(any(target_os = "linux", target_os = "macos", windows))
            );
        }
    }

    #[test]
    fn a_route_decision_excludes_incompatible_probes_before_network_work() {
        let desktop = ConnType::DEFAULT_CONN;
        for (target, requested, other, switch, kvm) in [
            ("100@test", desktop, true, false, false),
            ("host.example:21118", desktop, false, false, false),
            ("host.example:٢١١١٨", desktop, false, false, false),
            ("localhost:21118", desktop, false, false, false),
            ("127.0.0.1", desktop, false, false, false),
            ("::1", desktop, false, false, false),
            ("[::1]:21118", desktop, false, false, false),
            ("100", ConnType::VIEW_CAMERA, false, false, false),
            ("100", desktop, false, true, false),
            ("100", desktop, false, false, true),
        ] {
            assert!(viewer_purpose(target, requested, requested, other, switch, kvm).is_none());
        }
        assert!(
            viewer_purpose("100", desktop, ConnType::FILE_TRANSFER, false, false, false).is_none()
        );

        let policy = RoutePolicy {
            deployment_wires: WireSet::Both,
            local_wires: WireSet::Both,
            relay_only: false,
            proxy_required: false,
            websocket_only: false,
            masking_required: false,
            data_origin_required: false,
            unimplemented_mandatory_rule: false,
            ipv4: true,
            ipv6: false,
        };
        let purpose = Purpose::Desktop;
        let direct = PermittedLegacy::new(true, true, WireSet::Tcp, LegacyRoute::Direct, false);
        let mixed = PermittedLegacy::new(true, true, WireSet::Both, LegacyRoute::Mixed, false);
        let host = PeerCapabilities::parse(&PeerCapabilities::encode(
            &[purpose],
            Some(Preference::Auto),
            WireSet::Udp,
            PeerProfile::Base,
        ))
        .unwrap();
        for (peer, preference, legacy, expected) in [
            (None, Preference::Auto, None, Some(Choice::Quic)),
            (None, Preference::Auto, direct, Some(Choice::Legacy)),
            (None, Preference::PreferUdp, direct, Some(Choice::Quic)),
            (None, Preference::Auto, mixed, Some(Choice::Quic)),
            (
                Some(&host),
                Preference::PreferTcp,
                mixed,
                Some(Choice::Quic),
            ),
        ] {
            let preferences = ViewerPreferences {
                session: Some(preference),
                ..Default::default()
            };
            assert_eq!(
                policy.choose(purpose, peer, None, preferences, legacy),
                expected
            );
        }
        for restricted in [
            RoutePolicy {
                proxy_required: true,
                ..policy
            },
            RoutePolicy {
                websocket_only: true,
                ..policy
            },
            RoutePolicy {
                data_origin_required: true,
                ..policy
            },
            RoutePolicy {
                masking_required: true,
                ..policy
            },
            RoutePolicy {
                deployment_wires: WireSet::Tcp,
                ..policy
            },
        ] {
            assert!(!restricted.quic_eligible(purpose, None, None));
        }
        assert!(!policy.quic_eligible(purpose, None, Some("[::1]:4000".parse().unwrap())));
        assert!(!policy.quic_eligible(Purpose::Files, Some(&host), None));
        let empty_host = PeerCapabilities::parse(&PeerCapabilities::encode(
            &[purpose],
            None,
            WireSet::Neither,
            PeerProfile::Base,
        ))
        .unwrap();
        assert_eq!(
            policy.choose(
                purpose,
                Some(&empty_host),
                None,
                ViewerPreferences::default(),
                mixed
            ),
            None,
        );
        let tcp_host = PeerCapabilities::parse(&PeerCapabilities::encode(
            &[purpose],
            None,
            WireSet::Tcp,
            PeerProfile::Base,
        ))
        .unwrap();
        assert!(!policy.quic_eligible(purpose, Some(&tcp_host), None));
    }
}
