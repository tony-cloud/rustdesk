use std::{io, time::Duration};
use tokio::{
    io::{duplex, split, AsyncReadExt, AsyncWriteExt, DuplexStream, ReadHalf, WriteHalf},
    sync::watch,
    time::{sleep, timeout, Instant},
};
use usb_tunnel_proto::{
    read_command, read_frame, read_reply, write_frame, write_urb, Body, Descriptor,
    DescriptorSnapshot, Frame, Pending, Platform, Urb, CMD_SUBMIT, CMD_UNLINK, DIR_IN, DIR_OUT,
    RET_SUBMIT, RET_UNLINK,
};
use usb_tunnel_proxy::{run_exporter, run_importer, PumpOptions};

const DEVID: u32 = 0x10002;
const IO_TIMEOUT: Duration = Duration::from_secs(1);

fn snapshot(vid: u16) -> DescriptorSnapshot {
    let [lo, hi] = vid.to_le_bytes();
    DescriptorSnapshot {
        devid: DEVID,
        speed: 2,
        descriptors: vec![
            Descriptor {
                kind: 1,
                index: 0,
                w_index: 0,
                data: vec![18, 1, 0, 2, 0, 0, 0, 64, lo, hi, 1, 0x60, 0, 1, 0, 0, 0, 1],
            },
            Descriptor {
                kind: 2,
                index: 0,
                w_index: 0,
                data: vec![
                    9, 2, 39, 0, 1, 1, 0, 0x80, 50, // Configuration
                    9, 4, 0, 0, 3, 0xff, 0, 0, 0, // Vendor interface
                    7, 5, 0x81, 2, 64, 0, 0, // Bulk IN
                    7, 5, 0x82, 2, 64, 0, 0, // Bulk IN
                    7, 5, 0x02, 2, 64, 0, 0, // Bulk OUT
                ],
            },
        ],
    }
}

fn options() -> PumpOptions {
    PumpOptions {
        compression: true,
        streaming_endpoints: Some(vec![0x81, 0x82]),
        read_ahead_depth: 0,
        ..Default::default()
    }
}

// Each direction has its own delay and write fragmentation. Keep the byte stream ordered.
async fn relay(
    mut src: ReadHalf<DuplexStream>,
    mut dst: WriteHalf<DuplexStream>,
) -> io::Result<()> {
    let mut buf = [0; 8192];
    for delay in [80, 93, 84, 89].into_iter().cycle() {
        let n = src.read(&mut buf).await?;
        if n == 0 {
            return dst.shutdown().await;
        }
        sleep(Duration::from_millis(delay)).await;
        for fragment in buf[..n].chunks(17) {
            dst.write_all(fragment).await?;
            tokio::task::yield_now().await;
        }
    }
    Ok(())
}

struct Link {
    host: DuplexStream,
    device: DuplexStream,
    _stop: watch::Sender<bool>,
}

impl Link {
    fn new(vid: u16, options: PumpOptions) -> Self {
        Self::with_snapshot(snapshot(vid), options)
    }

    fn with_snapshot(snapshot: DescriptorSnapshot, options: PumpOptions) -> Self {
        let (host, vhci) = duplex(8192);
        let (device, stub) = duplex(8192);
        let (import_wan, left) = duplex(8192);
        let (export_wan, right) = duplex(8192);
        let (left_rx, left_tx) = split(left);
        let (right_rx, right_tx) = split(right);
        tokio::spawn(relay(left_rx, right_tx));
        tokio::spawn(relay(right_rx, left_tx));
        let (stop, rx) = watch::channel(false);
        tokio::spawn(run_exporter(
            stub,
            export_wan,
            snapshot.clone(),
            options.clone(),
            rx.clone(),
        ));
        tokio::spawn(run_importer(vhci, import_wan, snapshot, options, rx));
        Self {
            host,
            device,
            _stop: stop,
        }
    }

