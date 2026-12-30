use super::*;
use tokio::io::{duplex, BufWriter};

fn snapshot() -> DescriptorSnapshot {
    let device = vec![18, 1, 0, 2, 0, 0, 0, 64, 0x3a, 0x30, 1, 0, 0, 1, 0, 0, 0, 1];
    let config = vec![
        9, 2, 25, 0, 1, 1, 0, 0x80, 50, 9, 4, 0, 0, 1, 0xff, 0x42, 1, 0, 7, 5, 0x81, 2, 0, 2, 0,
    ];
    DescriptorSnapshot {
        devid: 0x12340042,
        speed: 3,
        descriptors: [device, config]
            .into_iter()
            .map(|data| Descriptor {
                kind: data[1],
                index: 0,
                w_index: 0,
                data,
            })
            .collect(),
    }
}

fn submit() -> Urb {
    Urb {
        command: CMD_SUBMIT,
        seqnum: 2,
        devid: 0x12340042,
        direction: DIR_IN,
        ep: 1,
        length: 512,
        ..Urb::default()
    }
}

fn frame(body: Body) -> Frame {
    Frame {
        device_id: 10,
        generation: 1,
        body,
    }
}

#[tokio::test]
async fn import_and_devlist_have_different_device_tails() {
    let mut bytes = Vec::new();
    write_operation(&mut bytes, &Operation::Import("1-2".into()))
        .await
        .unwrap();
    assert_eq!(bytes.len(), 40);
    assert_eq!(
        &bytes[..12],
        &[1, 17, 128, 3, 0, 0, 0, 0, b'1', b'-', b'2', 0]
    );
    assert!(bytes[12..].iter().all(|&b| b == 0));
    bytes[39] = 1;
    assert!(read_operation(&mut bytes.as_slice()).await.is_err());
    let dev = UsbDevice::from_snapshot("1-2", &snapshot()).unwrap();
    bytes.clear();
    write_operation(&mut bytes, &Operation::Imported(dev.clone()))
        .await
        .unwrap();
    assert_eq!(bytes.len(), 320);
    assert_eq!(
        &bytes[296..314],
        &[0, 0, 0x12, 0x34, 0, 0, 0, 0x42, 0, 0, 0, 3, 0x30, 0x3a, 0, 1, 1, 0]
    );
    let list = Operation::Devices(vec![dev]);
    write_operation(&mut bytes, &list).await.unwrap();
    assert_eq!(&bytes[644..], &[0xff, 0x42, 1, 0]);
    let mut src = bytes.as_slice();
    assert!(
        matches!(read_operation(&mut src).await.unwrap(), Operation::Imported(d) if d.num_interfaces == 1 && d.interfaces.is_empty())
    );
    assert_eq!(read_operation(&mut src).await.unwrap(), list);
    assert!(src.is_empty());
}

#[tokio::test]
async fn usbip_setup_and_return_route_match_pending_submit() {
    let req = Urb {
        ep: 0,
        length: 18,
        setup: [0x80, 6, 0, 1, 0, 0, 18, 0],
        ..submit()
    };
    let mut bytes = Vec::new();
    write_urb(&mut bytes, &req).await.unwrap();
    assert_eq!(bytes.len(), 48);
    assert_eq!(
        &bytes[..16],
        &[0, 0, 0, 1, 0, 0, 0, 2, 0x12, 0x34, 0, 0x42, 0, 0, 0, 1]
    );
    assert_eq!(&bytes[40..], &req.setup);
    bytes[32..36].fill(255);
    assert_eq!(read_command(&mut bytes.as_slice()).await.unwrap(), req);
    bytes.clear();
    let reply = req.completion(0, vec![18, 1]);
    write_urb(&mut bytes, &reply).await.unwrap();
    assert_eq!(&bytes[8..20], &[0; 12]);
    assert_eq!(
        read_reply(&mut bytes.as_slice(), |_| Some(Pending::from(&req)))
            .await
            .unwrap(),
        reply
    );
    assert!(read_reply(&mut bytes.as_slice(), |_| None).await.is_err());
    bytes[27] = 19;
    let err = read_reply(&mut bytes.as_slice(), |_| Some(Pending::from(&req)))
        .await
        .unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::InvalidData);
}

