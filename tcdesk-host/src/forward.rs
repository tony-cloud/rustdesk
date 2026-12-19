use crate::Settings;
use base::{
    message_proto::{port_forward_channel::Union as Frame, *},
    port_forward::valid_targets,
};
use hbb_common::{
    anyhow::ensure,
    bail,
    bytes::Bytes,
    futures::{stream::FuturesUnordered, StreamExt},
    protobuf::Message as _,
    tcp::FramedStream,
    timeout, ResultType, Stream,
};
use std::{
    collections::HashMap,
    net::{IpAddr, Ipv4Addr, SocketAddr},
    sync::Arc,
    time::Duration,
};
use tokio::{
    io::{self, AsyncReadExt, AsyncWriteExt},
    net::TcpStream,
    sync::{mpsc, oneshot, Semaphore},
};

mod udp;

// INITIAL_WINDOW and MIN_CHARGE are wire constants shared with src/port_forward_mux.rs.
// Keep the initial grant after Opened, returning it in half-window increments.
const INITIAL_WINDOW: usize = 64 * 1024;
const MIN_CHARGE: usize = 64;
const MAX_CREDIT: usize = 256 * 1024;
const CHANNELS: usize = 32;
const READ_SIZE: usize = 16 * 1024;

fn endpoint(host: &str, port: i32) -> Option<SocketAddr> {
    let port = u16::try_from(port).ok()?;
    let ip = match host {
        "" | "localhost" => IpAddr::V4(Ipv4Addr::LOCALHOST),
        _ if host.starts_with('[') && host.ends_with(']') => {
            IpAddr::V6(host[1..host.len() - 1].parse().ok()?)
        }
        _ => host.parse::<IpAddr>().ok()?,
    };
    (ip.is_loopback() && port != 0).then_some(SocketAddr::new(ip, port))
}

fn targets(request: &LoginRequest, settings: &Settings) -> ResultType<Vec<(SocketAddr, bool)>> {
    let pf = request.port_forward();
    ensure!(pf.multiplex, "Multiplexed forwarding required");
    if !pf.targets.is_empty() {
        ensure!(valid_targets(pf), "Invalid port forward targets");
        return pf
            .targets
            .iter()
            .map(|target| {
                let allowed = if target.udp {
                    &settings.forward_udp
                } else {
                    &settings.forward
                };
                match endpoint(&target.host, target.port) {
                    Some(addr) if allowed.contains(&addr) => Ok((addr, target.udp)),
                    _ => bail!("Port forward target not authorized"),
                }
            })
            .collect();
    }
    match endpoint(&pf.host, pf.port) {
        Some(addr) if settings.forward.contains(&addr) => {
            if pf.multi_target {
                Ok(settings.forward.iter().map(|&addr| (addr, false)).collect())
            } else {
                Ok(vec![(addr, false)])
            }
        }
        _ => bail!("Port forward target not authorized"),
    }
}

pub fn validate(request: &LoginRequest, settings: &Settings) -> ResultType<()> {
    targets(request, settings).map(drop)
}

fn message(frame: Frame) -> Message {
    let mut msg = Message::new();
    msg.mut_port_forward_channel().union = Some(frame);
    msg
}

fn opened(id: i32, error: &str) -> Message {
    message(Frame::Opened(PortForwardOpened {
        channel_id: id,
        success: error.is_empty(),
        message: error.into(),
        window: if error.is_empty() {
            INITIAL_WINDOW as u32
        } else {
            0
        },
        ..Default::default()
    }))
}

fn close(id: i32) -> Message {
    message(Frame::Close(PortForwardClose {
        channel_id: id,
        ..Default::default()
    }))
}

struct Flow {
    upload: Semaphore,
    download: Semaphore,
}

struct Channel {
    input: mpsc::Sender<Bytes>,
    flow: Arc<Flow>,
    stop: oneshot::Sender<()>,
}