    async fn physical_request(&mut self) -> Urb {
        timeout(IO_TIMEOUT, read_command(&mut self.device))
            .await
            .expect("no request reached the physical driver")
            .unwrap()
    }

    async fn complete(&mut self, request: &Urb, bytes: &[u8]) {
        write_urb(&mut self.device, &request.completion(0, bytes.to_vec()))
            .await
            .unwrap();
    }

    async fn local(&mut self, request: &Urb) -> Urb {
        let start = Instant::now();
        write_urb(&mut self.host, request).await.unwrap();
        let result = reply(&mut self.host, request).await;
        assert_eq!(start.elapsed(), Duration::ZERO, "unexpected WAN delay");
        result
    }
}

fn input(seqnum: u32, ep: u32, length: u32) -> Urb {
    Urb {
        command: CMD_SUBMIT,
        devid: DEVID,
        seqnum,
        direction: DIR_IN,
        ep,
        length,
        ..Default::default()
    }
}

fn unlink(seqnum: u32, target: &Urb) -> Urb {
    Urb {
        command: CMD_UNLINK,
        seqnum,
        devid: DEVID,
        direction: target.direction,
        ep: target.ep,
        unlink_seqnum: target.seqnum,
        ..Default::default()
    }
}

async fn reply(host: &mut DuplexStream, request: &Urb) -> Urb {
    let response = timeout(
        IO_TIMEOUT,
        read_reply(host, |seq| {
            assert_eq!(seq, request.seqnum, "unexpected or duplicate completion");
            Some(Pending::from(request))
        }),
    )
    .await
    .expect("no local USB/IP completion")
    .unwrap();
    assert_eq!(response.seqnum, request.seqnum);
    assert_eq!(
        response.command,
        if request.command == CMD_SUBMIT {
            RET_SUBMIT
        } else {
            RET_UNLINK
        }
    );
    response
}

fn check_latency(label: &str, mut samples: Vec<Duration>) {
    samples.sort_unstable();
    let median = samples[samples.len() / 2];
    eprintln!(
        "{label} median local USB/IP round trip {median:?} over {} requests",
        samples.len()
    );
    assert!(median < Duration::from_millis(1));
}

#[tokio::test(start_paused = true)]
async fn ep0_hits_are_local_until_set_configuration() {
    let mut link = Link::new(0x303a, options());
    let expected = &snapshot(0x303a).descriptors[0].data[..8];
    let mut get = Urb {
        setup: [0x80, 6, 0, 1, 0, 0, 8, 0],
        ..input(1, 0, 8)
    };
    let mut samples = Vec::new();
    for seq in 1..=31 {
        get.seqnum = seq;
        let start = std::time::Instant::now();
        let result = link.local(&get).await;
        samples.push(start.elapsed());
        assert_eq!(result.status, 0);
        assert_eq!(result.data, expected);
    }
    check_latency("EP0", samples);

    let set = Urb {
        direction: DIR_OUT,
        setup: [0, 9, 1, 0, 0, 0, 0, 0],
        ..input(32, 0, 0)
    };
    write_urb(&mut link.host, &set).await.unwrap();
    let physical = link.physical_request().await;
    assert_eq!(physical.setup, set.setup);
    link.complete(&physical, &[]).await;
    assert_eq!(reply(&mut link.host, &set).await.status, 0);

    get.seqnum = 33;
    let start = Instant::now();
    write_urb(&mut link.host, &get).await.unwrap();
    let physical = link.physical_request().await;
    assert_eq!(physical.setup, get.setup);
    link.complete(&physical, expected).await;
    assert_eq!(reply(&mut link.host, &get).await.data, expected);
    assert!(start.elapsed() > Duration::from_millis(150));
}

