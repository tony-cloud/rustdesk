use super::*;
use usb_tunnel_proto::{Descriptor, RET_SUBMIT};

fn snapshot(vid: u16, pid: u16, functions: &[(u8, u8, u8, &[u8])]) -> DescriptorSnapshot {
    let mut device = vec![18, 1, 0, 2, 0, 0, 0, 64, 0, 0, 0, 0, 0, 1, 0, 1, 0, 1];
    device[8..10].copy_from_slice(&vid.to_le_bytes());
    device[10..12].copy_from_slice(&pid.to_le_bytes());
    let mut config = vec![9, 2, 0, 0, functions.len() as u8, 1, 0, 0x80, 50];
    for (i, &(class, subclass, protocol, pipes)) in functions.iter().enumerate() {
        config.extend([
            9,
            4,
            i as u8,
            0,
            pipes.len() as u8,
            class,
            subclass,
            protocol,
            0,
        ]);
        for &ep in pipes {
            let attributes = if class == 3 { 3 } else { 2 };
            config.extend([7, 5, ep, attributes, 64, 0, 1]);
        }
    }
    let size = config.len() as u16;
    config[2..4].copy_from_slice(&size.to_le_bytes());
    DescriptorSnapshot {
        devid: 0x10001,
        speed: 2,
        descriptors: vec![
            Descriptor {
                kind: 1,
                index: 0,
                w_index: 0,
                data: device,
            },
            Descriptor {
                kind: 2,
                index: 0,
                w_index: 0,
                data: config,
            },
            Descriptor {
                kind: 3,
                index: 0,
                w_index: 0,
                data: vec![4, 3, 9, 4],
            },
            Descriptor {
                kind: 3,
                index: 1,
                w_index: 0x409,
                data: vec![4, 3, 65, 0],
            },
        ],
    }
}

fn read(ep: u32, length: u32) -> Urb {
    Urb {
        command: CMD_SUBMIT,
        seqnum: 10,
        devid: 0x10001,
        direction: DIR_IN,
        ep,
        length,
        ..Urb::default()
    }
}

#[test]
fn get_descriptor_matches_language_recipient_and_length_until_configuration_changes() {
    let mut descriptors = snapshot(0x0d28, 0x0204, &[(3, 0, 0, &[0x81])]);
    descriptors.descriptors.push(Descriptor {
        kind: 0x22,
        index: 0,
        w_index: 0,
        data: vec![0x06, 0, 0xff, 9, 1, 0xa1, 1, 0xc0],
    });
    let mut edge = Edge::new(&descriptors, None).unwrap();
    let mut request = read(0, 3);
    request.setup = [0x80, 6, 1, 3, 9, 4, 3, 0];
    let mut times = [Duration::ZERO; 101];
    for time in &mut times {
        let start = std::time::Instant::now();
        let reply = edge.intercept(&request).unwrap().unwrap();
        *time = start.elapsed();
        assert_eq!(
            (reply.command, reply.seqnum, reply.status),
            (RET_SUBMIT, 10, 0)
        );
        assert_eq!(reply.data, [4, 3, 65]);
    }
    times.sort_unstable();
    eprintln!("EP0 median local hit {:?}", times[50]);
    assert!(times[50] < Duration::from_millis(1));
    request.setup[4] = 7;
    assert!(edge.intercept(&request).unwrap().is_none());
    request.length = 8;
    request.setup = [0x80, 6, 0, 0x22, 0, 0, 8, 0];
    assert!(edge.intercept(&request).unwrap().is_none());
    request.setup[0] = 0x81;
    assert_eq!(edge.intercept(&request).unwrap().unwrap().length, 8);
    let configuration = Urb {
        direction: DIR_OUT,
        setup: [0, 9, 1, 0, 0, 0, 0, 0],
        ..read(0, 0)
    };
    assert!(edge.intercept(&configuration).unwrap().is_none());
    assert!(edge.intercept(&request).unwrap().is_none());
}

