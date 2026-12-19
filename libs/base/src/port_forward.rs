use crate::message_proto::PortForward;
use std::{collections::HashSet, net::Ipv6Addr};

pub const MAX_DATAGRAM: usize = 65_507;
pub const MAX_TARGETS: usize = 256;

/// Keep the host unambiguous both in socket addresses and in the approval prompt.
pub fn valid_host(host: &str) -> bool {
    if host.is_empty() || host.len() > 253 {
        return false;
    }
    if host.contains(':') {
        return host
            .strip_prefix('[')
            .and_then(|s| s.strip_suffix(']'))
            .unwrap_or(host)
            .parse::<Ipv6Addr>()
            .is_ok();
    }
    host.strip_suffix('.')
        .unwrap_or(host)
        .split('.')
        .all(|label| {
            (1..=63).contains(&label.len())
                && label
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
        })
}

/// Legacy TCP-only requests have no target list and use their own approval path.
pub fn valid_targets(pf: &PortForward) -> bool {
    let Some(first) = pf.targets.first() else {
        return false;
    };
    if !pf.multiplex || pf.targets.len() > MAX_TARGETS || (pf.targets.len() > 1 && !pf.multi_target)
    {
        return false;
    }
    // An older peer must fail to open a raw TCP socket for a UDP login.
    if first.udp {
        if pf.host != "127.0.0.1" || pf.port != -1 {
            return false;
        }
    } else if pf.host != first.host || pf.port != first.port {
        return false;
    }
    let mut seen = HashSet::new();
    pf.targets.iter().all(|t| {
        (1..=65535).contains(&t.port)
            && valid_host(&t.host)
            && seen.insert((&t.host, t.port, t.udp))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::message_proto::PortForwardTarget;

    #[test]
    fn typed_login_binds_the_primary_target_and_every_protocol() {
        let mut pf = PortForward {
            host: "127.0.0.1".into(),
            port: -1,
            multiplex: true,
            targets: vec![PortForwardTarget {
                host: "::1".into(),
                port: 53,
                udp: true,
                ..Default::default()
            }],
            ..Default::default()
        };
        assert!(valid_targets(&pf));
        pf.port = 53;
        assert!(!valid_targets(&pf));
        pf.targets[0].udp = false;
        assert!(!valid_targets(&pf));
        pf.host = "::1".into();
        assert!(valid_targets(&pf));
        pf.targets.push(pf.targets[0].clone());
        pf.targets[1].udp = true;
        assert!(!valid_targets(&pf));
        pf.multi_target = true;
        assert!(valid_targets(&pf));
        pf.targets[1].udp = false;
        assert!(!valid_targets(&pf));
        pf.targets[1].host = "localhost, UDP example.com".into();
        assert!(!valid_targets(&pf));
        pf.targets[1].host = "[::1]".into();
        assert!(valid_targets(&pf));
        for port in [-1, 0, 65536] {
            pf.targets[1].port = port;
            assert!(!valid_targets(&pf));
        }
        pf.targets[1].port = 65535;
        assert!(valid_targets(&pf));
        pf.multiplex = false;
        assert!(!valid_targets(&pf));
    }
}
