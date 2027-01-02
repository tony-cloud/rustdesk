use super::*;
use std::sync::{
    atomic::{AtomicUsize, Ordering},
    Mutex,
};
use tokio::io::{duplex, DuplexStream};
use usb_tunnel_platform::{descriptor_facts, Attached, Captured, Lease};
use usb_tunnel_proto::{
    read_command, read_reply, write_urb, BoxStream, Descriptor, DescriptorSnapshot, Pending,
    StreamRole, Urb, CMD_SUBMIT, DIR_OUT,
};

#[derive(Default)]
struct Lab {
    connect_delay: Duration,
    capture_delay: Duration,
    attach_delay: Duration,
    unbind_delay: Duration,
    import_lease: Mutex<Option<Lease>>,
    links: Mutex<HashMap<StreamRole, DuplexStream>>,
    waiting: tokio::sync::Notify,
    watching: tokio::sync::Notify,
    physical: Mutex<Option<DuplexStream>>,
    virtual_port: Mutex<Option<DuplexStream>>,
    arrived: Mutex<Vec<DeviceInfo>>,
    releases: Arc<AtomicUsize>,
    captured: Mutex<Vec<String>>,
    attached: Mutex<Vec<u16>>,
}

impl Lab {
    fn lease(&self, delay: Duration) -> Lease {
        let count = self.releases.clone();
        Lease::new(move || {
            if !delay.is_zero() {
                std::thread::sleep(delay);
            }
            count.fetch_add(1, Ordering::SeqCst);
            Ok(())
        })
    }
}

#[async_trait::async_trait]
impl StreamProvider for Lab {
    async fn open(&self, role: StreamRole) -> io::Result<BoxStream> {
        if !self.connect_delay.is_zero() {
            time::sleep(self.connect_delay).await;
        }
        let (a, b) = duplex(2048);
        assert!(self.links.lock().unwrap().insert(role, b).is_none());
        self.waiting.notify_one();
        Ok(Box::new(a))
    }

    async fn accept(&self, role: StreamRole) -> io::Result<BoxStream> {
        loop {
            if let Some(stream) = self.links.lock().unwrap().remove(&role) {
                return Ok(Box::new(stream));
            }
            self.waiting.notified().await;
        }
    }
}

const CAPTURE_NIC: u8 = 10;
const COMPOSITE_MSC: u8 = 11;
const OTHER_MSC: u8 = 12;

fn snapshot(pid: u8) -> DescriptorSnapshot {
    let mut snapshot = DescriptorSnapshot {
        devid: 0x10002,
        speed: 3,
        descriptors: vec![
            Descriptor {
                kind: 1,
                index: 0,
                w_index: 0,
                data: vec![
                    18, 1, 0, 2, 0, 0, 0, 64, 0x3a, 0x30, pid, 0, 0, 1, 0, 0, 0, 1,
                ],
            },
            Descriptor {
                kind: 2,
                index: 0,
                w_index: 0,
                data: vec![
                    9, 2, 25, 0, 1, 1, 0, 0x80, 50, 9, 4, 0, 0, 1, 255, 0, 0, 0, 7, 5, 2, 2, 0, 2,
                    0,
                ],
            },
        ],
    };
    if pid == CAPTURE_NIC {
        snapshot.descriptors[1].data[14..17].copy_from_slice(&[2, 6, 0]);
    }
    if matches!(pid, COMPOSITE_MSC | OTHER_MSC) {
        let config = &mut snapshot.descriptors[1].data;
        config[2] = 48;
        config[4] = 2;
        config[20] = 3;
        config.extend_from_slice(&[
            9, 4, 1, 0, 2, 8, 6, 0x50, 0, 7, 5, 2, 2, 0, 2, 0, 7, 5, 0x81, 2, 0, 2, 0,
        ]);
    }
    snapshot
}

fn device(port: &str, pid: u8) -> DeviceInfo {
    let mut facts = descriptor_facts(&snapshot(pid)).unwrap();
    facts.virtual_bus = Some(false);
    facts.network.complete = true;
    DeviceInfo {
        id: format!("board-{pid}"),
        port: port.into(),
        label: "Board".into(),
        facts,
    }
}

#[async_trait::async_trait]
impl Backend for Lab {
    async fn enumerate(&self) -> io::Result<Vec<DeviceInfo>> {
        Ok(vec![device("1-2", 1)])
    }

    async fn capture(&self, device: &DeviceInfo, approval: &Approval) -> io::Result<Captured> {
        approval.check(device)?;
        if !self.capture_delay.is_zero() {
            time::sleep(self.capture_delay).await;
        }
        self.captured.lock().unwrap().push(device.id.clone());
        let (stream, driver) = duplex(1024);
        *self.physical.lock().unwrap() = Some(driver);
        Ok(Captured {
            snapshot: snapshot(device.facts.pid as u8),
            stream: Box::new(stream),
            lease: self.lease(self.unbind_delay),
        })
    }