async fn relay(
    id: i32,
    addr: SocketAddr,
    flow: Arc<Flow>,
    mut input: mpsc::Receiver<Bytes>,
    mut stop: oneshot::Receiver<()>,
    output: mpsc::Sender<Message>,
) -> ResultType<Message> {
    let mut socket = tokio::select! {
        biased;
        _ = &mut stop => return Ok(close(id)),
        result = timeout(3000, TcpStream::connect(addr)) => match result {
            Ok(Ok(socket)) => socket,
            _ => return Ok(opened(id, "Failed to connect to port forward target")),
        }
    };
    tokio::select! {
        biased;
        _ = &mut stop => return Ok(close(id)),
        sent = output.send(opened(id, "")) => sent?,
    }
    let (mut reader, mut writer) = socket.split();
    let upload = async {
        let mut drained = 0;
        while let Some(bytes) = input.recv().await {
            timeout(15_000, writer.write_all(&bytes)).await??;
            drained += bytes.len().max(MIN_CHARGE);
            if drained >= INITIAL_WINDOW / 2 {
                let slot = output.reserve().await?;
                flow.upload.add_permits(drained);
                slot.send(message(Frame::WindowUpdate(PortForwardWindowUpdate {
                    channel_id: id,
                    add: drained as u32,
                    ..Default::default()
                })));
                drained = 0;
            }
        }
        Ok::<(), hbb_common::anyhow::Error>(())
    };
    let download = async {
        let mut buf = vec![0; READ_SIZE];
        loop {
            // No other reader spends this credit. Window updates only increase it.
            let minimum = flow.download.acquire_many(MIN_CHARGE as u32).await?;
            let allowed = READ_SIZE.min(MIN_CHARGE + flow.download.available_permits());
            let n = reader.read(&mut buf[..allowed]).await?;
            if n == 0 {
                return Ok::<(), hbb_common::anyhow::Error>(());
            }
            minimum.forget();
            flow.download.forget_permits(n.saturating_sub(MIN_CHARGE));
            output
                .send(message(Frame::Data(PortForwardData {
                    channel_id: id,
                    data: Bytes::copy_from_slice(&buf[..n]),
                    ..Default::default()
                })))
                .await?;
        }
    };
    tokio::pin!(upload);
    tokio::select! {
        biased;
        signal = &mut stop => {
            // Peer close follows its last data. Drain that data in order unless
            // the peer exceeded its window, in which case stop immediately.
            if signal.is_err() {
                timeout(3000, upload).await??;
            }
            Ok(())
        }
        result = &mut upload => result,
        result = download => result,
    }?;
    Ok(close(id))
}

async fn receive(
    reader: &mut FramedStream,
    allowed: &[(SocketAddr, bool)],
    output: mpsc::Sender<Message>,
) -> ResultType<()> {
    // The futures own their sockets and stop as soon as the tunnel is dropped.
    let mut jobs = FuturesUnordered::new();
    let mut channels: HashMap<i32, Option<Channel>> = HashMap::new();
    loop {
        let bytes = tokio::select! {
            Some((id, result)) = jobs.next(), if !jobs.is_empty() => {
                if channels.remove(&id).flatten().is_some() {
                    let reply = match result {
                        Ok(msg) => msg,
                        Err(error) => {
                            hbb_common::log::trace!("Port forward channel {id} ended: {error}");
                            close(id)
                        }
                    };
                    output.send(reply).await?;
                }
                continue;
            }
            incoming = reader.next_timeout(120_000) => match incoming {
                Some(result) => result?,
                None => return Ok(()),
            }
        };
        if bytes.is_empty() {
            continue;
        }
        let frame = match Message::parse_from_bytes(&bytes)?.union {
            Some(message::Union::PortForwardChannel(ch)) => ch.union,
            Some(message::Union::TestDelay(t)) if t.from_client => {
                let mut msg = Message::new();
                msg.set_test_delay(TestDelay {
                    time: t.time,
                    from_client: true,
                    ..Default::default()
                });
                output.send(msg).await?;
                continue;
            }
            Some(message::Union::Misc(m)) if m.has_close_reason() => return Ok(()),
            _ => continue,
        };
        match frame {
            Some(Frame::Open(o)) => {
                let id = o.channel_id;
                if channels.contains_key(&id) {
                    continue;
                }
                let Some(addr) =
                    endpoint(&o.host, o.port).filter(|&addr| allowed.contains(&(addr, o.udp)))
                else {
                    output
                        .send(opened(id, "Port forward target not authorized"))
                        .await?;
                    continue;
                };
                if channels.len() >= CHANNELS {
                    output
                        .send(opened(id, "Too many port forward channels"))
                        .await?;
                    continue;
                }
                let flow = Arc::new(Flow {
                    upload: Semaphore::new(INITIAL_WINDOW),
                    download: Semaphore::new((o.window as usize).clamp(INITIAL_WINDOW, MAX_CREDIT)),
                });
                let (tx, rx) = mpsc::channel(INITIAL_WINDOW / MIN_CHARGE);
                let (stop, cancelled) = oneshot::channel();
                channels.insert(
                    id,
                    Some(Channel {
                        input: tx,
                        flow: flow.clone(),
                        stop,
                    }),
                );
                let sender = output.clone();
                jobs.push(async move {
                    let result = if o.udp {
                        udp::relay(id, addr, flow, rx, cancelled, sender).await
                    } else {
                        relay(id, addr, flow, rx, cancelled, sender).await
                    };
                    (id, result)
                });
            }
            Some(Frame::Data(data)) => {
                let id = data.channel_id;
                let Some(Some(channel)) = channels.get(&id) else {
                    continue;
                };
                let cost = data.data.len().max(MIN_CHARGE) as u32;
                if let Ok(permit) = channel.flow.upload.try_acquire_many(cost) {
                    permit.forget();
                    if channel.input.try_send(data.data).is_ok() {
                        continue;
                    }
                }
                if let Some(Some(channel)) = channels.insert(id, None) {
                    let _ = channel.stop.send(());
                    output.send(close(id)).await?;
                }
            }
            Some(Frame::WindowUpdate(u)) => {
                if let Some(Some(channel)) = channels.get(&u.channel_id) {
                    let credit = &channel.flow.download;
                    let room = MAX_CREDIT.saturating_sub(credit.available_permits());
                    credit.add_permits(room.min(u.add as usize));
                }
            }
            Some(Frame::Close(c)) => {
                if let Some(channel) = channels.get_mut(&c.channel_id) {
                    *channel = None;
                }
            }
            _ => {}
        }
    }
}

