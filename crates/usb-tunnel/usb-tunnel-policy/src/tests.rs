use super::{BlockReason::*, InputKind::*, PolicyDecision::*, WarningKind::*, *};

fn interface(class: u8, subclass: u8, protocol: u8) -> InterfaceFacts {
    InterfaceFacts {
        configuration: 1,
        class,
        subclass,
        protocol,
        ..Default::default()
    }
}

fn device(interfaces: Vec<InterfaceFacts>) -> DeviceFacts {
    DeviceFacts {
        interfaces,
        virtual_bus: Some(false),
        network: NetworkFacts {
            complete: true,
            ..Default::default()
        },
        ..Default::default()
    }
}

fn decision(facts: &DeviceFacts) -> PolicyDecision {
    classify(facts, &PolicyConfig::default(), &PolicyContext::default())
}

#[test]
fn descriptor_and_os_network_detection_are_independent() {
    for (class, subclass, protocol) in [
        (2, 6, 0),
        (2, 13, 0),
        (2, 14, 0),
        (2, 2, 255),
        (0xe0, 1, 3),
        (0xef, 4, 1),
    ] {
        let facts = device(vec![
            interface(8, 6, 80),
            interface(class, subclass, protocol),
        ]);
        assert_eq!(decision(&facts), HardBlocked(NetworkAdapter));
    }
    let mut facts = device(vec![interface(0xff, 0, 0)]);
    facts.vid = 0x0bda;
    facts.pid = 0x8153;
    assert_eq!(decision(&facts), HardBlocked(NetworkAdapter));
    facts.vid = 0x0b95;
    facts.interfaces[0].subclass = 0xff;
    for pid in [0x1790, 0x178a] {
        facts.pid = pid;
        assert_eq!(decision(&facts), HardBlocked(NetworkAdapter));
    }
    facts.pid = 0;
    facts.network.is_nic = true;
    assert_eq!(decision(&facts), HardBlocked(NetworkAdapter));
    assert_eq!(
        classify_incoming(&facts, &PolicyContext::default()),
        HardBlocked(NetworkAdapter)
    );
}

#[test]
fn wired_wireless_and_cellular_descriptors_block_before_a_driver_binds() {
    for (vid, pid, function) in [
        (0, 0, interface(2, 0x0c, 7)),
        (0x0bda, 0x8176, interface(0xff, 0, 0)),
        (0x0bda, 0x8178, interface(0xff, 0xff, 0xff)),
        (0x2001, 0x4a00, interface(0xff, 0xff, 0)),
        (0x05ac, 0x1402, interface(0xff, 0, 0)),
        (0x0b95, 0x7720, interface(0xff, 0, 0)),
        (0x0b95, 0x772a, interface(0xff, 0, 0)),
        (0x0b95, 0x772b, interface(0xff, 0, 0)),
        (0x0b95, 0x7e2b, interface(0xff, 0, 0)),
        (0x0b95, 0x1780, interface(0xff, 0, 0)),
        (0x2c7c, 0x0125, interface(0xff, 0xff, 0xff)),
        (0x2c7c, 0x0306, interface(0xff, 0xff, 0xff)),
    ] {
        let mut facts = device(vec![function]);
        facts.vid = vid;
        facts.pid = pid;
        assert_eq!(decision(&facts), HardBlocked(NetworkAdapter));
        assert_eq!(
            classify_incoming(&facts, &PolicyContext::default()),
            HardBlocked(NetworkAdapter)
        );
    }
}

#[test]
fn interface_specific_network_ids_allow_other_functions() {
    for (vid, pid, protocol) in [
        (0x2001, 0x4a00, 0),
        (0x0bda, 0x8178, 0xff),
        (0x2c7c, 0x0306, 0xff),
    ] {
        let mut facts = device(vec![interface(0xff, 0xff, !protocol)]);
        facts.vid = vid;
        facts.pid = pid;
        facts.class = 0xff;
        facts.subclass = 0xff;
        facts.protocol = protocol;
        assert_eq!(decision(&facts), Allow);
        assert_eq!(classify_incoming(&facts, &PolicyContext::default()), Allow);
    }
}