    async fn attach(&self, snapshot: &DescriptorSnapshot) -> io::Result<Attached> {
        if !self.attach_delay.is_zero() {
            time::sleep(self.attach_delay).await;
        }
        self.attached.lock().unwrap().push(snapshot.vid_pid()?.1);
        let (stream, driver) = duplex(1024);
        *self.virtual_port.lock().unwrap() = Some(driver);
        Ok(Attached {
            stream: Box::new(stream),
            lease: self
                .import_lease
                .lock()
                .unwrap()
                .take()
                .unwrap_or_else(|| self.lease(Duration::ZERO)),
        })
    }

    async fn wait_for_arrival(&self, _port: &str) -> io::Result<DeviceInfo> {
        self.watching.notify_one();
        let next = self.arrived.lock().unwrap().pop();
        match next {
            Some(device) => Ok(device),
            None => std::future::pending().await,
        }
    }
}

fn config(dialer: bool) -> SessionConfig {
    SessionConfig {
        dialer,
        platform: Platform::Linux,
        export: true,
        import: true,
        lz4: dialer,
    }
}

async fn event(rx: &mut mpsc::Receiver<Event>) -> Event {
    time::timeout(Duration::from_secs(4), rx.recv())
        .await
        .unwrap()
        .unwrap()
}

async fn share(
    session: &Session,
    peer: &Session,
    peer_events: &mut mpsc::Receiver<Event>,
    device_id: u64,
) {
    session
        .send(Command::Share {
            request_id: None,
            export: Export {
                device_id,
                device: device("1-2", 1),
                approval: Approval::default(),
                options: PumpOptions::default(),
            },
        })
        .await
        .unwrap();
    let Event::Offer {
        request_id,
        device,
        squelch: None,
    } = event(peer_events).await
    else {
        panic!("expected an offer");
    };
    assert_eq!(device.device_id, device_id);
    peer.send(Command::Accept {
        request_id,
        options: PumpOptions::default(),
    })
    .await
    .unwrap();
}

async fn bulk_out(importer: &Lab, exporter: &Lab, seqnum: u32, data: &[u8]) {
    let mut host = importer.virtual_port.lock().unwrap().take().unwrap();
    let mut physical = exporter.physical.lock().unwrap().take().unwrap();
    let request = Urb {
        command: CMD_SUBMIT,
        devid: 0x10002,
        seqnum,
        direction: DIR_OUT,
        ep: 2,
        length: data.len() as u32,
        data: data.to_vec(),
        ..Default::default()
    };
    write_urb(&mut host, &request).await.unwrap();
    assert_eq!(read_command(&mut physical).await.unwrap(), request);
    let completion = request.completion(0, vec![]);
    write_urb(&mut physical, &completion).await.unwrap();
    let reply = read_reply(&mut host, |seq| {
        (seq == seqnum).then(|| Pending::from(&request))
    })
    .await
    .unwrap();
    assert_eq!(reply, completion);
    *importer.virtual_port.lock().unwrap() = Some(host);
    *exporter.physical.lock().unwrap() = Some(physical);
}

#[tokio::test]
async fn storage_override_is_scoped_to_the_offered_device() {
    let (left, right) = duplex(256);
    let lab = Arc::new(Lab::default());
    let (client, mut local, first) = start(left, lab.clone(), lab.clone(), config(true));
    let (server, mut remote, second) = start(right, lab.clone(), lab.clone(), config(false));
    assert!(matches!(event(&mut local).await, Event::Ready { .. }));
    assert!(matches!(event(&mut remote).await, Event::Ready { .. }));
    for (device_id, squelch) in [(1, Some(true)), (3, None), (5, Some(true))] {
        client
            .send(Command::Share {
                request_id: None,
                export: Export {
                    device_id,
                    device: device("1-2", COMPOSITE_MSC),
                    approval: Approval::default(),
                    options: PumpOptions {
                        squelch_composite_msc: squelch,
                        ..Default::default()
                    },
                },
            })
            .await
            .unwrap();
        let Event::Offer {
            request_id,
            squelch: received,
            ..
        } = event(&mut remote).await
        else {
            panic!("expected offer");
        };
        assert_eq!(received, squelch);
        if device_id != 5 {
            server.send(Command::Reject { request_id }).await.unwrap();
            assert!(
                matches!(event(&mut local).await, Event::Failure { device_id: Some(id), .. } if id == device_id)
            );
            continue;
        }
        server
            .send(Command::Accept {
                request_id,
                options: PumpOptions {
                    squelch_composite_msc: received,
                    ..Default::default()
                },
            })
            .await
            .unwrap();
        for rx in [&mut local, &mut remote] {
            assert!(matches!(event(rx).await, Event::Active { .. }));
        }
        lab.arrived.lock().unwrap().push(device("1-2", OTHER_MSC));
        lab.physical.lock().unwrap().take();
        for rx in [&mut local, &mut remote] {
            assert!(matches!(
                event(rx).await,
                Event::Active { generation: 2, .. }
            ));
        }
        let mut test_unit_ready = [0; 31];
        test_unit_ready[..4].copy_from_slice(b"USBC");
        test_unit_ready[14] = 6;
        time::timeout(DEADLINE, bulk_out(&lab, &lab, 1, &test_unit_ready))
            .await
            .unwrap();
    }
    client.close();
    let _closed = tokio::try_join!(first, second).unwrap();
}

