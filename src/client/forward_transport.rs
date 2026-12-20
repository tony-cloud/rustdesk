use super::{ConnType, Interface, LoginConfigHandler};
use base::config::{keys, transport::Preference};
use hbb_common::{
    bail,
    config::{self, Config, LocalConfig},
    webrtc::{is_webrtc_endpoint, WebRTCStream},
    ResultType,
};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum ForwardTransport {
    Auto,
    Tcp,
    Udp,
    DesktopUdp,
    WebRtc,
    Quic,
    PreferTcp,
    PreferUdp,
}

impl ForwardTransport {
    pub(super) fn for_connection(
        conn_type: ConnType,
        peer: &str,
        interface: &impl Interface,
    ) -> ResultType<Self> {
        if conn_type == ConnType::DEFAULT_CONN {
            // Another window can change this option between connection rounds.
            let config = interface.get_lch().read().unwrap().load_config();
            let setting = config.options.get(keys::OPTION_CONNECTION_PROTOCOL);
            return Self::desktop_protocol(setting.map(String::as_str).unwrap_or_default(), peer);
        }
        if conn_type != ConnType::PORT_FORWARD {
            return Ok(Self::Auto);
        }
        let choice = Self::from_login(&interface.get_lch().read().unwrap())?;
        if choice == Self::Udp {
            Self::check_udp(
                peer,
                interface.is_force_relay() || Config::is_proxy() || crate::is_udp_disabled(),
                &Self::udp_punch_setting(),
            )?;
        }
        Ok(choice)
    }

    fn desktop_protocol(setting: &str, peer: &str) -> ResultType<Self> {
        let choice = match setting {
            "" | "auto" => Self::Auto,
            "tcp" => Self::Tcp,
            "udp" => Self::DesktopUdp,
            "webrtc" => Self::WebRtc,
            "quic" => Self::Quic,
            _ => bail!("Unknown connection protocol"),
        };
        if !matches!(choice, Self::Auto | Self::Tcp)
            && (hbb_common::is_ip_str(peer) || hbb_common::is_domain_port_str(peer))
        {
            bail!("The selected protocol requires a peer ID");
        }
        Ok(choice)
    }

    pub(super) fn desktop_attempts(self, kcp: bool, webrtc: bool) -> ResultType<Vec<Self>> {
        match self {
            Self::Auto => {
                // Only the offerless TCP request may fall back to the RustDesk relay.
                let mut attempts = vec![Self::Tcp];
                if kcp {
                    attempts.push(Self::DesktopUdp);
                }
                if webrtc {
                    attempts.push(Self::WebRtc);
                }
                Ok(attempts)
            }
            Self::DesktopUdp if !kcp => bail!("UDP requires direct UDP or IPv6 punching"),
            Self::WebRtc if !webrtc => bail!("WebRTC is unavailable with these network settings"),
            Self::Quic => bail!("QUIC requires a configured Transport V1 relay"),
            _ => Ok(vec![self]),
        }
    }

    fn from_login(login: &LoginConfigHandler) -> ResultType<Self> {
        let setting = if login.port_forward_transport.is_empty() {
            login
                .config
                .options
                .get(keys::OPTION_PORT_FORWARD_TRANSPORT)
                .map(String::as_str)
                .unwrap_or_default()
        } else {
            &login.port_forward_transport
        };
        Ok(match setting {
            "tcp" => Self::Tcp,
            "udp" => Self::Udp,
            "auto" => Self::Auto,
            "" => match Preference::parse(&login.get_option(keys::OPTION_TRANSPORT_PREFERENCE)) {
                Ok(Some(Preference::PreferTcp)) => Self::PreferTcp,
                Ok(Some(Preference::PreferUdp)) => Self::PreferUdp,
                _ => Self::Auto,
            },
            _ => bail!("Unknown port forwarding transport"),
        })
    }