#[test]
fn expert_exception_needs_positive_idle_evidence_and_never_overrides_other_blocks() {
    let config = PolicyConfig {
        allow_unrouted_capture_nic: true,
    };
    let context = PolicyContext::default();
    let expert = |facts: &DeviceFacts| classify(facts, &config, &context);
    let mut facts = device(vec![interface(2, 6, 0)]);
    assert_eq!(expert(&facts), HardBlocked(NetworkAdapter));
    facts.network.is_nic = true;
    assert_eq!(expert(&facts), Allow);
    for i in 0..3 {
        facts.network.has_ip = i == 0;
        facts.network.has_route = i == 1;
        facts.network.carries_session = i == 2;
        assert_eq!(expert(&facts), HardBlocked(ActiveNetwork));
        assert_eq!(
            classify_incoming_with_config(&facts, &config, &context),
            HardBlocked(ActiveNetwork)
        );
    }
    facts.network.carries_session = false;
    facts.network.complete = false;
    assert_eq!(expert(&facts), HardBlocked(IncompleteNetwork));
    facts.network.complete = true;
    facts.virtual_bus = None;
    assert_eq!(expert(&facts), HardBlocked(UnknownAncestry));
    facts.virtual_bus = Some(true);
    assert_eq!(expert(&facts), HardBlocked(VirtualBus));
    facts.virtual_bus = Some(false);
    facts.class = 9;
    assert_eq!(expert(&facts), HardBlocked(Hub));
}

#[test]
fn hid_collections_use_scoped_pages_and_ignore_nested_pointer_fields() {
    let report = [
        0x06, 0x00, 0xff, 0x09, 1, 0xa1, 1, // Vendor application
        0xa4, 0x05, 1, 0x09, 1, 0xa1, 0, // Push, nested Pointer physical collection
        0x19, 1, 0x29, 3, 0x81, 2, 0xc0, 0xb4, 0xc0, 0x09, 2, 0xa1, 1,
        0xc0, // Restored vendor page
        0x0b, 1, 0, 0xd0, 0xf1, 0xa1, 1, 0xc0, // Extended FIDO usage
    ];
    let mut facts = device(vec![interface(3, 0, 0)]);
    facts.interfaces[0].hid_applications = parse_hid_applications(&report).unwrap();
    assert_eq!(decision(&facts), Allow);
    for (page, usage, kind) in [
        (1, 1, Pointer),
        (1, 2, Mouse),
        (1, 6, Keyboard),
        (1, 7, Keypad),
        (13, 5, Digitizer),
    ] {
        let mut input = report.to_vec();
        input.extend([0x0b, usage, 0, page, 0, 0xa1, 1, 0xc0]);
        facts.interfaces[0].hid_applications = parse_hid_applications(&input).unwrap();
        assert_eq!(decision(&facts), ProtectedInput(kind));
    }
}

#[test]
fn ambiguous_short_usages_cannot_hide_a_keyboard() {
    let switch = [0x06, 0, 0xff, 0x09, 6, 0x05, 1, 0xa1, 1, 0xc0];
    let pop = [
        0x05, 1, 0xa4, 0x06, 0, 0xff, 0x0a, 6, 0, 0xb4, 0xa1, 1, 0xc0,
    ];
    for report in [switch.as_slice(), pop.as_slice()] {
        assert_eq!(parse_hid_applications(report), Err(HidError::InvalidUsage));
    }
    let extended = [0x0b, 6, 0, 1, 0, 0x06, 0, 0xff, 0xa1, 1, 0xc0];
    assert_eq!(parse_hid_applications(&extended), Ok(vec![(1, 6)]));
}

#[test]
fn incomplete_input_evidence_does_not_authorize_export() {
    let zero_id = [0x06, 0, 0xff, 0x09, 1, 0xa1, 1, 0x85, 0, 0xc0];
    assert_eq!(parse_hid_applications(&zero_id), Err(HidError::InvalidItem));
    let mut report = vec![0x05, 1, 0x09, 6, 0xa1, 1, 0xc0];
    for len in 0..report.len() {
        assert!(parse_hid_applications(&report[..len]).is_err());
    }
    report.extend([0xa1, 1, 0xc0]);
    assert!(parse_hid_applications(&report).is_err());
    assert_eq!(
        decision(&device(vec![interface(3, 0, 0)])),
        HardBlocked(UnknownHid)
    );
    assert_eq!(
        decision(&device(vec![interface(3, 1, 1)])),
        ProtectedInput(Keyboard)
    );
    let composite = device(vec![interface(3, 1, 2), interface(2, 6, 0)]);
    assert_eq!(decision(&composite), HardBlocked(NetworkAdapter));
}