#[tokio::test]
async fn simultaneous_exports_cycle_only_the_matching_port_and_release_on_close() {
    let (left, right) = duplex(128);
    let links = Arc::new(Lab::default());
    let a = Arc::new(Lab::default());
    let b = Arc::new(Lab::default());
    let (client, mut local, first) = start(left, links.clone(), a.clone(), config(true));
    let (server, mut remote, second) = start(right, links, b.clone(), config(false));
    assert!(matches!(
        event(&mut local).await,
        Event::Ready { lz4: false, .. }
    ));
    assert!(matches!(
        event(&mut remote).await,
        Event::Ready { lz4: false, .. }
    ));
    share(&client, &server, &mut remote, 1).await;
    for rx in [&mut local, &mut remote] {
        assert!(matches!(
            event(rx).await,
            Event::Active {
                device_id: 1,
                generation: 1,
                ..
            }
        ));
    }
    share(&server, &client, &mut local, 2).await;
    for rx in [&mut local, &mut remote] {
        assert!(matches!(
            event(rx).await,
            Event::Active {
                device_id: 2,
                generation: 1,
                ..
            }
        ));
    }
    time::timeout(DEADLINE, async {
        tokio::join!(
            bulk_out(&b, &a, 11, b"to client"),
            bulk_out(&a, &b, 22, b"to server board"),
        );
    })
    .await
    .unwrap();
    *a.arrived.lock().unwrap() = vec![device("1-2", 3), device("1-20", 2)];
    a.physical.lock().unwrap().take();
    for rx in [&mut local, &mut remote] {
        let next = event(rx).await;
        assert!(
            matches!(
                next,
                Event::Active {
                    device_id: 1,
                    generation: 2,
                    device: Device {
                        vid: 0x303a,
                        pid: 3,
                        ..
                    }
                }
            ),
            "{next:?}"
        );
    }
    assert_eq!(*a.captured.lock().unwrap(), ["board-1", "board-3"]);
    assert_eq!(*b.attached.lock().unwrap(), [1, 3]);
    assert_eq!(b.releases.load(Ordering::SeqCst), 1);
    drop(local);
    let _closed = tokio::try_join!(first, second).unwrap();
    assert_eq!(a.releases.load(Ordering::SeqCst), 3);
    assert_eq!(b.releases.load(Ordering::SeqCst), 3);
}

#[tokio::test(start_paused = true)]
async fn blocked_control_writer_cannot_postpone_liveness_deadline() {
    let (left, _unread) = duplex(1);
    let lab = Arc::new(Lab::default());
    let (_handle, _events, task) = start(left, lab.clone(), lab, config(true));
    let now = Instant::now();
    let error = task.await.unwrap().unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::TimedOut);
    assert!(now.elapsed() <= Duration::from_secs(3));
}

