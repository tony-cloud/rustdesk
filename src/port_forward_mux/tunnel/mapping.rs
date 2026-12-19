use super::*;
use hbb_common::tokio::{net::UdpSocket, sync::Semaphore, time::timeout};
use std::{net::SocketAddr, sync::Weak};

struct Source {
    tx: mpsc::Sender<udp::Packet>,
    capacity: Arc<Semaphore>,
}

impl Source {
    fn send(&self, data: Bytes) -> ResultType<()> {
        let permit = self
            .capacity
            .clone()
            .try_acquire_many_owned(charge(data.len()))?;
        self.tx.try_send((data, permit))?;
        Ok(())
    }
}

/// One mapping per listener. A new tunnel must never use the old tunnel's queues.
pub struct UdpMapping {
    tunnel: Weak<TunnelHandle>,
    sources: HashMap<SocketAddr, Source>,
    lifetime: watch::Sender<()>,
}

impl UdpMapping {
    pub fn new() -> Self {
        Self {
            tunnel: Weak::new(),
            sources: HashMap::new(),
            lifetime: watch::channel(()).0,
        }
    }

    pub fn forward(
        &mut self,
        handle: &Arc<TunnelHandle>,
        socket: &Arc<UdpSocket>,
        from: SocketAddr,
        host: &str,
        port: i32,
        bytes: Bytes,
        listener: Option<&Tunnel>,
    ) -> ResultType<()> {
        if !handle.supports_udp() {
            hbb_common::bail!("UDP forwarding was not negotiated");
        }
        if bytes.len() > MAX_DATAGRAM {
            hbb_common::bail!("UDP datagram is too large");
        }
        if *handle.teardown.borrow() || handle.sink.is_closed() {
            hbb_common::bail!("port forward tunnel is gone");
        }
        if !self.tunnel.ptr_eq(&Arc::downgrade(handle)) {
            *self = Self::new();
            self.tunnel = Arc::downgrade(handle);
        }
        if let Some(src) = self.sources.get(&from).filter(|src| !src.tx.is_closed()) {
            return src.send(bytes);
        }
        self.sources.retain(|_, src| !src.tx.is_closed());
        if self.sources.len() >= MAX_CHANNELS {
            hbb_common::bail!("too many UDP sources");
        }
        let (tx, rx) = mpsc::channel(64);
        let src = Source {
            tx,
            capacity: Arc::new(Semaphore::new(CHANNEL_WINDOW as usize)),
        };
        src.send(bytes)?;
        let (id, inbound, credit, window) = handle.register_channel()?;
        self.sources.insert(from, src);
        let open = channel_msg(port_forward_channel::Union::Open(PortForwardOpen {
            channel_id: id,
            host: host.to_owned(),
            port,
            window: CHANNEL_WINDOW,
            udp: true,
            ..Default::default()
        }));
        let mut teardown = handle.teardown.subscribe();
        let mut lifetime = self.lifetime.subscribe();
        let mut listener = listener.map(|t| t.lifetime.subscribe());
        let socket = socket.clone();
        let handle = handle.clone();
        tokio::spawn(async move {
            let shutdown = async {
                tokio::select! {
                    biased;
                    _ = teardown.wait_for(|down| *down) => RelayEnd::TunnelGone,
                    _ = lifetime.changed() => RelayEnd::LocalEof,
                    _ = async {
                        match &mut listener {
                            Some(rx) => { let _ = rx.changed().await; }
                            None => std::future::pending().await,
                        }
                    } => RelayEnd::LocalEof,
                }
            };
            tokio::pin!(shutdown);
            let opened = tokio::select! {
                biased;
                _ = &mut shutdown => false,
                result = timeout(udp::IDLE, handle.sink.send_ordered(open)) => matches!(result, Ok(Ok(()))),
            };
            if opened {
                let end = udp::relay(
                    id,
                    &socket,
                    Some((from, rx)),
                    Vec::new(),
                    credit,
                    window,
                    inbound,
                    &handle.sink,
                    shutdown,
                )
                .await;
                drop(socket);
                udp::close_if_needed(id, end, &handle.sink).await;
            }
            handle.channels.lock().unwrap().remove(&id);
        });
        Ok(())
    }
}