#[test]
fn physical_descriptor_reads_must_match_the_approved_generation() {
    let mut descriptors = snapshot(0x0d28, 0x0204, &[(3, 0, 0, &[0x81])]);
    descriptors.descriptors.push(Descriptor {
        kind: 0x22,
        index: 0,
        w_index: 0,
        data: vec![0x06, 0, 0xff, 9, 1, 0xa1, 1, 0xc0],
    });
    let mut edge = Edge::new(&descriptors, None).unwrap();
    edge.invalidate();
    for (recipient, kind, length) in [(0x80, 1, 8), (0x80, 2, 9), (0x81, 0x22, 64)] {
        let mut request = read(0, length.into());
        request.setup = [recipient, 6, 0, kind, 0, 0, length, 0];
        assert!(edge.intercept(&request).unwrap().is_none());
        let bytes = descriptors.get(kind, 0, 0).unwrap();
        let mut reply = request.completion(0, bytes[..bytes.len().min(length.into())].to_vec());
        edge.validate_descriptor_reply(request.setup, &reply)
            .unwrap();
        reply.data[0] ^= 1;
        assert!(edge
            .validate_descriptor_reply(request.setup, &reply)
            .is_err());
        reply.data[0] ^= 1;
        if kind == 0x22 {
            let mut other = request.setup;
            other[5] = 1;
            assert!(edge.validate_descriptor_reply(other, &reply).is_err());
            reply.data.push(0);
            reply.length += 1;
            assert!(edge
                .validate_descriptor_reply(request.setup, &reply)
                .is_err());
            reply.data.pop();
            reply.length -= 1;
        }
        reply.data.pop();
        reply.length -= 1;
        assert!(edge
            .validate_descriptor_reply(request.setup, &reply)
            .is_err());
    }
}

#[test]
fn only_serial_pipes_are_read_ahead_and_adb_keeps_late_data() {
    let descriptors = snapshot(
        0x303a,
        0x1001,
        &[
            (2, 2, 1, &[]),
            (10, 0, 0, &[1, 0x81]),
            (0xff, 0x42, 1, &[2, 0x82]),
            (0xff, 0x42, 3, &[3, 0x83]),
            (8, 6, 0x50, &[4, 0x84]),
            (3, 0, 0, &[0x85]),
        ],
    );
    let edge = Edge::new(&descriptors, None).unwrap();
    assert_eq!(edge.streaming_endpoints(), [0x81]);
    assert!(edge.preserve_late(0x82));
    assert!(!edge.can_stream(0x82));
    assert!(!edge.can_stream(0x83));
    assert!(!edge.preserve_late(0x83));
    assert!(!edge.can_stream(0x84));
    assert!(!edge.can_stream(1));
    assert!(!edge.is_bulk(0x85));
    assert_eq!(edge.packet_size(0x81), Some(64));
}

#[test]
fn late_reads_match_the_function_in_each_configuration_without_read_ahead() {
    let mut descriptors = snapshot(
        0x10c4,
        0xea60,
        &[
            (2, 2, 1, &[]),
            (10, 0, 0, &[1, 0x81]),
            (0xff, 0x42, 1, &[0x82, 0x83, 0x84, 0x85]),
        ],
    );
    let other = snapshot(
        0x10c4,
        0xea60,
        &[
            (0xff, 0x42, 1, &[0x83]),
            (0xff, 0, 0, &[0x84, 0x86]),
            (3, 0, 0, &[0x85]),
            (10, 0, 0, &[0x87]),
        ],
    );
    descriptors.descriptors[0].data[17] = 2;
    let mut config = other.descriptors[1].clone();
    config.index = 1;
    config.data[5] = 2;
    descriptors.descriptors.push(config);
    let edge = Edge::new(&descriptors, None).unwrap();
    assert!(edge.streaming_endpoints().is_empty());
    for ep in [0x81, 0x82, 0x83, 0x86] {
        assert!(edge.preserve_late(ep));
        assert!(!edge.can_stream(ep));
    }
    for ep in [1, 0x84, 0x85, 0x87] {
        assert!(!edge.preserve_late(ep));
        assert!(!edge.can_stream(ep));
    }
    assert!(!edge.is_bulk(0x83));
    assert_eq!(edge.packet_size(0x83), Some(64));
}

#[test]
fn multifunction_ftdi_keeps_late_data_but_requires_explicit_read_ahead() {
    for pid in [0x6010, 0x6011, 0x6014] {
        let descriptors = snapshot(
            0x0403,
            pid,
            &[
                (0xff, 0xff, 0xff, &[2, 0x81]),
                (0xff, 0xff, 0xff, &[4, 0x83]),
            ],
        );
        let edge = Edge::new(&descriptors, None).unwrap();
        assert!(edge.streaming_endpoints().is_empty());
        for ep in [0x81, 0x83] {
            assert!(edge.preserve_late(ep));
            assert!(edge.can_stream(ep));
            assert_eq!(edge.packet_size(ep), Some(64));
        }
        assert!(!edge.preserve_late(2));
    }
}