#[tokio::test]
async fn idle_capture_nic_requires_viewer_approval_and_never_rebinds() {
    // PID 9 has only a vendor interface. The exporter OS identifies the NIC.
    for (viewer_exports, approve, pid) in [
        (true, false, CAPTURE_NIC),
        (true, true, CAPTURE_NIC),
        (false, false, 9),
        (false, true, 9),
        (false, true, CAPTURE_NIC),
    ] {
        let (left, right) = duplex(256);
        let lab = Arc::new(Lab::default());
        let (exporter, mut local, first) = start_with_unrouted_capture_nic_support(
            left,
            lab.clone(),
            lab.clone(),
            config(viewer_exports),
        );
        let (importer, mut remote, second) = start_with_unrouted_capture_nic_support(
            right,
            lab.clone(),
            lab.clone(),
            config(!viewer_exports),
        );
        assert!(matches!(event(&mut local).await, Event::Ready { .. }));
        assert!(matches!(event(&mut remote).await, Event::Ready { .. }));
        let mut nic = device("1-2", pid);
        nic.facts.network.is_nic = true;
        let mut approval = Approval::default();
        approval.config.allow_unrouted_capture_nic = !viewer_exports || approve;
        exporter
            .send(Command::Share {
                request_id: None,
                export: Export {
                    device_id: if viewer_exports { 1 } else { 2 },
                    device: nic.clone(),
                    approval,
                    options: PumpOptions::default(),
                },
            })
            .await
            .unwrap();
        if !viewer_exports || approve {
            let Event::Offer {
                request_id, device, ..
            } = event(&mut remote).await
            else {
                panic!("expected idle NIC offer");
            };
            assert_eq!(device.warnings, UNROUTED_CAPTURE_NIC);
            let mut options = PumpOptions::default();
            options.import_policy.allow_unrouted_capture_nic = !viewer_exports && approve;
            importer
                .send(Command::Accept {
                    request_id,
                    options,
                })
                .await
                .unwrap();
        }
        if approve {
            assert!(matches!(event(&mut remote).await, Event::Active { .. }));
            assert!(matches!(event(&mut local).await, Event::Active { .. }));
            lab.arrived.lock().unwrap().push(nic);
            lab.physical.lock().unwrap().take();
            assert!(matches!(event(&mut local).await, Event::Failure { .. }));
            assert_eq!(*lab.attached.lock().unwrap(), [u16::from(pid)]);
            assert_eq!(lab.captured.lock().unwrap().len(), 1);
        } else {
            assert!(matches!(event(&mut local).await, Event::Failure { .. }));
            if !viewer_exports {
                assert!(matches!(event(&mut remote).await, Event::Failure { .. }));
            }
            assert!(lab.captured.lock().unwrap().is_empty());
            assert!(lab.attached.lock().unwrap().is_empty());
        }
        exporter.close();
        let _closed = tokio::try_join!(first, second).unwrap();
    }
}

#[tokio::test]
async fn standard_session_omits_capture_nics_and_still_shares_ordinary_devices() {
    let (left, right) = duplex(256);
    let lab = Arc::new(Lab::default());
    let (client, mut local, first) = start(left, lab.clone(), lab.clone(), config(true));
    let (server, mut remote, second) = start(right, lab.clone(), lab.clone(), config(false));
    assert!(matches!(event(&mut local).await, Event::Ready { .. }));
    assert!(matches!(event(&mut remote).await, Event::Ready { .. }));
    let mut nic = device("1-2", 9);
    nic.facts.network.is_nic = true;
    let mut approval = Approval::default();
    approval.config.allow_unrouted_capture_nic = true;
    server.send(Command::List).await.unwrap();
    let Event::List { request_id } = event(&mut local).await else {
        panic!("expected catalogue request");
    };
    let board = describe(1, 1, &device("1-2", 1), &Approval::default()).unwrap();
    client
        .send(Command::Devices {
            request_id,
            devices: vec![describe(3, 1, &nic, &approval).unwrap(), board.clone()],
        })
        .await
        .unwrap();
    assert!(matches!(event(&mut remote).await, Event::Devices(list) if list == [board]));
    client
        .send(Command::Share {
            request_id: None,
            export: Export {
                device_id: 3,
                device: nic,
                approval,
                options: PumpOptions::default(),
            },
        })
        .await
        .unwrap();
    assert!(matches!(
        event(&mut local).await,
        Event::Failure {
            device_id: Some(3),
            ..
        }
    ));
    share(&client, &server, &mut remote, 1).await;
    assert!(matches!(event(&mut local).await, Event::Active { .. }));
    assert!(matches!(event(&mut remote).await, Event::Active { .. }));
    assert_eq!(*lab.captured.lock().unwrap(), ["board-1"]);
    client.close();
    let _closed = tokio::try_join!(first, second).unwrap();
}

#[tokio::test]
async fn blocked_replacement_is_never_recaptured() {
    let (left, right) = duplex(256);
    let lab = Arc::new(Lab::default());
    let (client, mut local, first) = start(left, lab.clone(), lab.clone(), config(true));
    let (server, mut remote, second) = start(right, lab.clone(), lab.clone(), config(false));
    assert!(matches!(event(&mut local).await, Event::Ready { .. }));
    assert!(matches!(event(&mut remote).await, Event::Ready { .. }));
    let mut nic = device("1-2", 9);
    nic.facts.network.is_nic = true;
    client
        .send(Command::Share {
            request_id: None,
            export: Export {
                device_id: 3,
                device: nic.clone(),
                approval: Approval::default(),
                options: PumpOptions::default(),
            },
        })
        .await
        .unwrap();
    assert!(matches!(
        event(&mut local).await,
        Event::Failure {
            device_id: Some(3),
            ..
        }
    ));
    share(&client, &server, &mut remote, 1).await;
    assert!(matches!(event(&mut local).await, Event::Active { .. }));
    lab.arrived.lock().unwrap().push(nic);
    lab.physical.lock().unwrap().take();
    let Event::Failure { error, .. } = event(&mut local).await else {
        panic!("expected replacement denial");
    };
    assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
    assert_eq!(*lab.captured.lock().unwrap(), ["board-1"]);
    client.close();
    let _closed = tokio::try_join!(first, second).unwrap();
    assert_eq!(lab.releases.load(Ordering::SeqCst), 2);
}