#[tokio::test(start_paused = true)]
async fn cancel_during_return_flight_preserves_every_byte_and_completes_once() {
    let mut link = Link::new(0x303a, options());
    let submit = input(1, 1, 64);
    let bytes: Vec<_> = (0..31).collect();
    let start = Instant::now();
    write_urb(&mut link.host, &submit).await.unwrap();
    let physical = link.physical_request().await;
    link.complete(&physical, &bytes).await;
    sleep(Duration::from_millis(10)).await;
    assert!((80..=100).contains(&start.elapsed().as_millis()));
    assert_eq!(link.local(&unlink(2, &submit)).await.status, -104);
    sleep(Duration::from_millis(250)).await;

    let mut samples = Vec::new();
    for (i, byte) in bytes.into_iter().enumerate() {
        let read = input(3 + i as u32, 1, 1);
        let start = std::time::Instant::now();
        let result = link.local(&read).await;
        samples.push(start.elapsed());
        assert_eq!(result.status, 0);
        assert_eq!(result.data, [byte]);
    }
    check_latency("Bulk IN FIFO", samples);

    let next = input(34, 1, 512);
    write_urb(&mut link.host, &next).await.unwrap();
    let physical = link.physical_request().await;
    assert_eq!(physical.command, CMD_SUBMIT);
    assert_eq!(physical.length, next.length);
    link.complete(&physical, &[42; 512]).await;
    assert_eq!(reply(&mut link.host, &next).await.data, [42; 512]);
    assert_eq!(link.local(&unlink(35, &next)).await.status, 0);
}

#[tokio::test(start_paused = true)]
async fn direct_serial_reads_keep_late_bytes_without_subscribing() {
    let mut esp = snapshot(0x303a);
    esp.descriptors[0].data[10..12].copy_from_slice(&0x1001u16.to_le_bytes());
    esp.descriptors[1].data = vec![
        9, 2, 71, 0, 3, 1, 0, 0xc0, 250, 9, 4, 0, 0, 1, 2, 2, 0, 0, 7, 5, 0x82, 3, 64, 0,
        1, // ACM
        9, 4, 1, 0, 2, 10, 2, 0, 0, 7, 5, 1, 2, 64, 0, 1, 7, 5, 0x81, 2, 64, 0, 1, // Data
        9, 4, 2, 0, 2, 0xff, 0xff, 1, 0, 7, 5, 2, 2, 64, 0, 1, 7, 5, 0x83, 2, 64, 0,
        1, // JTAG
    ];
    let mut ftdi = snapshot(0x0403);
    ftdi.descriptors[0].data[10..12].copy_from_slice(&0xfe72u16.to_le_bytes());
    ftdi.descriptors[1].data = vec![
        9, 2, 32, 0, 1, 1, 0, 0xa0, 50, 9, 4, 0, 0, 2, 0xff, 0xff, 0xff, 0, 7, 5, 0x81, 2, 64, 0,
        0, 7, 5, 2, 2, 64, 0, 0,
    ];
    let ch341 = |vid, pid: u16| {
        let mut device = snapshot(vid);
        device.descriptors[0].data[10..12].copy_from_slice(&pid.to_le_bytes());
        device.descriptors[1].data = vec![
            9, 2, 39, 0, 1, 1, 0, 0x80, 50, 9, 4, 0, 0, 3, 0xff, 1, 2, 0, // CH341 UART
            7, 5, 0x82, 2, 32, 0, 0, // Bulk IN
            7, 5, 2, 2, 32, 0, 0, // Bulk OUT
            7, 5, 0x81, 3, 8, 0, 1, // Interrupt IN
        ];
        (device, 2)
    };
    for (device, ep) in [
        (esp, 1),
        (ftdi, 1),
        ch341(0x1a86, 0x5523),
        ch341(0x4348, 0x5523),
        ch341(0x9986, 0x7523),
        ch341(0x2184, 0x0057),
    ] {
        let options = PumpOptions {
            exporter_platform: Some(Platform::Windows),
            ..Default::default()
        };
        let mut link = Link::with_snapshot(device.clone(), options);
        let first = input(1, ep, 128);
        let retry = input(3, ep, 64);
        write_urb(&mut link.host, &first).await.unwrap();
        let physical = link.physical_request().await;
        assert_eq!(physical.length, first.length);
        assert_eq!(link.local(&unlink(2, &first)).await.status, -104);
        write_urb(&mut link.host, &retry).await.unwrap();
        assert!(
            timeout(Duration::from_millis(250), read_command(&mut link.device))
                .await
                .is_err()
        );
        let bytes: Vec<_> = (0..68).collect();
        link.complete(&physical, &bytes).await;
        let result = reply(&mut link.host, &retry).await;
        assert_eq!(result.status, 0);
        assert_eq!(result.data, bytes[..64]);
        assert_eq!(link.local(&input(4, ep, 64)).await.data, bytes[64..]);
        let next = input(5, ep, 32);
        write_urb(&mut link.host, &next).await.unwrap();
        let physical = link.physical_request().await;
        assert_eq!(physical.command, CMD_SUBMIT);
        assert_eq!(physical.length, next.length);
        assert_eq!(link.local(&unlink(6, &next)).await.status, -104);
        let waiting = input(7, ep, 32);
        write_urb(&mut link.host, &waiting).await.unwrap();
        link.complete(&physical, &[]).await;
        let result = reply(&mut link.host, &waiting).await;
        assert_eq!(result.status, 0);
        assert!(result.data.is_empty());

        let mut link = Link::with_snapshot(device, PumpOptions::default());
        write_urb(&mut link.host, &first).await.unwrap();
        let physical = link.physical_request().await;
        assert_eq!(physical.length, first.length);
        assert_eq!(link.local(&unlink(2, &first)).await.status, -104);
        let cancel = link.physical_request().await;
        assert_eq!(cancel.unlink_seqnum, physical.seqnum);
        write_urb(&mut link.host, &retry).await.unwrap();
        let next = link.physical_request().await;
        link.complete(&physical, b"\x01\x60late").await;
        link.complete(&cancel, &[]).await;
        assert_eq!(reply(&mut link.host, &retry).await.data, b"\x01\x60late");

        let clear = Urb {
            direction: DIR_OUT,
            setup: [2, 1, 0, 0, 0x80 | ep as u8, 0, 0, 0],
            ..input(4, 0, 0)
        };
        write_urb(&mut link.host, &clear).await.unwrap();
        let control = link.physical_request().await;
        assert_eq!(control.setup, clear.setup);
        link.complete(&control, &[]).await;
        assert_eq!(reply(&mut link.host, &clear).await.status, 0);
        link.complete(&next, b"\x01\x60next").await;
        sleep(Duration::from_millis(250)).await;
        assert_eq!(link.local(&input(5, ep, 64)).await.data, b"\x01\x60next");
    }
}

