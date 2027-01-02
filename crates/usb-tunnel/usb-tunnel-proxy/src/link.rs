use super::{invalid, PumpOptions, MAX_BYTES, MAX_PENDING, WINDOW};
use std::{future::Future, io, sync::Arc, time::Duration};
use tokio::{
    io::{split, AsyncWriteExt},
    sync::{mpsc, watch, OwnedSemaphorePermit, Semaphore},
    time::{interval_at, sleep, sleep_until, timeout, Instant, MissedTickBehavior},
};
use usb_tunnel_proto::{read_frame, write_frame, Body, Frame, TunnelStream, MAX_DATA};

type Outgoing = (Body, bool, OwnedSemaphorePermit);
const DRAIN: Duration = Duration::from_millis(250);

#[derive(Clone)]
pub(super) struct Sender {
    tx: mpsc::Sender<Option<Outgoing>>,
    budget: Arc<Semaphore>,
}

impl Sender {
    pub(super) fn send(&self, body: Body, bulk: bool) -> io::Result<()> {
        let bytes = match &body {
            Body::Urb(urb) => urb.data.len() + urb.iso.len() * 16,
            Body::ReadAhead { data, .. } => data.len(),
            _ => 0,
        };
        let permit = self
            .budget
            .clone()
            .try_acquire_many_owned(bytes as u32)
            .map_err(|_| invalid("USB link write budget exhausted"))?;
        self.tx
            .try_send(Some((body, bulk, permit)))
            .map_err(|_| invalid("USB link write queue unavailable"))
    }

    pub(super) async fn shutdown(
        &self,
        drive: impl Future<Output = io::Result<()>>,
    ) -> io::Result<()> {
        // Queue the shutdown behind every accepted reply, including any frame
        // the writer has already started. Keep driving a full queue for space.
        let close = async {
            self.tx
                .send(None)
                .await
                .map_err(|_| invalid("USB sender stopped"))
        };
        timeout(DRAIN, async {
            tokio::try_join!(drive, close)?;
            Ok(())
        })
        .await?
    }
}

pub(super) async fn stopped(stop: &mut watch::Receiver<bool>) {
    while !*stop.borrow_and_update() {
        if stop.changed().await.is_err() {
            break;
        }
    }
}

async fn heartbeat(out: Sender, mut pongs: mpsc::Receiver<u64>) -> io::Result<()> {
    let second = Duration::from_secs(1);
    let mut tick = interval_at(Instant::now() + second, second);
    tick.set_missed_tick_behavior(MissedTickBehavior::Skip);
    let mut deadline = Instant::now() + 3 * second;
    let (mut sent, mut received) = (0u64, 0u64);
    let mut since = [Instant::now(); 3];
    loop {
        tokio::select! {
            _ = sleep_until(deadline) => {
                return Err(io::Error::new(io::ErrorKind::TimedOut, "USB data heartbeat lost"));
            }
            _ = tick.tick() => {
                sent += 1;
                since[sent as usize % 3] = Instant::now();
                out.send(Body::Ping(sent), false)?;
            }
            Some(nonce) = pongs.recv() => {
                if nonce <= received || nonce > sent || sent - nonce >= 3
                    || since[nonce as usize % 3].elapsed() >= 3 * second
                {
                    return Err(invalid("unexpected USB data pong"));
                }
                received = nonce;
                deadline = since[nonce as usize % 3] + 3 * second;
            }
        }
    }
}

pub(super) struct Link {
    pub tx: Sender,
    pub rx: mpsc::Receiver<(Body, bool)>,
}

pub(super) enum Mode {
    Importer,
    Exporter,
    AttachingExporter,
}

pub(super) fn open_importer<W: TunnelStream>(
    wan: W,
    options: PumpOptions,
) -> (Link, impl Future<Output = io::Result<()>>) {
    open(wan, options, Mode::Importer)
}

pub(super) fn open<W: TunnelStream>(
    wan: W,
    options: PumpOptions,
    mode: Mode,
) -> (Link, impl Future<Output = io::Result<()>>) {
    let drain_replies = matches!(mode, Mode::Importer);
    let mut awaiting_ack = matches!(mode, Mode::AttachingExporter);
    let (mut reader, mut writer) = split(wan);
    let (tx, mut writes) = mpsc::channel(15 * WINDOW + 2 * MAX_PENDING + 16);
    let out = Sender {
        tx,
        budget: Arc::new(Semaphore::new(MAX_BYTES + MAX_DATA)),
    };
    let (incoming, rx) = mpsc::channel(1);
    let (pong_tx, pong_rx) = mpsc::channel(4);
    let tx = out.clone();
    let drive = async move {
        // The importer must consume the one queued reply before EOF or a
        // concurrent writer failure can trigger cancellation of its waiter.
        let wait_for_delivery = || async {
            if drain_replies && incoming.reserve().await.is_err() {
                return Err(invalid("USB receiver stopped"));
            }
            Ok(())
        };
        let read = async {
            loop {
                let (frame, compressed) =
                    read_frame(&mut reader, options.compression && !awaiting_ack).await?;
                if frame.device_id != options.device_id || frame.generation != options.generation {
                    return Err(invalid("wrong USB data stream or generation"));
                }
                if awaiting_ack {
                    // Pong(0) confirms attachment and must not refresh the heartbeat.
                    if frame.body != Body::Pong(0) {
                        return Err(invalid("USB attach was not acknowledged"));
                    }
                    awaiting_ack = false;
                    incoming
                        .send((frame.body, compressed))
                        .await
                        .map_err(|_| invalid("USB receiver stopped"))?;
                    continue;
                }
                match frame.body {
                    Body::Ping(n) => out.send(Body::Pong(n), false)?,
                    Body::Pong(n) => pong_tx
                        .send(n)
                        .await
                        .map_err(|_| invalid("USB heartbeat stopped"))?,
                    body => {
                        incoming
                            .send((body, compressed))
                            .await
                            .map_err(|_| invalid("USB receiver stopped"))?;
                        wait_for_delivery().await?;
                    }
                }
            }
        };
        let write = async {
            while let Some(message) = writes.recv().await {
                let Some((body, bulk, _permit)) = message else {
                    return writer.shutdown().await;
                };
                let frame = Frame {
                    device_id: options.device_id,
                    generation: options.generation,
                    body,
                };
                write_frame(&mut writer, &frame, options.compression, bulk).await?;
            }
            Err(invalid("USB sender stopped"))
        };
        let heartbeat = heartbeat(out.clone(), pong_rx);
        let result = if drain_replies {
            tokio::pin!(read, heartbeat);
            tokio::select! {
                result = &mut heartbeat => result,
                result = &mut read => result,
                result = write => {
                    // A failed credit write can race several buffered replies.
                    // Finish reading them without retrying the write or replacing its error.
                    tokio::select! {
                        biased;
                        _ = sleep(DRAIN) => (),
                        _ = heartbeat => (),
                        _ = read => (),
                    }
                    result
                }
            }
        } else {
            tokio::select! {
                result = read => result,
                result = write => result,
                result = heartbeat => result,
            }
        };
        wait_for_delivery().await?;
        result
    };
    (Link { tx, rx }, drive)
}