async fn peer(stream: &mut DuplexStream, id: u64, op: Op) {
    let frame = Frame {
        device_id: 0,
        generation: 0,
        body: Body::Control(Control { request_id: id, op }),
    };
    write_frame(stream, &frame, false, false).await.unwrap();
}

async fn handshake(stream: &mut DuplexStream, events: &mut mpsc::Receiver<Event>) {
    peer(
        stream,
        1,
        Op::Hello {
            version: 1,
            platform: Platform::Linux,
            export: true,
            import: true,
            lz4: false,
        },
    )
    .await;
    peer(stream, 1, Op::Ack).await;
    assert!(matches!(event(events).await, Event::Ready { .. }));
    for _ in 0..2 {
        read_frame(stream, false).await.unwrap();
    }
}

#[tokio::test]
async fn detach_crossing_replacement_accept_keeps_the_session_open() {
    let (local, mut remote) = duplex(512);
    let lab = Arc::new(Lab::default());
    let (session, mut events, task) = start(local, lab.clone(), lab.clone(), config(true));
    handshake(&mut remote, &mut events).await;
    let mut board = describe(2, 1, &device("1-2", 1), &Approval::default()).unwrap();
    peer(&mut remote, 2, Op::Offer(board.clone())).await;
    let Event::Offer { request_id, .. } = event(&mut events).await else {
        panic!("expected offer");
    };
    session
        .send(Command::Accept {
            request_id,
            options: PumpOptions::default(),
        })
        .await
        .unwrap();
    let role = |generation| StreamRole::Data {
        device_id: 2,
        generation,
    };
    let mut stream = lab.accept(role(1)).await.unwrap();
    let frame = Frame {
        device_id: 2,
        generation: 1,
        body: Body::Snapshot(snapshot(1)),
    };
    write_frame(&mut stream, &frame, false, false)
        .await
        .unwrap();
    assert!(matches!(event(&mut events).await, Event::Active { .. }));
    drop(stream);
    board.generation = 2;
    peer(&mut remote, 3, Op::Offer(board)).await;
    let _pending = time::timeout(DEADLINE, lab.accept(role(2)))
        .await
        .unwrap()
        .unwrap();
    peer(
        &mut remote,
        4,
        Op::Detach {
            device_id: 2,
            generation: 1,
        },
    )
    .await;
    assert!(matches!(
        event(&mut events).await,
        Event::Detached { generation: 2, .. }
    ));
    peer(&mut remote, 5, Op::List).await;
    assert!(matches!(event(&mut events).await, Event::List { .. }));
    session.close();
    task.await.unwrap().unwrap();
}

#[tokio::test]
async fn late_replacement_after_local_detach_is_rejected() {
    let (local, mut remote) = duplex(512);
    let lab = Arc::new(Lab::default());
    let (session, mut events, task) = start(local, lab.clone(), lab, config(true));
    handshake(&mut remote, &mut events).await;
    let mut board = describe(2, 1, &device("1-2", 1), &Approval::default()).unwrap();
    peer(&mut remote, 2, Op::Offer(board.clone())).await;
    assert!(matches!(event(&mut events).await, Event::Offer { .. }));
    session
        .send(Command::Accept {
            request_id: 2,
            options: PumpOptions::default(),
        })
        .await
        .unwrap();
    read_frame(&mut remote, false).await.unwrap();
    session
        .send(Command::Detach {
            device_id: 2,
            generation: 1,
        })
        .await
        .unwrap();
    assert!(matches!(
        event(&mut events).await,
        Event::Detached { generation: 1, .. }
    ));
    read_frame(&mut remote, false).await.unwrap();
    board.generation = 2;
    peer(&mut remote, 3, Op::Offer(board)).await;
    assert!(matches!(
        read_frame(&mut remote, false).await.unwrap().0.body,
        Body::Control(Control {
            request_id: 3,
            op: Op::Reject {
                device_id: 2,
                generation: 2
            },
        })
    ));
    peer(&mut remote, 4, Op::List).await;
    assert!(matches!(event(&mut events).await, Event::List { .. }));
    session.close();
    task.await.unwrap().unwrap();
}