#[tokio::test(start_paused = true)]
async fn linux_adb_retry_keeps_a_partial_physical_read() {
    let mut adb = snapshot(0x18d1);
    adb.speed = 3;
    adb.descriptors[1].data = vec![
        9, 2, 32, 0, 1, 1, 0, 0x80, 50, 9, 4, 0, 0, 2, 0xff, 0x42, 1, 0, // ADB
        7, 5, 0x81, 2, 0, 2, 0, 7, 5, 2, 2, 0, 2, 0,
    ];
    let mut link = Link::with_snapshot(
        adb,
        PumpOptions {
            exporter_platform: Some(Platform::Linux),
            ..Default::default()
        },
    );
    let first = input(1, 1, 1024);
    let start = Instant::now();
    write_urb(&mut link.host, &first).await.unwrap();
    let physical = link.physical_request().await;
    assert_eq!(physical.length, first.length);
    // The driver holds one full packet until a short packet ends the transfer.
    let mut bytes = vec![0x11; 512];
    tokio::time::sleep_until(start + Duration::from_millis(100)).await;
    assert_eq!(link.local(&unlink(2, &first)).await.status, -104);
    let retry = input(3, 1, 1024);
    write_urb(&mut link.host, &retry).await.unwrap();
    assert!(
        timeout(Duration::from_millis(100), read_command(&mut link.device))
            .await
            .is_err()
    );
    assert_eq!(link.local(&unlink(4, &retry)).await.status, -104);
    let next = input(5, 1, 1024);
    write_urb(&mut link.host, &next).await.unwrap();
    bytes.extend_from_slice(&[0x22; 60]);
    link.complete(&physical, &bytes).await;
    let result = reply(&mut link.host, &next).await;
    assert_eq!(result.status, 0);
    assert_eq!(result.data, bytes);
}

