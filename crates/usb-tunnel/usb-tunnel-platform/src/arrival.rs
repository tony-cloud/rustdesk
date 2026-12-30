use usb_tunnel_policy::{
    classify, classify_incoming, BlockReason, DeviceFacts, PolicyContext, PolicyDecision,
};

// A definitive denial must reach the broker immediately. Only wait for evidence
// the OS can still publish after announcing the device.
pub(super) fn pending(facts: &DeviceFacts, missing_config: bool) -> bool {
    use BlockReason::*;
    use PolicyDecision::*;

    let context = PolicyContext::default();
    let missing_hid = || {
        facts
            .interfaces
            .iter()
            .any(|i| i.class == 3 && i.hid_applications.is_empty())
    };
    match classify(facts, &Default::default(), &context) {
        HardBlocked(MissingInterfaces) => {
            let net = facts.network;
            missing_config && !(net.has_ip || net.has_route || net.carries_session)
        }
        HardBlocked(IncompleteNetwork) => match classify_incoming(facts, &context) {
            Allow | AllowWithWarning(_) => true,
            HardBlocked(UnknownHid) => missing_hid(),
            _ => false,
        },
        HardBlocked(UnknownHid) => missing_hid(),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use usb_tunnel_policy::InterfaceFacts;

    #[test]
    fn arrival_waits_for_os_evidence_but_returns_known_input_immediately() {
        let mut facts = DeviceFacts {
            virtual_bus: Some(false),
            ..Default::default()
        };
        assert!(pending(&facts, true));
        assert!(!pending(&facts, false));
        facts.interfaces.push(InterfaceFacts {
            class: 3,
            ..Default::default()
        });
        facts.network.complete = true;
        assert!(pending(&facts, false));
        facts.interfaces[0].hid_applications.push((0xff00, 1));
        assert!(!pending(&facts, false));
        facts.network.complete = false;
        assert!(pending(&facts, false));
        facts.interfaces[0].hid_applications.push((1, 6));
        assert!(!pending(&facts, false));
    }
}
