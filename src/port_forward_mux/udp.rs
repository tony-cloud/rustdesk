use super::*;
use hbb_common::tokio::{net::UdpSocket, sync::OwnedSemaphorePermit, time::timeout};
use std::{net::SocketAddr, time::Duration};

pub(super) const IDLE: Duration = Duration::from_secs(60);
pub(super) type Packet = (Bytes, OwnedSemaphorePermit);

impl SendCredit {
    async fn take_datagram(&self, n: usize) {
        let cost = charge(n);
        loop {
            {
                let mut credit = self.credit.lock().unwrap();
                if *credit >= cost {
                    *credit -= cost;
                    return;
                }
            }
            self.notify.notified().await;
        }
    }
}

pub async fn run_udp_target(
    id: i32,
    socket: UdpSocket,
    initial_out: Vec<Bytes>,
    credit: Arc<SendCredit>,
    window: Arc<Mutex<RecvWindow>>,
    inbound: mpsc::UnboundedReceiver<Inbound>,
    sink: FrameSink,
    mut teardown: watch::Receiver<bool>,
) {
    let end = relay(
        id,
        &socket,
        None,
        initial_out,
        credit,
        window,
        inbound,
        &sink,
        async {
            let _ = teardown.wait_for(|down| *down).await;
            RelayEnd::TunnelGone
        },
    )
    .await;
    close_if_needed(id, end, &sink).await;
}

/// A connected target reads its own socket. A shared listener hands each
/// channel only its sender's packets and keeps the source address for replies.
pub(super) async fn relay(
    id: i32,
    socket: &UdpSocket,
    mut local: Option<(SocketAddr, mpsc::Receiver<Packet>)>,
    initial_out: Vec<Bytes>,
    credit: Arc<SendCredit>,
    window: Arc<Mutex<RecvWindow>>,
    mut inbound: mpsc::UnboundedReceiver<Inbound>,
    sink: &FrameSink,
    shutdown: impl std::future::Future<Output = RelayEnd>,
) -> RelayEnd {
    let from = local.as_ref().map(|(addr, _)| *addr);
    let activity = Notify::new();
    let upload = async {
        // Room for oversized IPv6 datagrams so they cannot be truncated into valid frames.
        let mut scratch = if local.is_none() {
            vec![0; MAX_FRAME]
        } else {
            Vec::new()
        };
        loop {
            let data = if let Some((_, rx)) = &mut local {
                match rx.recv().await {
                    Some((data, _permit)) => data,
                    None => return RelayEnd::LocalEof,
                }
            } else {
                match socket.recv(&mut scratch).await {
                    Ok(n) if n <= MAX_DATAGRAM => Bytes::copy_from_slice(&scratch[..n]),
                    Ok(_) => continue,
                    Err(err) => {
                        log::trace!("UDP target receive failed: {}", err);
                        return RelayEnd::LocalEof;
                    }
                }
            };
            credit.take_datagram(data.len()).await;
            if sink.send_ordered(data_msg(id, data)).await.is_err() {
                return RelayEnd::TunnelGone;
            }
            activity.notify_one();
        }
    };
    let download = async {
        let mut pending = initial_out.into_iter();
        loop {
            let data = match pending.next() {
                Some(data) => data,
                None => match inbound.recv().await {
                    Some(Inbound::Data(data)) => data,
                    Some(Inbound::Close) => return RelayEnd::PeerClosed,
                    Some(Inbound::Violation) => return RelayEnd::Violation,
                    None => return RelayEnd::TunnelGone,
                },
            };
            if data.len() > MAX_DATAGRAM {
                return RelayEnd::Violation;
            }
            let sent = match from {
                Some(addr) => socket.send_to(&data, addr).await,
                None => socket.send(&data).await,
            };
            if !matches!(sent, Ok(n) if n == data.len()) {
                log::trace!("UDP send failed: {:?}", sent);
                return RelayEnd::LocalEof;
            }
            // Batching can strand the next datagram below the update threshold.
            let add = charge(data.len());
            window.lock().unwrap().grant(add);
            if sink.send_control(window_update_msg(id, add)).await.is_err() {
                return RelayEnd::TunnelGone;
            }
            activity.notify_one();
        }
    };
    let idle = async { while timeout(IDLE, activity.notified()).await.is_ok() {} };
    tokio::select! {
        biased;
        reason = shutdown => reason,
        _ = idle => RelayEnd::LocalEof,
        result = async {
            tokio::select! {
                reason = download => reason,
                reason = upload => reason,
            }
        } => result,
    }
}

pub(super) async fn close_if_needed(id: i32, end: RelayEnd, sink: &FrameSink) {
    if matches!(end, RelayEnd::LocalEof | RelayEnd::Violation) {
        if let Err(e) = sink.send_ordered(close_msg(id)).await {
            log::trace!("UDP channel {} close not sent: {}", id, e);
        }
    }
}
