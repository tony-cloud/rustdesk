use super::{run_exporter, run_importer, PumpOptions, WINDOW};
use std::time::Duration;
use tokio::{
    io::{duplex, DuplexStream},
    sync::watch,
    time::timeout,
};
use usb_tunnel_proto::{
    read_command, read_reply, write_urb, Descriptor, DescriptorSnapshot, Pending, Platform, Urb,
    CMD_SUBMIT, CMD_UNLINK, DIR_IN,
};

fn pair(depth: u8) -> (DuplexStream, DuplexStream, watch::Sender<bool>) {
    pair_for(depth, Platform::Linux)
}

fn pair_for(depth: u8, exporter: Platform) -> (DuplexStream, DuplexStream, watch::Sender<bool>) {
    pair_with(depth, exporter, false)
}

fn pair_with(
    depth: u8,
    exporter: Platform,
    dual_ftdi: bool,
) -> (DuplexStream, DuplexStream, watch::Sender<bool>) {
    let (snapshot, options) = pump_config(depth, exporter, dual_ftdi);
    pump_pair(snapshot, options)
}

fn pump_config(
    depth: u8,
    exporter: Platform,
    dual_ftdi: bool,
) -> (DescriptorSnapshot, PumpOptions) {
    let mut descriptors = [
        vec![18, 1, 0, 2, 0, 0, 0, 64, 0x3a, 0x30, 1, 0, 0, 1, 0, 0, 0, 1],
        vec![
            9, 2, 25, 0, 1, 1, 0, 0x80, 50, 9, 4, 0, 0, 1, 0xff, 0, 0, 0, 7, 5, 0x81, 2, 64, 0, 0,
        ],
    ];
    let mut endpoints = vec![0x81];
    if dual_ftdi {
        descriptors[0][8..12].copy_from_slice(&[3, 4, 0x10, 0x60]);
        descriptors[1][2..5].copy_from_slice(&[41, 0, 2]);
        descriptors[1].extend([9, 4, 1, 0, 1, 0xff, 0, 0, 0, 7, 5, 0x83, 2, 64, 0, 0]);
        endpoints.push(0x83);
    }
    let snapshot = DescriptorSnapshot {
        devid: 0x10002,
        speed: 2,
        descriptors: descriptors
            .into_iter()
            .map(|data| Descriptor {
                kind: data[1],
                index: 0,
                w_index: 0,
                data,
            })
            .collect(),
    };
    let options = PumpOptions {
        exporter_platform: Some(exporter),
        read_ahead_depth: depth,
        streaming_endpoints: Some(endpoints),
        ..Default::default()
    };
    (snapshot, options)
}

fn pump_pair(
    snapshot: DescriptorSnapshot,
    options: PumpOptions,
) -> (DuplexStream, DuplexStream, watch::Sender<bool>) {
    let (driver, import) = duplex(4096);
    let (device, export) = duplex(4096);
    let (a, b) = duplex(4096);
    let (tx, rx) = watch::channel(false);
    tokio::spawn(run_importer(
        import,
        a,
        snapshot.clone(),
        options.clone(),
        rx.clone(),
    ));
    tokio::spawn(run_exporter(export, b, snapshot, options, rx));
    (driver, device, tx)
}

fn input(seqnum: u32, length: u32) -> Urb {
    Urb {
        command: CMD_SUBMIT,
        devid: 0x10002,
        direction: DIR_IN,
        ep: 1,
        seqnum,
        length,
        ..Urb::default()
    }
}

async fn command(device: &mut DuplexStream) -> Urb {
    timeout(Duration::from_millis(50), read_command(device))
        .await
        .unwrap()
        .unwrap()
}

async fn reply(driver: &mut DuplexStream, request: &Urb) -> Urb {
    timeout(
        Duration::from_millis(50),
        read_reply(driver, |seq| {
            (seq == request.seqnum).then(|| Pending::from(request))
        }),
    )
    .await
    .unwrap()
    .unwrap()
}

