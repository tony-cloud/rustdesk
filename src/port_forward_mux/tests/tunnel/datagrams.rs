use super::*;
use hbb_common::tokio::{net::UdpSocket, time::timeout};
use std::time::Duration;

async fn socket() -> UdpSocket {
    UdpSocket::bind("127.0.0.1:0").await.unwrap()
}

#[test]
fn mixed_tunnel_keeps_udp_sources_and_tcp_stream_separate() {
    rt().block_on(async {
        timeout(Duration::from_secs(5), async {
            let (ours, theirs) = stream_pair().await;
            let target = socket().await;
            let udp_port = target.local_addr().unwrap().port() as i32;
            let tcp_port = echo_target().await as i32;
            let host = "127.0.0.1";
            let rule = |port, udp| PortForwardTarget {
                host: host.into(),
                port,
                udp,
                ..Default::default()
            };
            fake_server(theirs, |tx| {
                PortForwardMux::with_targets(tx, vec![rule(tcp_port, false), rule(udp_port, true)])
            });
            let tunnel = Tunnel::new();
            let handle = tunnel.set_muxed_udp(ours, None, NoUi::default());
            let (mut app, tcp) = local_pair().await;
            handle.open(host, tcp_port, tcp, b"tcp".to_vec()).unwrap();
            let listener = Arc::new(socket().await);
            let mut mapping = UdpMapping::new();
            let a = socket().await;
            let b = socket().await;
            let mut buf = [0; 32];
            let mut sources = Vec::new();
            for (sender, data) in [(&a, &b""[..]), (&b, &b"b"[..]), (&a, &b"a"[..])] {
                mapping
                    .forward(
                        &handle,
                        &listener,
                        sender.local_addr().unwrap(),
                        host,
                        udp_port,
                        Bytes::copy_from_slice(data),
                        None,
                    )
                    .unwrap();
                let (n, src) = target.recv_from(&mut buf).await.unwrap();
                assert_eq!(&buf[..n], data);
                sources.push(src);
            }
            assert_ne!(sources[0], sources[1]);
            assert_eq!(sources[0], sources[2]);
            target.send_to(b"second", sources[1]).await.unwrap();
            target.send_to(b"", sources[0]).await.unwrap();
            assert_eq!(
                a.recv_from(&mut buf).await.unwrap(),
                (0, listener.local_addr().unwrap())
            );
            let (n, src) = b.recv_from(&mut buf).await.unwrap();
            assert_eq!(src, listener.local_addr().unwrap());
            assert_eq!(&buf[..n], b"second");
            app.read_exact(&mut buf[..3]).await.unwrap();
            assert_eq!(&buf[..3], b"tcp");
        })
        .await
        .expect("mixed tunnel stalled");
    });
}

#[test]
fn udp_waits_for_whole_datagram_credit_and_cancels_a_blocked_send() {
    rt().block_on(async {
        timeout(Duration::from_secs(5), async {
            let (ours, mut peer) = stream_pair().await;
            let tunnel = Tunnel::new();
            let handle = tunnel.set_muxed_udp(ours, None, NoUi::default());
            let listener = Tunnel::new();
            let local = Arc::new(socket().await);
            let app = socket().await;
            let mut mapping = UdpMapping::new();
            let data = Bytes::from(vec![42; MAX_DATAGRAM]);
            for _ in 0..3 {
                mapping.forward(
                    &handle, &local, app.local_addr().unwrap(), "localhost", 53,
                    data.clone(), Some(&listener),
                ).unwrap();
            }
            let id = match recv_frame(&mut peer).await.union {
                Some(port_forward_channel::Union::Open(o)) if o.udp => o.channel_id,
                other => panic!("expected UDP open, got {:?}", other),
            };
            peer.send(&opened_msg(id, true, "", INITIAL_WINDOW)).await.unwrap();
            assert!(matches!(recv_frame(&mut peer).await.union,
                Some(port_forward_channel::Union::Data(d)) if d.channel_id == id && d.data == data));
            // Partial credit lets TCP send a fragment. UDP must keep the whole packet queued.
            peer.send(&window_update_msg(id, MIN_FRAME_CHARGE)).await.unwrap();
            peer.send(&data_msg(id, Bytes::new())).await.unwrap();
            assert!(matches!(recv_frame(&mut peer).await.union,
                Some(port_forward_channel::Union::WindowUpdate(u)) if u.channel_id == id && u.add == MIN_FRAME_CHARGE));
            peer.send(&window_update_msg(id, charge(MAX_DATAGRAM))).await.unwrap();
            assert!(matches!(recv_frame(&mut peer).await.union,
                Some(port_forward_channel::Union::Data(d)) if d.channel_id == id && d.data == data));
            drop(listener);
            assert!(matches!(recv_frame(&mut peer).await.union,
                Some(port_forward_channel::Union::Close(c)) if c.channel_id == id));
        }).await.expect("credit or listener teardown stalled");
    });
}

#[test]
fn a_sender_switches_tunnels_only_when_udp_is_negotiated() {
    rt().block_on(async {
        timeout(Duration::from_secs(5), async {
            let app = socket().await;
            let local = Arc::new(socket().await);
            let mut mapping = UdpMapping::new();
            let mut send = |handle: &Arc<TunnelHandle>, data: &'static [u8]| {
                mapping.forward(
                    handle,
                    &local,
                    app.local_addr().unwrap(),
                    "localhost",
                    53,
                    Bytes::from_static(data),
                    None,
                )
            };
            let (ours, _peer) = stream_pair().await;
            let legacy = Tunnel::new();
            assert!(send(&legacy.set_muxed(ours, None, NoUi::default()), b"tcp").is_err());

            let mut previous = None;
            for data in [&b"first"[..], &b"next"[..]] {
                let (ours, mut peer) = stream_pair().await;
                let tunnel = Tunnel::new();
                let handle = tunnel.set_muxed_udp(ours, None, NoUi::default());
                send(&handle, data).unwrap();
                assert!(matches!(recv_frame(&mut peer).await.union,
                    Some(port_forward_channel::Union::Open(o)) if o.udp));
                assert!(matches!(recv_frame(&mut peer).await.union,
                    Some(port_forward_channel::Union::Data(d)) if d.data.as_ref() == data));
                if let Some((_tunnel, mut old_peer)) = previous {
                    assert!(matches!(
                        recv_frame(&mut old_peer).await.union,
                        Some(port_forward_channel::Union::Close(_))
                    ));
                }
                previous = Some((tunnel, peer));
            }
        })
        .await
        .expect("sender stayed on the previous tunnel");
    });
}