    // Explicit UDP opts in for this tunnel before get_local_option supplies the
    // private-server default. Keep the same policy and user-setting precedence.
    fn udp_punch_setting() -> String {
        let key = keys::OPTION_ENABLE_UDP_PUNCH;
        #[cfg(any(windows, target_os = "linux", target_os = "macos"))]
        if let Some(value) = crate::managed_policy::local_value(key)
            .or_else(|| crate::managed_policy::desktop::local_value(key))
        {
            return value;
        }
        LocalConfig::get_option(key)
    }

    fn check_udp(peer: &str, blocked: bool, setting: &str) -> ResultType<()> {
        if blocked || !config::option2bool(keys::OPTION_ENABLE_UDP_PUNCH, setting) {
            bail!("UDP port forwarding requires a direct KCP connection and UDP punching");
        }
        if hbb_common::is_ip_str(peer) || hbb_common::is_domain_port_str(peer) {
            bail!("UDP port forwarding requires a peer ID");
        }
        Ok(())
    }

    pub(super) fn allow_tcp_punch(self, has_kcp: bool) -> ResultType<bool> {
        match self {
            Self::DesktopUdp if !has_kcp => bail!("No direct UDP or IPv6 connection available"),
            Self::DesktopUdp | Self::WebRtc => Ok(false),
            Self::Udp if !has_kcp => bail!("UDP port forwarding requires a direct KCP connection"),
            Self::Udp => Ok(false),
            // The other rendezvous request still handles the TCP punch.
            Self::PreferUdp if has_kcp => Ok(false),
            _ => Ok(true),
        }
    }

    pub(super) fn check_relay(self, server: &str) -> ResultType<()> {
        if self == Self::DesktopUdp {
            bail!("UDP requires a direct KCP connection");
        }
        if self == Self::WebRtc {
            bail!("No WebRTC connection available");
        }
        if self == Self::Udp {
            bail!("UDP port forwarding requires a direct KCP connection");
        }
        // connect_tcp also recognizes WebRTC endpoints, whose ICE pair may use UDP.
        if self == Self::Tcp && is_webrtc_endpoint(server) {
            bail!("TCP port forwarding requires a TCP relay");
        }
        Ok(())
    }

    pub(super) fn prefers_wire(self) -> bool {
        matches!(self, Self::PreferTcp | Self::PreferUdp)
    }
}

#[derive(Clone, Copy)]
pub(super) struct DesktopPunch {
    pub udp: bool,
    pub ipv6: bool,
    pub webrtc: bool,
}

impl DesktopPunch {
    pub(super) fn enabled(force_relay: bool, policy_relay: bool) -> Self {
        // disable-udp selects the host registration channel. Viewer probes have their own switches.
        let datagrams = !Config::is_proxy();
        Self {
            udp: datagrams && !force_relay && crate::get_udp_punch_enabled(),
            ipv6: datagrams && !force_relay && crate::get_ipv6_punch_enabled(),
            webrtc: datagrams
                && crate::get_webrtc_enabled()
                && (!policy_relay || WebRTCStream::has_turn_server()),
        }
    }
}

