use super::{ConnType, Interface, LoginConfigHandler};
use base::config::{keys, transport::Preference};
use hbb_common::{
    bail,
    config::{self, Config, LocalConfig},
    webrtc::is_webrtc_endpoint,
    ResultType,
};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum ForwardTransport {
    Auto,
    Tcp,
    Udp,
    PreferTcp,
    PreferUdp,
}

impl ForwardTransport {
    pub(super) fn for_connection(
        conn_type: ConnType,
        peer: &str,
        interface: &impl Interface,
    ) -> ResultType<Self> {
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
            Self::Udp if !has_kcp => bail!("UDP port forwarding requires a direct KCP connection"),
            Self::Udp => Ok(false),
            // The other rendezvous request still handles the TCP punch.
            Self::PreferUdp if has_kcp => Ok(false),
            _ => Ok(true),
        }
    }

    pub(super) fn check_relay(self, server: &str) -> ResultType<()> {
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

#[cfg(test)]
mod tests {
    use super::*;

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