#[tokio::test(start_paused = true)]
async fn ude_leaves_only_pending_bulk_reads_to_the_relay_on_wan_loss() {
    use tokio::io::AsyncReadExt;
    use usb_tunnel_proto::read_frame;

    let (snapshot, options) = pump_config(0, Platform::Linux, false);
    let (mut driver, import) = duplex(4096);
    let (wan, mut peer) = duplex(4096);
    let (_stop, rx) = watch::channel(false);
    let pump = tokio::spawn(super::import::run_ude_importer(
        import, wan, snapshot, options, rx,
    ));
    let read = input(1, 64);
    let control = control(2, [0x40, 0x81, 0, 0, 0, 0, 0, 0]);
    for request in [&read, &control] {
        write_urb(&mut driver, request).await.unwrap();
        let (frame, _) = read_frame(&mut peer, false).await.unwrap();
        assert_eq!(frame.body, usb_tunnel_proto::Body::Urb(request.clone()));
    }
    drop(peer);
    assert_eq!(reply(&mut driver, &control).await.status, -104);
    assert!(driver.read_u8().await.is_err());
    assert_eq!(
        pump.await.unwrap().unwrap_err().kind(),
        std::io::ErrorKind::UnexpectedEof
    );
}

#[tokio::test(start_paused = true)]
async fn full_window_pauses_reads_until_a_whole_packet_has_been_consumed() {
    let (mut driver, mut device, _stop) = pair(4);
    let first = input(1, 1);
    write_urb(&mut driver, &first).await.unwrap();
    for n in 0..WINDOW {
        let read = command(&mut device).await;
        write_urb(&mut device, &read.completion(0, vec![n as u8; 64]))
            .await
            .unwrap();
    }
    assert_eq!(reply(&mut driver, &first).await.data, [0]);
    assert!(
        timeout(Duration::from_millis(20), read_command(&mut device))
            .await
            .is_err()
    );
    let rest = input(2, 63);
    write_urb(&mut driver, &rest).await.unwrap();
    assert_eq!(reply(&mut driver, &rest).await.data, [0; 63]);
    let resumed = timeout(Duration::from_millis(20), read_command(&mut device))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(resumed.length, 64);
    for n in 1..WINDOW {
        let next = input(n as u32 + 2, 64);
        write_urb(&mut driver, &next).await.unwrap();
        assert_eq!(reply(&mut driver, &next).await.data, [n as u8; 64]);
    }
}

#[tokio::test(start_paused = true)]
async fn physical_unlink_releases_the_following_out_of_order_completion() {
    let (mut driver, mut device, _stop) = pair(0);
    let first = input(1, 64);
    let second = input(2, 64);
    write_urb(&mut driver, &first).await.unwrap();
    write_urb(&mut driver, &second).await.unwrap();
    let physical = command(&mut device).await;
    let later = command(&mut device).await;
    write_urb(&mut device, &later.completion(0, b"next".to_vec()))
        .await
        .unwrap();
    let cancel = Urb {
        command: CMD_UNLINK,
        unlink_seqnum: 1,
        ..input(3, 0)
    };
    write_urb(&mut driver, &cancel).await.unwrap();
    assert_eq!(reply(&mut driver, &cancel).await.status, -104);
    let unlink = command(&mut device).await;
    assert_eq!(unlink.unlink_seqnum, physical.seqnum);
    write_urb(&mut device, &unlink.completion(-104, Vec::new()))
        .await
        .unwrap();
    assert_eq!(reply(&mut driver, &second).await.data, b"next");
}

#[tokio::test(start_paused = true)]
async fn windows_retries_keep_the_original_reads_without_aborting_the_pipe() {
    let (mut driver, mut device, _stop) = pair_for(0, Platform::Windows);
    write_urb(&mut driver, &input(1, 64)).await.unwrap();
    write_urb(&mut driver, &input(2, 64)).await.unwrap();
    let first = command(&mut device).await;
    let second = command(&mut device).await;
    for target in [1, 2] {
        let cancel = Urb {
            command: CMD_UNLINK,
            unlink_seqnum: target,
            ..input(target + 2, 0)
        };
        write_urb(&mut driver, &cancel).await.unwrap();
        assert_eq!(reply(&mut driver, &cancel).await.status, -104);
    }
    let retry = input(5, 2);
    write_urb(&mut driver, &retry).await.unwrap();
    assert!(
        timeout(Duration::from_millis(20), read_command(&mut device))
            .await
            .is_err()
    );
    write_urb(&mut device, &second.completion(0, b"next".to_vec()))
        .await
        .unwrap();
    write_urb(&mut device, &first.completion(0, b"first".to_vec()))
        .await
        .unwrap();
    assert_eq!(reply(&mut driver, &retry).await.data, b"fi");
    for (seq, expected) in [(6, &b"rst"[..]), (7, b"next")] {
        let read = input(seq, 64);
        write_urb(&mut driver, &read).await.unwrap();
        assert_eq!(reply(&mut driver, &read).await.data, expected);
    }
}