#[tokio::test(start_paused = true)]
async fn physical_completion_beats_unlink_while_the_next_read_is_pending() {
    let mut link = Link::new(
        0x303a,
        PumpOptions {
            exporter_platform: Some(Platform::Linux),
            ..options()
        },
    );
    let first = input(1, 1, 64);
    write_urb(&mut link.host, &first).await.unwrap();
    let physical = link.physical_request().await;
    assert_eq!(link.local(&unlink(2, &first)).await.status, -104);
    let retry = input(3, 1, 64);
    write_urb(&mut link.host, &retry).await.unwrap();
    let cancel = link.physical_request().await;
    assert_eq!(cancel.command, CMD_UNLINK);
    assert_eq!(cancel.unlink_seqnum, physical.seqnum);
    let second = link.physical_request().await;
    assert_eq!(second.command, CMD_SUBMIT);
    link.complete(&physical, b"first").await;
    link.complete(&cancel, &[]).await;
    assert_eq!(reply(&mut link.host, &retry).await.data, b"first");
    link.complete(&second, b"second").await;
    sleep(Duration::from_millis(300)).await;
    assert_eq!(link.local(&input(4, 1, 64)).await.data, b"second");
}

#[tokio::test(start_paused = true)]
async fn reversed_completions_stay_in_submission_order_per_endpoint() {
    let mut link = Link::new(0x303a, options());
    let reads = [input(1, 1, 64), input(2, 2, 64), input(3, 1, 64)];
    for read in &reads {
        write_urb(&mut link.host, read).await.unwrap();
    }
    let mut physical = Vec::new();
    for read in &reads {
        let request = link.physical_request().await;
        assert_eq!(request.ep, read.ep);
        physical.push(request);
    }
    for (i, request) in physical.iter().enumerate().rev() {
        link.complete(request, &[i as u8; 64]).await;
    }
    for read in &reads {
        let cancel = unlink(read.seqnum + 3, read);
        assert_eq!(link.local(&cancel).await.status, -104);
    }
    sleep(Duration::from_millis(400)).await;
    for (seq, ep, byte) in [(7, 2, 1), (8, 1, 0), (9, 1, 2)] {
        assert_eq!(link.local(&input(seq, ep, 64)).await.data, [byte; 64]);
    }
}

#[tokio::test(start_paused = true)]
async fn ftdi_preposts_reads_and_skips_only_repeated_idle_status() {
    let mut link = Link::new(
        0x0403,
        PumpOptions {
            streaming_endpoints: Some(vec![0x81]),
            read_ahead_depth: 2,
            ..options()
        },
    );
    assert!(
        timeout(Duration::from_millis(200), read_command(&mut link.device))
            .await
            .is_err()
    );
    let demand = input(1, 1, 64);
    write_urb(&mut link.host, &demand).await.unwrap();
    let first = link.physical_request().await;
    let second = link.physical_request().await;
    assert_ne!(first.seqnum, second.seqnum);
    for request in [&first, &second] {
        assert_eq!(request.command, CMD_SUBMIT);
        assert_eq!(request.direction, DIR_IN);
        assert_eq!(request.ep, 1);
        link.complete(request, &[0x01, 0x60]).await;
    }
    let changed = link.physical_request().await;
    let payload = link.physical_request().await;
    link.complete(&changed, &[0x11, 0x60]).await;
    link.complete(&payload, &[0x11, 0x60, 0x42]).await;
    sleep(Duration::from_millis(400)).await;
    assert_eq!(reply(&mut link.host, &demand).await.data, [0x01, 0x60]);
    let expected: &[&[u8]] = &[&[0x11, 0x60], &[0x11, 0x60, 0x42]];
    for (i, bytes) in expected.iter().enumerate() {
        let read = input(i as u32 + 2, 1, 64);
        assert_eq!(link.local(&read).await.data, *bytes);
    }
}

