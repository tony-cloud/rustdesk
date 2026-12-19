use super::*;
use base::port_forward::MAX_DATAGRAM;
use tokio::net::UdpSocket;

async fn connect(addr: SocketAddr) -> io::Result<UdpSocket> {
    let local = if addr.is_ipv4() {
        "127.0.0.1:0"
    } else {
        "[::1]:0"
    };
    let socket = UdpSocket::bind(local).await?;
    socket.connect(addr).await?;
    Ok(socket)
}

pub(super) async fn relay(
    id: i32,
    addr: SocketAddr,
    flow: Arc<Flow>,
    mut input: mpsc::Receiver<Bytes>,
    mut stop: oneshot::Receiver<()>,
    output: mpsc::Sender<Message>,
) -> ResultType<Message> {
    let socket = tokio::select! {
        biased;
        _ = &mut stop => return Ok(close(id)),
        result = connect(addr) => match result {
            Ok(socket) => socket,
            Err(_) => return Ok(opened(id, "Failed to connect to UDP target")),
        }
    };
    output.send(opened(id, "")).await?;
    let mut buf = vec![0; MAX_DATAGRAM + 1];
    let mut pending: Option<usize> = None;
    let mut closing = false;
    loop {
        // Keep servicing uploads while waiting for credit for a whole reply.
        let charge = pending.unwrap_or_default().max(MIN_CHARGE);
        tokio::select! {
            signal = &mut stop, if !closing => {
                if signal.is_ok() {
                    break;
                }
                closing = true;
            }
            packet = input.recv() => {
                let Some(packet) = packet else { break };
                ensure!(packet.len() <= MAX_DATAGRAM, "Oversized UDP datagram");
                let n = timeout(15_000, socket.send(&packet)).await??;
                ensure!(n == packet.len(), "Incomplete UDP datagram");
                // Even a small packet can leave too little credit for the next datagram.
                let cost = n.max(MIN_CHARGE);
                let slot = output.reserve().await?;
                flow.upload.add_permits(cost);
                slot.send(message(Frame::WindowUpdate(PortForwardWindowUpdate {
                    channel_id: id,
                    add: cost as u32,
                    ..Default::default()
                })));
            }
            result = socket.recv(&mut buf), if pending.is_none() && !closing => {
                let n = result?;
                ensure!(n <= MAX_DATAGRAM, "Oversized UDP reply");
                pending = Some(n);
            }
            permit = flow.download.acquire_many(charge as u32), if pending.is_some() && !closing => {
                permit?.forget();
                let n = pending.take().unwrap_or_default();
                output.send(message(Frame::Data(PortForwardData {
                    channel_id: id,
                    data: Bytes::copy_from_slice(&buf[..n]),
                    ..Default::default()
                }))).await?;
            }
            _ = tokio::time::sleep(Duration::from_secs(60)) => break,
        }
    }
    Ok(close(id))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{session::next, settings::test_settings};
    use hbb_common::sodiumoxide::crypto::secretbox;
    use tokio::net::TcpListener;

    #[tokio::test]
    async fn mixed_tunnel_preserves_udp_boundaries_and_limits_opens_to_requested_routes() {
        let echo = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let addr = echo.local_addr().unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let tcp = listener.local_addr().unwrap();
        let mut settings = test_settings();
        settings.forward.extend([tcp, addr]);
        let mut request = LoginRequest::new();
        let route = |a: SocketAddr, udp| PortForwardTarget {
            host: a.ip().to_string(),
            port: a.port().into(),
            udp,
            ..Default::default()
        };
        request.set_port_forward(PortForward {
            host: tcp.ip().to_string(),
            port: tcp.port().into(),
            multiplex: true,
            multi_target: true,
            targets: vec![route(tcp, false), route(addr, true)],
            ..Default::default()
        });
        assert!(validate(&request, &settings).is_err());
        let unlisted = "127.0.0.1:1".parse::<SocketAddr>().unwrap();
        settings.forward_udp.extend([addr, unlisted]);
        let (left, right) = io::duplex(4096);
        let mut host = Stream::Tcp(FramedStream::from(left, addr));
        let mut peer = Stream::Tcp(FramedStream::from(right, addr));
        let key = secretbox::gen_key();
        peer.set_key(key.clone());
        host.set_key(key);
        let controller = async move {
            for (id, target, udp) in [(0, unlisted, true), (1, addr, true), (2, tcp, false)] {
                peer.send(&message(Frame::Open(PortForwardOpen {
                    channel_id: id,
                    host: target.ip().to_string(),
                    port: target.port().into(),
                    window: INITIAL_WINDOW as u32,
                    udp,
                    ..Default::default()
                })))
                .await
                .unwrap();
                let response = next(&mut peer).await.unwrap();
                assert!(
                    matches!(&response.port_forward_channel().union, Some(Frame::Opened(o)) if o.success == (id != 0))
                );
            }
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut buf = vec![0; MAX_DATAGRAM + 1];
            let large = if cfg!(target_os = "linux") {
                MAX_DATAGRAM
            } else {
                8192
            };
            for len in [0, large, 17] {
                let packet = Bytes::from(vec![0x5a; len]);
                peer.send(&message(Frame::Data(PortForwardData {
                    channel_id: 1,
                    data: packet.clone(),
                    ..Default::default()
                })))
                .await
                .unwrap();
                let update = next(&mut peer).await.unwrap();
                let cost = len.max(MIN_CHARGE) as u32;
                assert!(
                    matches!(&update.port_forward_channel().union, Some(Frame::WindowUpdate(u)) if u.add == cost)
                );
                let (n, source) = echo.recv_from(&mut buf).await.unwrap();
                assert_eq!(&buf[..n], packet.as_ref());
                echo.send_to(&buf[..n], source).await.unwrap();
                let reply = next(&mut peer).await.unwrap();
                assert!(
                    matches!(&reply.port_forward_channel().union, Some(Frame::Data(d)) if d.data == packet)
                );
                peer.send(&update).await.unwrap();
            }
            stream.write_u8(42).await.unwrap();
            let reply = next(&mut peer).await.unwrap();
            assert!(
                matches!(&reply.port_forward_channel().union, Some(Frame::Data(d)) if d.channel_id == 2 && d.data.as_ref() == [42])
            );
        };
        timeout(5000, async {
            let (result, _) = tokio::join!(run(&mut host, &request, &settings), controller);
            result.unwrap();
        })
        .await
        .unwrap();
    }
}