#[tokio::test]
async fn revoked_offer_cannot_capture_on_late_accept() {
    let (local, mut remote) = duplex(512);
    let lab = Arc::new(Lab::default());
    let (session, mut events, task) = start(local, lab.clone(), lab.clone(), config(true));
    handshake(&mut remote, &mut events).await;
    session
        .send(Command::Share {
            request_id: None,
            export: Export {
                device_id: 1,
                device: device("1-2", 1),
                approval: Approval::default(),
                options: PumpOptions::default(),
            },
        })
        .await
        .unwrap();
    let Body::Control(Control {
        request_id,
        op: Op::Offer(_),
    }) = read_frame(&mut remote, false).await.unwrap().0.body
    else {
        panic!("expected offer");
    };
    session
        .send(Command::Detach {
            device_id: 1,
            generation: 1,
        })
        .await
        .unwrap();
    assert!(matches!(
        event(&mut events).await,
        Event::Detached { device_id: 1, .. }
    ));
    peer(
        &mut remote,
        request_id,
        Op::Accept {
            device_id: 1,
            generation: 1,
        },
    )
    .await;
    peer(&mut remote, 2, Op::List).await;
    assert!(matches!(event(&mut events).await, Event::List { .. }));
    session.close();
    task.await.unwrap().unwrap();
    assert!(lab.captured.lock().unwrap().is_empty());
}

#[tokio::test]
async fn disallowed_snapshots_with_matching_vid_pid_never_attach() {
    for (class, subclass) in [(8, 0), (9, 0), (2, 6), (3, 0)] {
        let mut spoof = snapshot(1);
        let config = &mut spoof.descriptors[1].data;
        config[14] = class;
        config[15] = subclass;
        if class == 3 {
            config[2] += 9;
            config.splice(18..18, [9, 0x21, 0x11, 1, 0, 1, 0x22, 7, 0]);
            deny_snapshot(spoof.clone()).await;
            spoof.descriptors.push(Descriptor {
                kind: 0x22,
                index: 0,
                w_index: 0,
                data: vec![5, 1, 9, 6, 0xa1, 1, 0xc0],
            });
        }
        deny_snapshot(spoof).await;
    }
}

async fn deny_snapshot(spoof: DescriptorSnapshot) {
    let (local, mut remote) = duplex(512);
    let lab = Arc::new(Lab::default());
    let (session, mut events, task) = start(local, lab.clone(), lab.clone(), config(true));
    handshake(&mut remote, &mut events).await;
    peer(
        &mut remote,
        2,
        Op::Offer(Device {
            device_id: 2,
            generation: 1,
            label: "Board".into(),
            vid: 0x303a,
            pid: 1,
            warnings: 0,
        }),
    )
    .await;
    let Event::Offer { request_id, .. } = event(&mut events).await else {
        panic!("expected offer")
    };
    session
        .send(Command::Accept {
            request_id,
            options: PumpOptions::default(),
        })
        .await
        .unwrap();
    let mut stream = lab
        .accept(StreamRole::Data {
            device_id: 2,
            generation: 1,
        })
        .await
        .unwrap();
    let frame = Frame {
        device_id: 2,
        generation: 1,
        body: Body::Snapshot(spoof),
    };
    write_frame(&mut stream, &frame, false, false)
        .await
        .unwrap();
    let Event::Failure { error, .. } = event(&mut events).await else {
        panic!("expected denial")
    };
    assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
    session.close();
    task.await.unwrap().unwrap();
    assert!(lab.attached.lock().unwrap().is_empty());
}

#[tokio::test]
async fn detach_during_import_release_does_not_report_data_eof() {
    let (left, right) = duplex(256);
    let lab = Arc::new(Lab::default());
    let (started, releasing) = oneshot::channel();
    let (finish, resume) = std::sync::mpsc::channel();
    *lab.import_lease.lock().unwrap() = Some(Lease::new(move || {
        started.send(()).unwrap();
        resume.recv_timeout(DEADLINE).map_err(io::Error::other)
    }));
    let (client, mut local, first) = start(left, lab.clone(), lab.clone(), config(true));
    let (server, mut remote, second) = start(right, lab.clone(), lab.clone(), config(false));
    assert!(matches!(event(&mut local).await, Event::Ready { .. }));
    assert!(matches!(event(&mut remote).await, Event::Ready { .. }));
    share(&client, &server, &mut remote, 1).await;
    assert!(matches!(event(&mut local).await, Event::Active { .. }));
    assert!(matches!(event(&mut remote).await, Event::Active { .. }));
    lab.physical.lock().unwrap().take();
    time::timeout(DEADLINE, lab.watching.notified())
        .await
        .unwrap();
    time::timeout(DEADLINE, releasing).await.unwrap().unwrap();
    client
        .send(Command::Detach {
            device_id: 1,
            generation: 1,
        })
        .await
        .unwrap();
    // List follows Detach on the control stream, so cancellation has reached the importer.
    client.send(Command::List).await.unwrap();
    assert!(matches!(event(&mut remote).await, Event::List { .. }));
    finish.send(()).unwrap();
    assert!(matches!(event(&mut remote).await, Event::Detached { .. }));
    client.close();
    let _closed = tokio::try_join!(first, second).unwrap();
}