#[tokio::test(start_paused = true)]
async fn ftdi_short_reads_repeat_status_without_losing_payload() {
    let mut link = Link::new(
        0x0403,
        PumpOptions {
            read_ahead_depth: 2,
            ..options()
        },
    );
    let demand = input(1, 1, 1);
    write_urb(&mut link.host, &demand).await.unwrap();
    let first = link.physical_request().await;
    let second = link.physical_request().await;
    link.complete(&first, &[1, 0x60, 10, 11, 12, 13]).await;
    let overflow = reply(&mut link.host, &demand).await;
    assert_eq!(overflow.status, -75);
    assert!(overflow.data.is_empty());
    assert_eq!(link.local(&input(2, 1, 2)).await.status, -75);
    assert_eq!(link.local(&input(3, 1, 3)).await.data, [1, 0x60, 10]);
    assert_eq!(link.local(&input(4, 1, 2)).await.status, -75);
    assert_eq!(link.local(&input(5, 1, 4)).await.data, [1, 0x60, 11, 12]);
    assert_eq!(link.local(&input(6, 1, 64)).await.data, [1, 0x60, 13]);

    sleep(Duration::from_millis(200)).await;
    link.complete(&second, &[0x11, 0x62]).await;
    let third = link.physical_request().await;
    link.complete(&third, &[]).await;
    sleep(Duration::from_millis(200)).await;
    assert_eq!(link.local(&input(7, 1, 2)).await.data, [0x11, 0x62]);
    let empty = link.local(&input(8, 1, 1)).await;
    assert_eq!(empty.status, 0);
    assert!(empty.data.is_empty());
}

#[tokio::test(start_paused = true)]
async fn ftdi_cancelled_multi_packet_read_keeps_status_per_packet() {
    let mut link = Link::new(0x0403, options());
    let submit = input(1, 1, 192);
    write_urb(&mut link.host, &submit).await.unwrap();
    let physical = link.physical_request().await;
    let mut data: Vec<u8> = (0..128).collect();
    data[..2].copy_from_slice(&[1, 0x60]);
    data[64..66].copy_from_slice(&[0x11, 0x61]);
    data.extend_from_slice(&[0x21, 0x62, 42, 43]);
    link.complete(&physical, &data).await;
    sleep(Duration::from_millis(10)).await;
    assert_eq!(link.local(&unlink(2, &submit)).await.status, -104);
    sleep(Duration::from_millis(250)).await;

    assert_eq!(link.local(&input(3, 1, 68)).await.data, data[..64]);
    assert_eq!(link.local(&input(4, 1, 5)).await.data, data[64..69]);
    let tail = link.local(&input(5, 1, 128)).await.data;
    assert_eq!(tail[..2], data[64..66]);
    assert_eq!(tail[2..], data[69..128]);
    assert_eq!(link.local(&input(6, 1, 4)).await.data, data[128..]);

    let next = input(7, 1, 192);
    write_urb(&mut link.host, &next).await.unwrap();
    let physical = link.physical_request().await;
    link.complete(&physical, &data).await;
    assert_eq!(reply(&mut link.host, &next).await.data, data);
}