#[tokio::test(start_paused = true)]
async fn configuration_switch_retires_partial_packets_and_in_flight_reads() {
    let (mut driver, mut device, _stop) = pair(2);
    let first = input(1, 1);
    write_urb(&mut driver, &first).await.unwrap();
    let a = command(&mut device).await;
    let old = command(&mut device).await;
    write_urb(&mut device, &a.completion(0, b"old".to_vec()))
        .await
        .unwrap();
    assert_eq!(reply(&mut driver, &first).await.data, b"o");
    let refill = command(&mut device).await;
    let change = Urb {
        ep: 0,
        direction: 0,
        setup: [0, 9, 1, 0, 0, 0, 0, 0],
        ..input(2, 0)
    };
    write_urb(&mut driver, &change).await.unwrap();
    let cancel = command(&mut device).await;
    let cancel_refill = command(&mut device).await;
    assert_eq!(cancel.unlink_seqnum, old.seqnum);
    assert_eq!(cancel_refill.unlink_seqnum, refill.seqnum);
    let config = command(&mut device).await;
    assert_eq!(config.setup, change.setup);
    write_urb(&mut device, &config.completion(0, Vec::new()))
        .await
        .unwrap();
    assert_eq!(reply(&mut driver, &change).await.status, 0);
    let fresh = command(&mut device).await;
    write_urb(&mut device, &old.completion(0, b"stale".to_vec()))
        .await
        .unwrap();
    write_urb(&mut device, &cancel.completion(0, Vec::new()))
        .await
        .unwrap();
    write_urb(&mut device, &cancel_refill.completion(-104, Vec::new()))
        .await
        .unwrap();
    write_urb(&mut device, &fresh.completion(0, b"new".to_vec()))
        .await
        .unwrap();
    let next = input(3, 64);
    write_urb(&mut driver, &next).await.unwrap();
    assert_eq!(reply(&mut driver, &next).await.data, b"new");
}

fn control(seq: u32, setup: [u8; 8]) -> Urb {
    Urb {
        ep: 0,
        direction: 0,
        setup,
        ..input(seq, 0)
    }
}

#[tokio::test(start_paused = true)]
async fn stalled_reads_wait_for_clear_halt_before_refilling() {
    let (mut driver, mut device, _stop) = pair(2);
    let first = input(1, 64);
    write_urb(&mut driver, &first).await.unwrap();
    let stalled = command(&mut device).await;
    let old = command(&mut device).await;
    write_urb(&mut device, &stalled.completion(-32, vec![7]))
        .await
        .unwrap();
    let failed = reply(&mut driver, &first).await;
    assert_eq!((failed.status, failed.data), (-32, vec![7]));
    let retry = input(2, 64);
    write_urb(&mut driver, &retry).await.unwrap();
    let failed = reply(&mut driver, &retry).await;
    assert_eq!((failed.status, failed.data), (-32, vec![]));

    let clear = control(3, [2, 1, 0, 0, 0x81, 0, 0, 0]);
    write_urb(&mut driver, &clear).await.unwrap();
    let unlink = command(&mut device).await;
    assert_eq!(unlink.unlink_seqnum, old.seqnum);
    let halt = command(&mut device).await;
    assert_eq!(halt.setup, clear.setup);
    write_urb(&mut device, &halt.completion(0, vec![]))
        .await
        .unwrap();
    assert_eq!(reply(&mut driver, &clear).await.status, 0);
    let next = input(4, 64);
    write_urb(&mut driver, &next).await.unwrap();
    let fresh = command(&mut device).await;
    write_urb(&mut device, &old.completion(-32, vec![]))
        .await
        .unwrap();
    write_urb(&mut device, &fresh.completion(0, vec![9]))
        .await
        .unwrap();
    assert_eq!(reply(&mut driver, &next).await.data, [9]);
}