#[test]
fn warnings_accumulate_once_with_strict_rtt_boundary() {
    let mut bt = interface(0xe0, 1, 1);
    bt.endpoint_attributes = vec![0x05, 0x11];
    let facts = device(vec![interface(8, 6, 80), bt.clone(), bt]);
    let snapshot = DeviceFacts {
        interfaces: facts.interfaces.clone(),
        ..Default::default()
    };
    assert_eq!(decision(&snapshot), HardBlocked(UnknownAncestry));
    for (micros, importer_macos, iso) in
        [(25000, false, false), (25001, false, true), (0, true, true)]
    {
        let context = PolicyContext {
            rtt: Duration::from_micros(micros),
            importer_macos,
        };
        let mut expected = vec![MassStorage, Bluetooth];
        if iso {
            expected.push(Isochronous);
        }
        assert_eq!(descriptor_warnings(&snapshot, &context), expected);
        assert_eq!(
            classify(&facts, &PolicyConfig::default(), &context),
            AllowWithWarning(expected)
        );
    }
}

#[test]
fn companion_disks_and_vendor_devices_remain_shareable() {
    let mut hid = interface(3, 0, 0);
    hid.hid_applications.push((0xffff, 1));
    for mut companion in [hid, interface(2, 2, 1), interface(0xff, 0, 0)] {
        companion.number = 1;
        let facts = device(vec![interface(8, 6, 80), companion]);
        assert_eq!(decision(&facts), Allow);
        assert_eq!(classify_incoming(&facts, &PolicyContext::default()), Allow);
    }
    for (vid, pid, function) in [
        (0, 0, interface(2, 0x0c, 0)),
        (0x2c7c, 0x0125, interface(0xff, 0xff, 0)),
        (0x2c7c, 0x0126, interface(0xff, 0xff, 0xff)),
        (0x05ac, 0x1227, interface(0xfe, 1, 0)),    // DFU
        (0x05ac, 0x12a8, interface(0xff, 0xfe, 2)), // usbmux
        (0x18d1, 0x4ee7, interface(0xff, 0x42, 1)), // ADB
        (0x18d1, 0x4ee0, interface(0xff, 0x42, 3)), // Fastboot
        (0x303a, 0x1001, interface(0xff, 0xff, 1)),
        (0x0403, 0x6001, interface(0xff, 0xff, 0xff)),
    ] {
        let mut facts = device(vec![function]);
        facts.vid = vid;
        facts.pid = pid;
        assert_eq!(decision(&facts), Allow);
        assert_eq!(classify_incoming(&facts, &PolicyContext::default()), Allow);
    }
}

#[test]
fn incoming_snapshots_are_checked_on_every_generation() {
    let incoming = |facts: &DeviceFacts| classify_incoming(facts, &PolicyContext::default());
    let mut facts = DeviceFacts::default();
    assert_eq!(incoming(&facts), HardBlocked(MissingInterfaces));
    facts.interfaces.push(interface(0xff, 0x42, 1));
    assert_eq!(incoming(&facts), Allow);
    facts.interfaces[0] = interface(8, 6, 80);
    assert_eq!(incoming(&facts), AllowWithWarning(vec![MassStorage]));
    facts.interfaces.push(interface(3, 0, 0));
    assert_eq!(incoming(&facts), HardBlocked(UnknownHid));
    facts.interfaces[1].hid_applications = vec![(0xff00, 1), (1, 6)];
    assert_eq!(incoming(&facts), ProtectedInput(Keyboard));
    facts.interfaces[1] = interface(3, 1, 1);
    facts.interfaces[1].hid_applications.push((0xff00, 1));
    assert_eq!(incoming(&facts), ProtectedInput(Keyboard));
    facts.interfaces.push(interface(0xe0, 1, 3));
    facts.network.complete = true;
    facts.network.is_nic = true;
    assert_eq!(incoming(&facts), HardBlocked(NetworkAdapter));
    facts.class = 9;
    assert_eq!(incoming(&facts), HardBlocked(Hub));
}