async fn lose_data_link(stall: bool) {
    let (mut host, vhci) = duplex(8192);
    let (wan, mut peer) = duplex(if stall { 8 } else { 8192 });
    let (_stop, rx) = watch::channel(false);
    let pump = tokio::spawn(run_importer(vhci, wan, snapshot(0x303a), options(), rx));
    let requests = [input(1, 1, 64), input(2, 2, 64)];
    for request in &requests {
        write_urb(&mut host, request).await.unwrap();
    }
    let start = Instant::now();
    if !stall {
        for request in &requests {
            let (frame, _) = timeout(IO_TIMEOUT, read_frame(&mut peer, true))
                .await
                .expect("no submit reached the WAN")
                .unwrap();
            let Body::Urb(submit) = frame.body else {
                panic!("expected a pending submit");
            };
            assert_eq!(&submit, request);
        }
        drop(peer);
    }
    let mut completed = Vec::new();
    let deadline = if stall {
        Duration::from_secs(5)
    } else {
        IO_TIMEOUT
    };
    timeout(deadline, async {
        for _ in &requests {
            let response = read_reply(&mut host, |seq| {
                requests.iter().find(|r| r.seqnum == seq).map(Pending::from)
            })
            .await
            .unwrap();
            assert_eq!(response.command, RET_SUBMIT);
            assert_eq!(response.status, -104);
            completed.push(response.seqnum);
        }
        let error = pump.await.unwrap().unwrap_err();
        if stall {
            assert_eq!(error.kind(), io::ErrorKind::TimedOut);
        }
    })
    .await
    .expect("failed to drain pending USB/IP requests after losing the WAN");
    completed.sort_unstable();
    assert_eq!(completed, [1, 2]);
    assert!(start.elapsed() < deadline);
}

#[tokio::test(start_paused = true)]
async fn delayed_pong_counts_toward_the_data_heartbeat_deadline() {
    let (_host, vhci) = duplex(8192);
    let (wan, mut peer) = duplex(8192);
    let (_stop, rx) = watch::channel(false);
    let pump = tokio::spawn(run_importer(vhci, wan, snapshot(0x303a), options(), rx));
    let (mut ping, _) = read_frame(&mut peer, true).await.unwrap();
    let Body::Ping(nonce) = ping.body else {
        panic!("expected ping")
    };
    let sent = Instant::now();
    sleep(Duration::from_millis(800)).await;
    ping.body = Body::Pong(nonce);
    write_frame(&mut peer, &ping, true, false).await.unwrap();
    let error = pump.await.unwrap().unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::TimedOut);
    assert!((3000..=3010).contains(&sent.elapsed().as_millis()));
}

#[tokio::test(start_paused = true)]
async fn idle_link_with_jitter_survives_the_heartbeat_deadline() {
    let mut link = Link::new(0x303a, options());
    sleep(Duration::from_secs(6)).await;
    let write = Urb {
        direction: DIR_OUT,
        data: vec![0x42; 512],
        ..input(1, 2, 512)
    };
    write_urb(&mut link.host, &write).await.unwrap();
    let physical = link.physical_request().await;
    assert_eq!(physical.data, write.data);
    link.complete(&physical, &[]).await;
    let result = reply(&mut link.host, &write).await;
    assert_eq!(result.status, 0);
    assert_eq!(result.length, write.length);
}

#[tokio::test(start_paused = true)]
async fn final_bulk_in_before_eof_completes_once() {
    for read_ahead_depth in [0, 2] {
        let (mut host, vhci) = duplex(8192);
        let (wan, mut peer) = duplex(8192);
        let (_stop, rx) = watch::channel(false);
        let opts = PumpOptions {
            read_ahead_depth,
            ..options()
        };
        let pump = tokio::spawn(run_importer(vhci, wan, snapshot(0x303a), opts, rx));
        let request = input(1, 1, 64);
        write_urb(&mut host, &request).await.unwrap();
        let (mut frame, _) = timeout(IO_TIMEOUT, read_frame(&mut peer, true))
            .await
            .unwrap()
            .unwrap();
        let data = b"final bytes";
        frame.body = match frame.body {
            Body::Urb(submit) if read_ahead_depth == 0 => {
                Body::Urb(submit.completion(0, data.to_vec()))
            }
            Body::ReadAhead { endpoint, .. } if read_ahead_depth == 2 => Body::ReadAhead {
                endpoint,
                status: 0,
                data: data.to_vec(),
            },
            _ => panic!("expected a bulk IN request or subscription"),
        };
        write_frame(&mut peer, &frame, true, true).await.unwrap();
        drop(peer);

        let result = reply(&mut host, &request).await;
        assert_eq!(result.status, 0);
        assert_eq!(result.data, data);
        timeout(IO_TIMEOUT, pump)
            .await
            .unwrap()
            .unwrap()
            .unwrap_err();
        assert_eq!(host.read(&mut [0]).await.unwrap(), 0);
    }
}