#[tokio::test(start_paused = true)]
async fn ftdi_rx_purge_discards_only_the_selected_channels_old_bytes() {
    let (mut driver, mut device, _stop) = pair_with(2, Platform::Linux, true);
    let first = input(1, 3);
    write_urb(&mut driver, &first).await.unwrap();
    let a = command(&mut device).await;
    let old = command(&mut device).await;
    write_urb(&mut device, &a.completion(0, b"ABold".to_vec()))
        .await
        .unwrap();
    assert_eq!(reply(&mut driver, &first).await.data, b"ABo");
    let refill = command(&mut device).await;
    let other = Urb {
        ep: 3,
        ..input(2, 64)
    };
    write_urb(&mut driver, &other).await.unwrap();
    let b = command(&mut device).await;
    assert_eq!(command(&mut device).await.ep, 3);

    let tx = control(3, [0x40, 0, 2, 0, 1, 0, 0, 0]);
    write_urb(&mut driver, &tx).await.unwrap();
    let tx_req = command(&mut device).await;
    assert_eq!(tx_req.setup, tx.setup);
    write_urb(&mut device, &tx_req.completion(0, vec![]))
        .await
        .unwrap();
    assert_eq!(reply(&mut driver, &tx).await.status, 0);
    let tail = input(4, 3);
    write_urb(&mut driver, &tail).await.unwrap();
    assert_eq!(reply(&mut driver, &tail).await.data, b"ABl");

    let purge = control(5, [0x40, 0, 1, 0, 1, 0, 0, 0]);
    write_urb(&mut driver, &purge).await.unwrap();
    assert_eq!(command(&mut device).await.unlink_seqnum, old.seqnum);
    assert_eq!(command(&mut device).await.unlink_seqnum, refill.seqnum);
    let rx = command(&mut device).await;
    assert_eq!(rx.setup, purge.setup);
    write_urb(&mut device, &old.completion(0, b"ABstale".to_vec()))
        .await
        .unwrap();
    write_urb(&mut device, &b.completion(0, b"CDother".to_vec()))
        .await
        .unwrap();
    assert_eq!(reply(&mut driver, &other).await.data, b"CDother");
    assert_eq!(command(&mut device).await.ep, 3);
    write_urb(&mut device, &rx.completion(0, vec![]))
        .await
        .unwrap();
    assert_eq!(reply(&mut driver, &purge).await.status, 0);
    let next = input(6, 64);
    write_urb(&mut driver, &next).await.unwrap();
    let fresh = command(&mut device).await;
    assert_eq!(fresh.ep, 1);
    write_urb(&mut device, &fresh.completion(0, b"ABnew".to_vec()))
        .await
        .unwrap();
    assert_eq!(reply(&mut driver, &next).await.data, b"ABnew");
}

#[tokio::test(start_paused = true)]
async fn interface_and_port_reset_retire_pending_direct_reads() {
    for setup in [[1, 11, 0, 0, 0, 0, 0, 0], [0x23, 3, 4, 0, 2, 0, 0, 0]] {
        let (mut driver, mut device, _stop) = pair_for(0, Platform::Windows);
        let read = input(1, 64);
        write_urb(&mut driver, &read).await.unwrap();
        let old = command(&mut device).await;
        let change = control(2, setup);
        write_urb(&mut driver, &change).await.unwrap();
        assert_eq!(reply(&mut driver, &read).await.status, -104);
        let cancel = command(&mut device).await;
        assert_eq!(cancel.unlink_seqnum, old.seqnum);
        let reset = command(&mut device).await;
        assert_eq!(reset.setup, setup);
        write_urb(&mut device, &cancel.completion(-104, vec![]))
            .await
            .unwrap();
        write_urb(&mut device, &reset.completion(0, vec![]))
            .await
            .unwrap();
        assert_eq!(reply(&mut driver, &change).await.status, 0);
        // Reusing the sequence requires both peers to retire the original read.
        write_urb(&mut driver, &read).await.unwrap();
        let fresh = command(&mut device).await;
        write_urb(&mut device, &fresh.completion(0, vec![42]))
            .await
            .unwrap();
        assert_eq!(reply(&mut driver, &read).await.data, [42]);
    }
}

