use std::{error::Error, fmt};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Preference {
    Auto,
    PreferTcp,
    PreferUdp,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ParsePreferenceError;

impl fmt::Display for ParsePreferenceError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("unknown transport preference")
    }
}

impl Error for ParsePreferenceError {}

impl Preference {
    pub fn parse(value: &str) -> Result<Option<Self>, ParsePreferenceError> {
        match value {
            "" => Ok(None),
            "auto" => Ok(Some(Self::Auto)),
            "prefer_tcp" => Ok(Some(Self::PreferTcp)),
            "prefer_udp" => Ok(Some(Self::PreferUdp)),
            _ => Err(ParsePreferenceError),
        }
    }
}

pub fn resolve(
    session: Option<Preference>,
    peer: Option<Preference>,
    host: Option<Preference>,
    deployment: Option<Preference>,
) -> Preference {
    session
        .or(peer)
        .or(host)
        .or(deployment)
        .unwrap_or(Preference::Auto)
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Wire {
    Tcp,
    Udp,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum WireSet {
    Neither,
    Tcp,
    Udp,
    Both,
}

impl WireSet {
    pub fn intersect(self, other: Self) -> Self {
        match (self, other) {
            (Self::Both, wires) | (wires, Self::Both) => wires,
            (Self::Tcp, Self::Tcp) => Self::Tcp,
            (Self::Udp, Self::Udp) => Self::Udp,
            _ => Self::Neither,
        }
    }

    pub fn is_subset(self, other: Self) -> bool {
        self.intersect(other) == self
    }

    pub fn contains(self, wire: Wire) -> bool {
        matches!(self, Self::Both)
            || matches!(
                (self, wire),
                (Self::Tcp, Wire::Tcp) | (Self::Udp, Wire::Udp)
            )
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Candidate {
    /// Every wire the candidate can use, including during probing.
    pub possible_wires: WireSet,
    pub selected_wire: Option<Wire>,
    pub relayed: bool,
    pub uses_required_proxy: bool,
}

pub fn is_eligible(
    candidate: Candidate,
    allowed_wires: WireSet,
    relay_only: bool,
    proxy_required: bool,
) -> bool {
    // An eligible candidate may probe, so every wire it can use must be allowed.
    candidate.possible_wires != WireSet::Neither
        && candidate.possible_wires.is_subset(allowed_wires)
        && candidate
            .selected_wire
            .map_or(true, |wire| candidate.possible_wires.contains(wire))
        && (!relay_only || candidate.relayed)
        && (!proxy_required || candidate.uses_required_proxy)
}

/// Sort eligible candidates by this key, keeping their original order on ties.
pub fn rank(preference: Preference, candidate: Candidate) -> (u8, u8) {
    let relay_rank = u8::from(candidate.relayed);
    let preferred_wire = match preference {
        Preference::Auto => return (0, relay_rank),
        Preference::PreferTcp => Wire::Tcp,
        Preference::PreferUdp => Wire::Udp,
    };
    let wire = candidate.selected_wire.or(match candidate.possible_wires {
        WireSet::Tcp => Some(Wire::Tcp),
        WireSet::Udp => Some(Wire::Udp),
        WireSet::Neither | WireSet::Both => None,
    });
    let wire_rank = match wire {
        Some(wire) if wire == preferred_wire => 0,
        None => 1,
        Some(_) => 2,
    };
    (wire_rank, relay_rank)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preference_parsing_and_precedence() {
        use Preference::{Auto, PreferTcp, PreferUdp};

        for (value, expected) in [
            ("", Ok(None)),
            ("auto", Ok(Some(Auto))),
            ("prefer_tcp", Ok(Some(PreferTcp))),
            ("prefer_udp", Ok(Some(PreferUdp))),
            ("udp", Err(ParsePreferenceError)),
            ("AUTO", Err(ParsePreferenceError)),
        ] {
            assert_eq!(Preference::parse(value), expected, "{value:?}");
        }

        let inherit = Preference::parse("").unwrap();
        let explicit_auto = Preference::parse("auto").unwrap();
        for (session, peer, host, deployment, expected) in [
            (explicit_auto, Some(PreferTcp), None, None, Auto),
            (Some(PreferUdp), Some(PreferTcp), None, None, PreferUdp),
            (inherit, explicit_auto, Some(PreferTcp), None, Auto),
            (inherit, Some(PreferTcp), Some(PreferUdp), None, PreferTcp),
            (inherit, inherit, explicit_auto, Some(PreferUdp), Auto),
            (
                inherit,
                inherit,
                Some(PreferUdp),
                Some(PreferTcp),
                PreferUdp,
            ),
            (inherit, inherit, inherit, Some(PreferTcp), PreferTcp),
            (inherit, inherit, inherit, inherit, Auto),
        ] {
            assert_eq!(resolve(session, peer, host, deployment), expected);
        }
    }

    #[test]
    fn eligibility_checks_all_possible_wires_and_route_constraints() {
        use WireSet::{Both, Neither, Tcp, Udp};

        for (left, right, expected) in [(Both, Tcp, Tcp), (Tcp, Udp, Neither), (Both, Both, Both)] {
            assert_eq!(left.intersect(right), expected);
            assert_eq!(right.intersect(left), expected);
        }

        let tcp = Candidate {
            possible_wires: Tcp,
            selected_wire: None,
            relayed: false,
            uses_required_proxy: false,
        };
        let webrtc = Candidate {
            possible_wires: Both,
            ..tcp
        };
        let selected_webrtc = Candidate {
            selected_wire: Some(Wire::Tcp),
            ..webrtc
        };
        let mismatched = Candidate {
            selected_wire: Some(Wire::Udp),
            ..tcp
        };
        let no_wire = Candidate {
            possible_wires: Neither,
            ..tcp
        };
        let relayed_tcp = Candidate {
            relayed: true,
            uses_required_proxy: true,
            ..tcp
        };
        for (candidate, allowed, relay_only, proxy_required, expected) in [
            (tcp, Tcp, false, false, true),
            (tcp, Udp, false, false, false),
            (tcp, Neither, false, false, false),
            (webrtc, Tcp, false, false, false),
            (webrtc, Both, false, false, true),
            (selected_webrtc, Tcp, false, false, false),
            (mismatched, Both, false, false, false),
            (no_wire, Both, false, false, false),
            (tcp, Tcp, true, false, false),
            (tcp, Tcp, false, true, false),
            (relayed_tcp, Tcp, true, true, true),
        ] {
            assert_eq!(
                is_eligible(candidate, allowed, relay_only, proxy_required),
                expected,
                "{candidate:?} with {allowed:?}, relay_only={relay_only}, proxy_required={proxy_required}"
            );
        }
    }

    #[test]
    fn ranks_wire_preference_before_route_and_keeps_ties_stable() {
        let direct_tcp = Candidate {
            possible_wires: WireSet::Tcp,
            selected_wire: None,
            relayed: false,
            uses_required_proxy: false,
        };
        let direct_udp = Candidate {
            possible_wires: WireSet::Udp,
            ..direct_tcp
        };
        let udp_relay = Candidate {
            relayed: true,
            ..direct_udp
        };
        let tcp_relay = Candidate {
            relayed: true,
            ..direct_tcp
        };
        let unknown = Candidate {
            possible_wires: WireSet::Both,
            ..direct_tcp
        };
        let selected_udp = Candidate {
            selected_wire: Some(Wire::Udp),
            ..unknown
        };
        let candidates = [
            udp_relay,
            direct_tcp,
            tcp_relay,
            unknown,
            selected_udp,
            direct_udp,
        ];

        for (preference, expected) in [
            (
                Preference::PreferUdp,
                [
                    selected_udp,
                    direct_udp,
                    udp_relay,
                    unknown,
                    direct_tcp,
                    tcp_relay,
                ],
            ),
            (
                Preference::PreferTcp,
                [
                    direct_tcp,
                    tcp_relay,
                    unknown,
                    selected_udp,
                    direct_udp,
                    udp_relay,
                ],
            ),
            (
                Preference::Auto,
                [
                    direct_tcp,
                    unknown,
                    selected_udp,
                    direct_udp,
                    udp_relay,
                    tcp_relay,
                ],
            ),
        ] {
            let mut ranked = candidates;
            ranked.sort_by_key(|&candidate| rank(preference, candidate));
            assert_eq!(ranked, expected, "{preference:?}");
        }
    }
}