#[tokio::test]
async fn sticky_watch_includes_slow_unbind_in_its_ten_seconds() {
    let (left, right) = duplex(256);
    let lab = Arc::new(Lab {
        unbind_delay: Duration::from_millis(1600),
        ..Lab::default()
    });
    let (client, mut local, first) = start(left, lab.clone(), lab.clone(), config(true));
    let (server, mut remote, second) = start(right, lab.clone(), lab.clone(), config(false));
    assert!(matches!(event(&mut local).await, Event::Ready { .. }));
    assert!(matches!(event(&mut remote).await, Event::Ready { .. }));
    share(&client, &server, &mut remote, 1).await;
    assert!(matches!(event(&mut local).await, Event::Active { .. }));
    let disconnected = Instant::now();
    lab.physical.lock().unwrap().take();
    time::timeout(DEADLINE, lab.watching.notified())
        .await
        .unwrap();
    // Let both native release threads finish before advancing simulated time.
    time::timeout(DEADLINE, async {
        while lab.releases.load(Ordering::SeqCst) < 2 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    time::pause();
    let Event::Failure { error, .. } = time::timeout(Duration::from_secs(11), local.recv())
        .await
        .unwrap()
        .unwrap()
    else {
        panic!("expected sticky timeout");
    };
    assert_eq!(error.kind(), io::ErrorKind::TimedOut);
    assert!((10..11).contains(&disconnected.elapsed().as_secs()));
    client.close();
    let _closed = tokio::try_join!(first, second).unwrap();
}

#[tokio::test]
async fn lost_control_heartbeat_releases_an_active_export_within_five_seconds() {
    let (local, mut remote) = duplex(512);
    let lab = Arc::new(Lab::default());
    let (session, mut events, task) = start(local, lab.clone(), lab.clone(), config(true));
    handshake(&mut remote, &mut events).await;
    session
        .send(Command::Share {
            request_id: None,
            export: Export {
                device_id: 1,
                device: device("1-2", 1),
                approval: Approval::default(),
                options: PumpOptions::default(),
            },
        })
        .await
        .unwrap();
    let Body::Control(Control {
        request_id,
        op: Op::Offer(_),
    }) = read_frame(&mut remote, false).await.unwrap().0.body
    else {
        panic!("expected offer");
    };
    peer(
        &mut remote,
        request_id,
        Op::Accept {
            device_id: 1,
            generation: 1,
        },
    )
    .await;
    let mut stream = lab
        .accept(StreamRole::Data {
            device_id: 1,
            generation: 1,
        })
        .await
        .unwrap();
    let (mut frame, _) = read_frame(&mut stream, false).await.unwrap();
    assert!(matches!(frame.body, Body::Snapshot(_)));
    frame.body = Body::Pong(0);
    write_frame(&mut stream, &frame, false, false)
        .await
        .unwrap();
    assert!(matches!(event(&mut events).await, Event::Active { .. }));
    let keep_data_alive = async {
        while let Ok((mut ping, _)) = read_frame(&mut stream, false).await {
            let Body::Ping(n) = ping.body else {
                panic!("expected data ping")
            };
            ping.body = Body::Pong(n);
            if write_frame(&mut stream, &ping, false, false).await.is_err() {
                break;
            }
        }
    };
    let (outcome, ()) = time::timeout(Duration::from_secs(5), async {
        tokio::join!(task, keep_data_alive)
    })
    .await
    .unwrap();
    assert_eq!(
        outcome.unwrap().unwrap_err().kind(),
        io::ErrorKind::TimedOut
    );
    assert_eq!(lab.releases.load(Ordering::SeqCst), 1);
}

#[tokio::test(start_paused = true)]
async fn approval_rtt_tracks_the_handshake_and_matching_pongs() {
    let (local, mut remote) = duplex(512);
    let lab = Arc::new(Lab::default());
    let (session, mut events, task) = start(local, lab.clone(), lab, config(true));
    assert!(session.rtt() > Duration::from_millis(25));
    let _hello = read_frame(&mut remote, false).await.unwrap();
    time::advance(Duration::from_millis(1600)).await;
    peer(
        &mut remote,
        1,
        Op::Hello {
            version: 1,
            platform: Platform::Linux,
            export: true,
            import: true,
            lz4: false,
        },
    )
    .await;
    peer(&mut remote, 1, Op::Ack).await;
    assert!(matches!(event(&mut events).await, Event::Ready { .. }));
    assert_eq!(session.rtt(), Duration::from_millis(1600));
    let _ack = read_frame(&mut remote, false).await.unwrap();
    let (mut ping, _) = read_frame(&mut remote, false).await.unwrap();
    let Body::Ping(nonce) = ping.body else {
        panic!("expected ping")
    };
    let sent = Instant::now();
    time::sleep(Duration::from_millis(1500)).await;
    let pong_rtt = sent.elapsed();
    ping.body = Body::Pong(nonce);
    write_frame(&mut remote, &ping, false, false).await.unwrap();
    peer(&mut remote, 2, Op::List).await;
    assert!(matches!(event(&mut events).await, Event::List { .. }));
    assert_eq!(session.rtt(), pong_rtt);
    let error = task.await.unwrap().unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::TimedOut);
    assert!((3000..=3010).contains(&sent.elapsed().as_millis()));
}

#[tokio::test(start_paused = true)]
async fn lost_data_after_snapshot_does_not_restart_the_watchdog_on_attach() {
    let (left, right) = duplex(256);
    let exporter = Arc::new(Lab::default());
    let importer = Arc::new(Lab {
        attach_delay: Duration::from_millis(2400),
        ..Lab::default()
    });
    let (client, mut local, first) = start(left, exporter.clone(), exporter.clone(), config(true));
    let (server, mut remote, second) =
        start(right, importer.clone(), importer.clone(), config(false));
    assert!(matches!(event(&mut local).await, Event::Ready { .. }));
    assert!(matches!(event(&mut remote).await, Event::Ready { .. }));
    share(&client, &server, &mut remote, 1).await;

    let role = StreamRole::Data {
        device_id: 1,
        generation: 1,
    };
    let mut from_exporter = exporter.accept(role).await.unwrap();
    let mut from_importer = importer.open(role).await.unwrap();
    let (frame, _) = read_frame(&mut from_exporter, false).await.unwrap();
    assert!(matches!(frame.body, Body::Snapshot(_)));
    write_frame(&mut from_importer, &frame, false, false)
        .await
        .unwrap();
    let cut = Instant::now();
    // Leave both sockets open and relay only the reverse direction, including Pong(0).
    tokio::select! {
        biased;
        _ = async {
            assert!(matches!(event(&mut local).await, Event::Active { .. }));
            assert!(cut.elapsed() >= importer.attach_delay);
            time::resume(); // Lease release runs on a native thread.
            let Event::Failure { error, .. } = event(&mut local).await else {
                panic!("expected the data watchdog to expire");
            };
            assert_eq!(error.kind(), io::ErrorKind::TimedOut);
            assert!((3000..3500).contains(&cut.elapsed().as_millis()));
            assert_eq!(exporter.releases.load(Ordering::SeqCst), 1);
        } => (),
        result = tokio::io::copy(&mut from_importer, &mut from_exporter) => {
            panic!("reverse data path closed early: {result:?}");
        }
    }
    client.close();
    let _closed = tokio::try_join!(first, second).unwrap();
}

#[tokio::test(start_paused = true)]
async fn slow_snapshot_does_not_consume_local_attach_deadline() {
    let (left, right) = duplex(256);
    let lab = Arc::new(Lab {
        // Model 2.5 s of capture plus 100 ms in transit before snapshot delivery.
        capture_delay: Duration::from_millis(2600),
        attach_delay: Duration::from_millis(500),
        ..Lab::default()
    });
    let (client, mut local, first) = start(left, lab.clone(), lab.clone(), config(true));
    let (server, mut remote, second) = start(right, lab.clone(), lab, config(false));
    assert!(matches!(event(&mut local).await, Event::Ready { .. }));
    assert!(matches!(event(&mut remote).await, Event::Ready { .. }));
    share(&client, &server, &mut remote, 1).await;
    for rx in [&mut local, &mut remote] {
        let next = event(rx).await;
        assert!(
            matches!(next, Event::Active { generation: 1, .. }),
            "{next:?}"
        );
    }
    time::resume();
    client.close();
    let _closed = tokio::try_join!(first, second).unwrap();
}

#[tokio::test(start_paused = true)]
async fn slow_relay_delays_initial_capture_and_allows_sticky_replacement() {
    let (left, right) = duplex(256);
    let lab = Arc::new(Lab {
        connect_delay: Duration::from_secs(4),
        ..Lab::default()
    });
    let (client, mut local, first) = start(left, lab.clone(), lab.clone(), config(true));
    let (server, mut remote, second) = start(right, lab.clone(), lab.clone(), config(false));
    assert!(matches!(event(&mut local).await, Event::Ready { .. }));
    assert!(matches!(event(&mut remote).await, Event::Ready { .. }));
    share(&client, &server, &mut remote, 1).await;
    time::sleep(Duration::from_millis(3200)).await;
    assert!(lab.captured.lock().unwrap().is_empty());
    assert!(matches!(event(&mut local).await, Event::Active { .. }));
    assert!(matches!(event(&mut remote).await, Event::Active { .. }));
    time::resume();
    lab.arrived.lock().unwrap().push(device("1-2", 2));
    lab.physical.lock().unwrap().take();
    for rx in [&mut local, &mut remote] {
        let next = time::timeout(Duration::from_secs(6), rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert!(
            matches!(next, Event::Active { generation: 2, .. }),
            "{next:?}"
        );
    }
    client.close();
    let _closed = tokio::try_join!(first, second).unwrap();
    assert_eq!(lab.releases.load(Ordering::SeqCst), 4);
}