pub async fn run(
    stream: &mut Stream,
    request: &LoginRequest,
    settings: &Settings,
) -> ResultType<()> {
    let allowed = targets(request, settings)?;
    ensure!(stream.is_secured(), "Encrypted forwarding required");
    let Stream::Tcp(reader) = stream else {
        bail!("TCP forwarding requires a framed TCP stream")
    };
    reader.codec_mut().set_max_packet_length(2 * INITIAL_WINDOW);
    // Preserve read-ahead and both cipher counters from login. Concurrent reads
    // keep simultaneous uploads and downloads moving on a congested tunnel.
    let socket = std::mem::replace(&mut reader.get_mut().0, Box::new(io::empty()));
    let (read, write) = io::split(socket);
    reader.get_mut().0 = Box::new(io::join(read, io::sink()));
    let mut writer = FramedStream::from(io::join(io::empty(), write), reader.1);
    writer.2 = reader.2.clone();
    std::mem::swap(writer.write_buffer_mut(), reader.write_buffer_mut());
    let (output, mut queue) = mpsc::channel(CHANNELS);
    let send = async {
        let mut heartbeat = tokio::time::interval(Duration::from_secs(5));
        heartbeat.tick().await;
        loop {
            let msg = tokio::select! {
                Some(msg) = queue.recv() => msg,
                _ = heartbeat.tick() => {
                    let mut ping = Message::new();
                    ping.set_test_delay(TestDelay::new());
                    ping
                }
            };
            timeout(30_000, writer.send(&msg)).await??;
        }
    };
    tokio::select! {
        result = receive(reader, &allowed, output) => result,
        result = send => result,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::settings::test_settings;
    use hbb_common::sodiumoxide::crypto::secretbox;
    use tokio::net::TcpListener;

    #[test]
    fn only_explicit_loopback_mappings_can_log_in() {
        let mut settings = test_settings();
        settings.forward.push("127.0.0.1:8080".parse().unwrap());
        let mut request = LoginRequest::new();
        request.set_port_forward(PortForward {
            host: "localhost".into(),
            port: 8080,
            ..Default::default()
        });
        assert!(validate(&request, &settings).is_err());
        request.mut_port_forward().multiplex = true;
        assert!(validate(&request, &settings).is_ok());
        request.mut_port_forward().multi_target = true;
        for (host, port) in [
            ("localhost", 80),
            ("other.invalid", 8080),
            ("127.0.0.2", 8080),
            ("127.0.0.1", 73616),
        ] {
            request.mut_port_forward().host = host.into();
            request.mut_port_forward().port = port;
            assert!(validate(&request, &settings).is_err());
        }
    }

    #[tokio::test]
    async fn encrypted_channels_share_a_congested_tunnel() {
        exercise_channels(false).await;
    }

    #[tokio::test]
    async fn negotiated_tunnel_shares_only_approved_destinations() {
        exercise_channels(true).await;
    }

    async fn exercise_channels(multi_target: bool) {
        let target = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let second = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let forbidden = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = target.local_addr().unwrap();
        let alternate = second.local_addr().unwrap();
        let denied = if multi_target {
            forbidden.local_addr().unwrap()
        } else {
            alternate
        };
        let mut settings = test_settings();
        settings.forward.extend([addr, alternate]);
        let mut request = LoginRequest::new();
        request.set_port_forward(PortForward {
            host: "127.0.0.1".into(),
            port: addr.port() as i32,
            multiplex: true,
            multi_target,
            ..Default::default()
        });
        let (left, right) = io::duplex(4096);
        let mut host = Stream::Tcp(FramedStream::from(left, addr));
        let mut peer = Stream::Tcp(FramedStream::from(right, addr));
        assert!(run(&mut host, &request, &settings).await.is_err());
        let key = secretbox::gen_key();
        peer.set_key(key.clone());
        host.set_key(key);
        host.send(&opened(0, "")).await.unwrap();
        peer.next().await.unwrap().unwrap();
        let server = async {
            let mut echoes = FuturesUnordered::new();
            for i in 0..CHANNELS {
                let use_second = multi_target && i % 2 == 1;
                let listener = if use_second { &second } else { &target };
                let (socket, _) = listener.accept().await.unwrap();
                echoes.push(async move {
                    let (mut read, mut write) = socket.into_split();
                    let id = read.read_u8().await.unwrap();
                    assert_eq!(multi_target && id % 2 == 1, use_second);
                    write.write_u8(id).await.unwrap();
                    1 + io::copy(&mut read, &mut write).await.unwrap()
                });
            }
            while let Some(count) = echoes.next().await {
                assert_eq!(count, 2 * INITIAL_WINDOW as u64);
            }
        };
        let controller = async move {
            let open = |id, port| {
                message(Frame::Open(PortForwardOpen {
                    channel_id: id,
                    host: "localhost".into(),
                    port,
                    window: MAX_CREDIT as u32,
                    ..Default::default()
                }))
            };
            let send_data = |id| {
                message(Frame::Data(PortForwardData {
                    channel_id: id,
                    data: vec![id as u8; INITIAL_WINDOW].into(),
                    ..Default::default()
                }))
            };
            for id in 0..CHANNELS as i32 {
                if id == 2 {
                    peer.send(&open(-1, denied.port() as i32)).await.unwrap();
                }
                let destination = if multi_target && id % 2 == 1 {
                    alternate
                } else {
                    addr
                };
                peer.send(&open(id, destination.port() as i32))
                    .await
                    .unwrap();
                peer.send(&send_data(id)).await.unwrap();
            }
            let mut received = [0; CHANNELS];
            let mut sent_second = [false; CHANNELS];
            let mut refused = false;
            while received.iter().any(|&n| n != 2 * INITIAL_WINDOW) {
                let bytes = peer.next().await.unwrap().unwrap();
                let msg = Message::parse_from_bytes(&bytes).unwrap();
                if msg.has_test_delay() {
                    peer.send(&msg).await.unwrap();
                    continue;
                }
                match msg.port_forward_channel().union.as_ref().unwrap() {
                    Frame::Opened(o) if o.channel_id == -1 => refused = !o.success,
                    Frame::Opened(o) => assert!(o.success),
                    Frame::WindowUpdate(u) if !sent_second[u.channel_id as usize] => {
                        assert_eq!(u.add as usize, INITIAL_WINDOW);
                        sent_second[u.channel_id as usize] = true;
                        peer.send(&send_data(u.channel_id)).await.unwrap();
                    }
                    Frame::WindowUpdate(_) => {}
                    Frame::Data(d) => {
                        assert!(d.data.iter().all(|&byte| byte == d.channel_id as u8));
                        received[d.channel_id as usize] += d.data.len();
                    }
                    other => panic!("unexpected frame {other:?}"),
                }
            }
            assert!(refused);
        };
        timeout(10_000, async {
            let (result, _, _) =
                tokio::join!(run(&mut host, &request, &settings), server, controller);
            result.unwrap();
        })
        .await
        .unwrap();
    }
}