#[tokio::test(start_paused = true)]
async fn interface_change_preserves_adb_bytes_owned_by_another_selected_interface() {
    let snapshot = DescriptorSnapshot {
        devid: 0x10002,
        speed: 2,
        descriptors: [
            vec![18, 1, 0, 2, 0, 0, 0, 64, 0x3a, 0x30, 1, 0, 0, 1, 0, 0, 0, 2],
            vec![
                9, 2, 34, 0, 2, 1, 0, 0x80, 50, 9, 4, 0, 0, 0, 2, 2, 1, 0, 9, 4, 2, 0, 1, 0xff,
                0x42, 1, 0, 7, 5, 0x83, 2, 64, 0, 0,
            ],
            vec![
                9, 2, 25, 0, 1, 2, 0, 0x80, 50, 9, 4, 0, 0, 1, 0xff, 0x42, 1, 0, 7, 5, 0x83, 2, 64,
                0, 0,
            ],
        ]
        .into_iter()
        .enumerate()
        .map(|(i, data)| Descriptor {
            kind: data[1],
            index: i.saturating_sub(1) as u8,
            w_index: 0,
            data,
        })
        .collect(),
    };
    let options = PumpOptions {
        exporter_platform: Some(Platform::Windows),
        ..Default::default()
    };
    let (mut driver, mut device, _stop) = pump_pair(snapshot, options);
    let select = control(1, [0, 9, 1, 0, 0, 0, 0, 0]);
    write_urb(&mut driver, &select).await.unwrap();
    let config = command(&mut device).await;
    write_urb(&mut device, &config.completion(0, vec![]))
        .await
        .unwrap();
    assert_eq!(reply(&mut driver, &select).await.status, 0);

    let adb = |seq, len| Urb {
        ep: 3,
        ..input(seq, len)
    };
    let short = adb(3, 2);
    write_urb(&mut driver, &adb(2, 64)).await.unwrap();
    write_urb(&mut driver, &short).await.unwrap();
    let old = command(&mut device).await;
    let pending = command(&mut device).await;
    let cancel = Urb {
        command: CMD_UNLINK,
        unlink_seqnum: 2,
        ..adb(4, 0)
    };
    write_urb(&mut driver, &cancel).await.unwrap();
    assert_eq!(reply(&mut driver, &cancel).await.status, -104);
    write_urb(&mut device, &old.completion(0, b"late".to_vec()))
        .await
        .unwrap();
    assert_eq!(reply(&mut driver, &short).await.data, b"la");

    let change = control(5, [1, 11, 0, 0, 0, 0, 0, 0]);
    write_urb(&mut driver, &change).await.unwrap();
    let interface = command(&mut device).await;
    assert_eq!(interface.setup, change.setup);
    write_urb(&mut device, &interface.completion(0, vec![]))
        .await
        .unwrap();
    assert_eq!(reply(&mut driver, &change).await.status, 0);
    write_urb(&mut device, &pending.completion(0, b"ok".to_vec()))
        .await
        .unwrap();
    for (seq, bytes) in [(6, b"te"), (7, b"ok")] {
        let read = adb(seq, 64);
        write_urb(&mut driver, &read).await.unwrap();
        assert_eq!(reply(&mut driver, &read).await.data, bytes);
    }
}

#[tokio::test(start_paused = true)]
async fn pending_zero_length_input_allows_read_ahead_subscription() {
    let (mut driver, mut device, _stop) = pair(2);
    let zero = input(1, 0);
    let next = input(2, 64);
    write_urb(&mut driver, &zero).await.unwrap();
    let direct = command(&mut device).await;
    write_urb(&mut driver, &next).await.unwrap();
    let read = command(&mut device).await;
    write_urb(&mut device, &direct.completion(0, vec![]))
        .await
        .unwrap();
    assert_eq!(reply(&mut driver, &zero).await.status, 0);
    write_urb(&mut device, &read.completion(0, vec![42]))
        .await
        .unwrap();
    assert_eq!(reply(&mut driver, &next).await.data, [42]);
}