#[cfg(feature = "flutter")]
pub(crate) fn desktop_protocols(peer: &str) -> Vec<&'static str> {
    let id = crate::ui_interface::handle_relay_id(peer);
    let mut options = vec!["auto", "tcp"];
    if hbb_common::is_ip_str(id) || hbb_common::is_domain_port_str(id) {
        return options;
    }
    #[cfg(feature = "transport-v1")]
    if crate::transport_v1::policy::viewer_purpose(
        id,
        ConnType::DEFAULT_CONN,
        ConnType::DEFAULT_CONN,
        false,
        false,
        false,
    )
    .is_some()
    {
        if let Some(available) = crate::transport_v1::viewer::quic_configured() {
            return if available {
                vec!["auto", "quic"]
            } else {
                vec!["auto"]
            };
        }
    }
    let relay = peer != id
        || crate::ui_interface::get_peer_option(id.to_owned(), "force-always-relay".into()) == "Y";
    let enabled = DesktopPunch::enabled(relay || config::use_ws(), relay);
    if enabled.udp || enabled.ipv6 {
        options.push("udp");
    }
    if enabled.webrtc {
        options.push("webrtc");
    }
    options
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn desktop_auto_races_separate_requests_with_one_classic_relay() {
        let auto = ForwardTransport::desktop_protocol("", "123456").unwrap();
        let attempts = auto.desktop_attempts(true, true).unwrap();
        assert!(attempts.contains(&ForwardTransport::DesktopUdp));
        assert!(attempts.contains(&ForwardTransport::WebRtc));
        let relays: Vec<_> = attempts
            .into_iter()
            .filter(|leg| leg.check_relay("relay.example:21117").is_ok())
            .collect();
        assert_eq!(relays, [ForwardTransport::Tcp]);
        assert_eq!(auto.desktop_attempts(false, false).unwrap(), relays);
    }

    #[test]
    fn explicit_desktop_protocol_never_downgrades() {
        let select = |setting| ForwardTransport::desktop_protocol(setting, "123456").unwrap();
        for setting in ["udp", "webrtc"] {
            let leg = select(setting);
            assert_eq!(leg.desktop_attempts(true, true).unwrap(), [leg]);
            assert!(leg.desktop_attempts(false, false).is_err());
            assert!(!leg.allow_tcp_punch(true).unwrap());
            assert!(leg.check_relay("relay.example:21117").is_err());
            assert!(ForwardTransport::desktop_protocol(setting, "127.0.0.1").is_err());
        }
        assert!(select("udp").allow_tcp_punch(false).is_err());
        assert_eq!(
            select("tcp").desktop_attempts(true, true).unwrap(),
            [ForwardTransport::Tcp]
        );
        assert!(select("quic").desktop_attempts(true, true).is_err());
        assert!(ForwardTransport::desktop_protocol("unknown", "123456").is_err());
    }

    #[test]
    fn explicit_forward_transport_overrides_soft_preferences() {
        let mut login = LoginConfigHandler::default();
        login.config.options.insert(
            keys::OPTION_TRANSPORT_PREFERENCE.to_owned(),
            "prefer_udp".to_owned(),
        );
        let choice = ForwardTransport::from_login;
        assert_eq!(choice(&login).unwrap(), ForwardTransport::PreferUdp);
        login.config.options.insert(
            keys::OPTION_PORT_FORWARD_TRANSPORT.to_owned(),
            "tcp".to_owned(),
        );
        let tcp = choice(&login).unwrap();
        assert_eq!(tcp, ForwardTransport::Tcp);
        assert!(tcp.check_relay("relay.example:21117").is_ok());
        assert!(tcp.check_relay("webrtc://relay").is_err());
        login.port_forward_transport = "auto".into();
        assert_eq!(choice(&login).unwrap(), ForwardTransport::Auto);
        login.port_forward_transport = "unknown".into();
        assert!(choice(&login).is_err());
    }

    #[test]
    fn strict_udp_needs_an_eligible_peer_and_never_accepts_a_tcp_relay() {
        let login = LoginConfigHandler {
            port_forward_transport: "udp".into(),
            ..Default::default()
        };
        let udp = ForwardTransport::from_login(&login).unwrap();
        assert_eq!(udp, ForwardTransport::Udp);
        assert!(udp.allow_tcp_punch(false).is_err());
        assert!(!udp.allow_tcp_punch(true).unwrap());
        let check = ForwardTransport::check_udp;
        assert!(check("123456", false, "Y").is_ok());
        assert!(check("123456", true, "Y").is_err());
        assert!(check("127.0.0.1", false, "Y").is_err());
        assert!(check("peer.example:21118", false, "Y").is_err());
        assert!(udp.check_relay("relay.example:21117").is_err());
    }

    #[test]
    fn explicit_udp_opts_in_only_when_punching_is_unset_or_enabled() {
        assert!(ForwardTransport::check_udp("123456", false, "").is_ok());
        assert!(ForwardTransport::check_udp("123456", false, "N").is_err());
        assert!(ForwardTransport::check_udp("123456", true, "").is_err());
    }
}