#[test]
fn alternate_serial_pipes_keep_late_reads_only_with_matching_packet_sizes() {
    let mut descriptors = snapshot(
        0x0403,
        0x6010,
        &[(0xff, 0, 0, &[0x81]), (0xff, 0, 0, &[0x81, 0x82])],
    );
    let config = &mut descriptors.descriptors[1].data;
    config[4] = 1;
    let alternate = 9 + 9 + 7;
    config[alternate + 2] = 0;
    config[alternate + 3] = 1;
    let edge = Edge::new(&descriptors, None).unwrap();
    assert!(edge.streaming_endpoints().is_empty());
    for ep in [0x81, 0x82] {
        assert!(edge.preserve_late(ep));
        assert!(!edge.can_stream(ep));
        assert_eq!(edge.packet_size(ep), Some(64));
    }
    descriptors.descriptors[1].data[alternate + 9 + 4] = 32;
    let edge = Edge::new(&descriptors, None).unwrap();
    assert!(!edge.preserve_late(0x81));
    assert_eq!(edge.packet_size(0x81), None);
}

#[test]
fn ftdi_forwards_changes_payloads_and_periodic_idle_per_pipe() {
    let mut filter = FtdiFilter::default();
    let now = Instant::now();
    assert!(filter.forward(0x81, &[1, 2], now));
    assert!(!filter.forward(0x81, &[1, 2], now));
    assert!(filter.forward(0x82, &[1, 2], now));
    assert!(filter.forward(0x81, &[1, 3], now));
    assert!(filter.forward(0x81, &[1, 3, 0], now));
    assert!(filter.forward(0x81, &[1, 3, 0], now));
    assert!(filter.forward(0x82, &[1, 2], now + Duration::from_secs(1)));
}

fn cbw(op: u8, size: u8) -> Urb {
    let mut data = vec![0; 31];
    data[..8].copy_from_slice(b"USBCtest");
    data[8] = size;
    data[12] = if size == 0 { 0 } else { 0x80 };
    data[14] = if op == 0x25 { 10 } else { 6 };
    data[15] = op;
    if op == 3 {
        data[19] = size;
    }
    Urb {
        data,
        direction: DIR_OUT,
        ..read(1, 31)
    }
}

#[test]
fn debugger_disk_returns_failed_status_and_not_ready_sense_on_its_own_pair() {
    let descriptors = snapshot(
        0x0483,
        0x374b,
        &[(8, 6, 0x50, &[1, 0x81]), (0xff, 0, 0, &[2, 0x82])],
    );
    let mut edge = Edge::new(&descriptors, None).unwrap();
    let capacity = cbw(0x25, 8);
    assert_eq!(edge.intercept(&capacity).unwrap().unwrap().length, 31);
    assert!(edge.intercept(&read(2, 8)).unwrap().is_none());
    assert_eq!(edge.intercept(&read(1, 8)).unwrap().unwrap().length, 0);
    let csw = edge.intercept(&read(1, 13)).unwrap().unwrap();
    assert_eq!(csw.data, b"USBStest\x08\0\0\0\x01");
    assert!(edge.intercept(&cbw(3, 32)).unwrap().is_some());
    let sense = edge.intercept(&read(1, 32)).unwrap().unwrap();
    assert_eq!(
        (sense.data[2], sense.data[12], sense.data[13]),
        (2, 0x3a, 0)
    );
    let status = edge.intercept(&read(1, 13)).unwrap().unwrap();
    assert_eq!(status.data, b"USBStest\x0e\0\0\0\0");
    assert!(edge.intercept(&cbw(0, 0)).unwrap().is_some());
    assert_eq!(
        edge.intercept(&read(1, 13)).unwrap().unwrap().data,
        b"USBStest\0\0\0\0\x01"
    );
    edge.invalidate();
    assert!(edge.intercept(&cbw(3, 18)).unwrap().is_none());
}

#[test]
fn standalone_storage_disabled_squelch_and_write_payloads_pass_through() {
    let disk = snapshot(0x0483, 0x374b, &[(8, 6, 0x50, &[1, 0x81])]);
    let composite = snapshot(
        0x0d28,
        0x0204,
        &[(8, 6, 0x50, &[1, 0x81]), (3, 0, 0, &[0x82])],
    );
    let tur = cbw(0, 0);
    for mut edge in [
        Edge::new(&disk, Some(true)).unwrap(),
        Edge::new(&composite, Some(false)).unwrap(),
    ] {
        assert!(edge.intercept(&tur).unwrap().is_none());
    }
    let mut edge = Edge::new(&composite, None).unwrap();
    let mut write = cbw(0x2a, 31);
    write.data[12] = 0;
    write.data[14] = 10;
    assert!(edge.intercept(&write).unwrap().is_none());
    assert!(edge.intercept(&tur).unwrap().is_none());
    assert!(edge.intercept(&read(1, 13)).unwrap().is_none());
    assert!(edge.intercept(&tur).unwrap().is_some());
}