#[tokio::test]
async fn usbip_out_iso_and_unlink_are_record_aligned() {
    let req = Urb {
        length: 4,
        direction: DIR_OUT,
        data: vec![1, 2, 3, 4],
        iso: vec![IsoPacket {
            length: 4,
            ..IsoPacket::default()
        }],
        ..submit()
    };
    let unlink = Urb {
        command: CMD_UNLINK,
        seqnum: 3,
        unlink_seqnum: req.seqnum,
        devid: req.devid,
        ..Urb::default()
    };
    let mut bytes = Vec::new();
    write_urb(&mut bytes, &req).await.unwrap();
    write_urb(&mut bytes, &unlink).await.unwrap();
    assert_eq!(bytes.len(), 68 + 48);
    let mut src = bytes.as_slice();
    assert_eq!(read_command(&mut src).await.unwrap(), req);
    assert_eq!(read_command(&mut src).await.unwrap(), unlink);
    bytes[55] = 1;
    assert!(read_command(&mut bytes.as_slice()).await.is_err());
    bytes.clear();
    let reply = unlink.completion(-104, Vec::new());
    write_urb(&mut bytes, &reply).await.unwrap();
    assert_eq!(
        read_reply(&mut bytes.as_slice(), |_| Some(Pending::from(&unlink)))
            .await
            .unwrap(),
        reply
    );
    bytes[27] = 255;
    assert!(read_command(&mut bytes.as_slice()).await.is_err());
}

#[tokio::test]
async fn fragmented_control_snapshot_and_compressed_data_round_trip() {
    let (tx, mut rx) = duplex(3);
    let mut tx = BufWriter::new(tx);
    let control = Frame {
        device_id: 0,
        generation: 0,
        body: Body::Control(Control {
            request_id: 42,
            op: Op::Offer(Device {
                device_id: 10,
                generation: 1,
                label: "USB 串口".into(),
                vid: 0x303a,
                pid: 1,
                warnings: 0,
            }),
        }),
    };
    for (record, compressed) in [
        (control, false),
        (frame(Body::Snapshot(snapshot())), false),
        (
            frame(Body::Urb(submit().completion(0, vec![42; 512]))),
            true,
        ),
        (
            frame(Body::ReadAhead {
                endpoint: 0x81,
                status: 0,
                data: vec![0; 128],
            }),
            false,
        ),
        (
            frame(Body::ReadAhead {
                endpoint: 0x81,
                status: 0,
                data: (0..=255).collect(),
            }),
            false,
        ),
        (frame(Body::Ping(77)), false),
        (frame(Body::Reset), false),
    ] {
        let (sent, received) = tokio::join!(
            write_frame(&mut tx, &record, true, true),
            read_frame(&mut rx, true)
        );
        sent.unwrap();
        assert_eq!(received.unwrap(), (record, compressed));
    }
}

#[tokio::test]
async fn invalid_sizes_flags_and_lz4_fail_before_forwarding() {
    let mut bytes = Vec::new();
    let record = frame(Body::Urb(submit().completion(0, vec![7; 512])));
    write_frame(&mut bytes, &record, true, true).await.unwrap();
    assert_eq!(&bytes[..8], b"USBT\x01\x03\x00\x01");
    assert!(read_frame(&mut bytes.as_slice(), false).await.is_err());
    for (offset, value) in [(4, 2), (6, 1), (20, 255), (24, 255), (27, 49)] {
        let mut bad = bytes.clone();
        bad[offset] = value;
        assert!(read_frame(&mut bad.as_slice(), true).await.is_err());
    }
    bytes[28..].fill(0);
    assert!(read_frame(&mut bytes.as_slice(), true).await.is_err());
    let mut plain = Vec::new();
    write_frame(&mut plain, &record, true, false).await.unwrap();
    assert_eq!(plain[7], 0);
    plain.pop();
    assert_eq!(
        read_frame(&mut plain.as_slice(), true)
            .await
            .unwrap_err()
            .kind(),
        io::ErrorKind::UnexpectedEof
    );
}

#[test]
fn storage_override_adds_one_strict_boolean_to_the_offer() {
    let device = Device {
        device_id: 1,
        generation: 1,
        label: "Probe".into(),
        vid: 0x0d28,
        pid: 0x0204,
        warnings: 0,
    };
    let control = |op| Control { request_id: 1, op };
    let mut bytes = control(Op::Offer(device.clone())).encode().unwrap();
    assert_eq!(bytes[8], 4);
    bytes[8] = 11;
    assert!(Control::decode(&mut bytes.as_slice()).is_err());
    for squelch in [false, true] {
        let offer = control(Op::OfferWithSquelch {
            device: device.clone(),
            squelch,
        });
        bytes.push(u8::from(squelch));
        assert_eq!(offer.encode().unwrap(), bytes);
        assert_eq!(Control::decode(&mut bytes.as_slice()).unwrap(), offer);
        bytes.pop();
    }
    bytes.push(2);
    assert!(Control::decode(&mut bytes.as_slice()).is_err());
}

#[test]
fn snapshot_rejects_ambiguous_keys_and_incomplete_endpoint_layouts() {
    let mut s = snapshot();
    assert_eq!(s.vid_pid().unwrap(), (0x303a, 1));
    assert_eq!(s.interfaces().unwrap()[0].endpoints[0].max_packet_size, 512);
    s.descriptors.push(s.descriptors[0].clone());
    assert!(s.validate().is_err());
    s.descriptors.pop();
    s.descriptors[1].data[13] = 2;
    assert!(s.validate().is_err());
    s.descriptors[1].data[18] = 0;
    assert!(s.validate().is_err());
}