#[tokio::test(start_paused = true)]
async fn final_bulk_in_before_driver_close_completes_once() {
    // Exercise fragmented writes and a whole burst buffered before EOF.
    for (read_ahead_depth, capacity) in [(0, 8), (2, 8), (4, 8192)] {
        let (host, vhci) = duplex(8192);
        let (device, stub) = duplex(8192);
        let (left, right) = duplex(capacity);
        let (_stop, rx) = watch::channel(false);
        let opts = PumpOptions {
            read_ahead_depth,
            ..options()
        };
        let export = tokio::spawn(run_exporter(
            stub,
            right,
            snapshot(0x303a),
            opts.clone(),
            rx.clone(),
        ));
        let import = tokio::spawn(run_importer(vhci, left, snapshot(0x303a), opts, rx));
        let mut link = Link {
            host,
            device,
            _stop,
        };
        let requests: Vec<_> = (1..=u32::from(read_ahead_depth.max(2)))
            .map(|seq| input(seq, 1, 64))
            .collect();
        for request in &requests {
            write_urb(&mut link.host, request).await.unwrap();
        }
        // A local descriptor hit confirms all waiters are registered.
        let barrier = Urb {
            setup: [0x80, 6, 0, 1, 0, 0, 8, 0],
            ..input(5, 0, 8)
        };
        assert_eq!(link.local(&barrier).await.status, 0);
        let mut physical = Vec::new();
        for _ in &requests {
            physical.push(link.physical_request().await);
        }
        for (submit, request) in physical.iter().zip(&requests) {
            link.complete(submit, &[request.seqnum as u8]).await;
        }
        drop(link.device);

        let importer = timeout(IO_TIMEOUT, import)
            .await
            .unwrap()
            .unwrap()
            .unwrap_err();
        for request in &requests {
            let result = reply(&mut link.host, request).await;
            assert_eq!(
                result.status, 0,
                "depth {read_ahead_depth}, seq {}, importer {importer:?}",
                request.seqnum
            );
            assert_eq!(result.data, [request.seqnum as u8]);
        }
        let err = timeout(IO_TIMEOUT, export)
            .await
            .unwrap()
            .unwrap()
            .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::NotConnected);
        assert_eq!(link.host.read(&mut [0]).await.unwrap(), 0);
    }
}

#[tokio::test(start_paused = true)]
async fn driver_close_with_stalled_wan_still_returns_disconnect() {
    let (mut device, stub) = duplex(8192);
    let (mut peer, wan) = duplex(8);
    let (_stop, rx) = watch::channel(false);
    let export = tokio::spawn(run_exporter(stub, wan, snapshot(0x303a), options(), rx));
    let frame = Frame {
        device_id: 1,
        generation: 1,
        body: Body::Urb(input(1, 1, 64)),
    };
    write_frame(&mut peer, &frame, true, true).await.unwrap();
    let submit = read_command(&mut device).await.unwrap();
    write_urb(&mut device, &submit.completion(0, vec![42]))
        .await
        .unwrap();
    drop(device);
    let err = timeout(IO_TIMEOUT, export)
        .await
        .unwrap()
        .unwrap()
        .unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::NotConnected);
}

#[tokio::test(start_paused = true)]
async fn eof_drains_pending_submits_immediately() {
    lose_data_link(false).await;
}

#[tokio::test(start_paused = true)]
async fn stalled_writer_does_not_block_local_completions_or_the_deadline() {
    lose_data_link(true).await;
}
