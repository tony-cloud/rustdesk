use super::*;
use crate::{
    export,
    link::{self, stopped},
    run_importer,
};
use std::future::Future;
use usb_tunnel_platform::{descriptor_facts, Attached, Captured, Lease};
use usb_tunnel_policy::{classify_incoming_with_config, PolicyContext};
use usb_tunnel_proto::{BoxStream, DescriptorSnapshot, StreamRole};

const CONNECT: Duration = Duration::from_secs(10);
const STICKY: Duration = Duration::from_secs(10);
const DRAIN: Duration = Duration::from_millis(600);

pub(super) struct Worker {
    pub backend: Arc<dyn Backend>,
    pub provider: Arc<dyn StreamProvider>,
    pub updates: mpsc::Sender<Notice>,
    pub dialer: bool,
    pub local_platform: Platform,
    pub options: PumpOptions,
    pub cancel: watch::Receiver<bool>,
    pub rtt: watch::Receiver<Duration>,
}

impl Worker {
    async fn bounded<T>(
        &self,
        duration: Duration,
        setup: impl Future<Output = io::Result<T>>,
    ) -> io::Result<T> {
        let mut cancel = self.cancel.clone();
        tokio::select! {
            biased;
            _ = stopped(&mut cancel) => Err(io::Error::new(io::ErrorKind::Interrupted, "USB lease revoked")),
            result = time::timeout(duration, setup) => {
                result.map_err(|_| timeout("USB device setup timed out"))?
            }
        }
    }

    async fn stream(&self) -> io::Result<BoxStream> {
        let role = StreamRole::Data {
            device_id: self.options.device_id,
            generation: self.options.generation,
        };
        if self.dialer {
            self.provider.open(role).await
        } else {
            self.provider.accept(role).await
        }
    }

    async fn send(&self, wan: &mut BoxStream, body: Body) -> io::Result<()> {
        let frame = Frame {
            device_id: self.options.device_id,
            generation: self.options.generation,
            body,
        };
        write_frame(wan, &frame, false, false).await
    }

    async fn read(&self, wan: &mut BoxStream) -> io::Result<Body> {
        let (frame, _) = read_frame(wan, false).await?;
        if frame.device_id != self.options.device_id || frame.generation != self.options.generation
        {
            return Err(invalid("wrong USB snapshot generation"));
        }
        Ok(frame.body)
    }

    async fn pump(&self, pump: impl Future<Output = io::Result<()>>) -> io::Result<()> {
        self.updates
            .try_send(Notice::Active(
                self.options.device_id,
                self.options.generation,
            ))
            .map_err(|_| full())?;
        let mut cancel = self.cancel.clone();
        tokio::pin!(pump);
        tokio::select! {
            result = &mut pump => result,
            _ = stopped(&mut cancel) => {
                time::timeout(DRAIN, pump).await.map_err(|_| timeout("USB local drain timed out"))?
            }
        }
    }

    async fn release(lease: Lease, limit: Duration) -> io::Result<()> {
        time::timeout(limit, lease.release())
            .await
            .map_err(|_| timeout("USB driver restoration overdue"))?
            .map_err(|error| io::Error::other(format!("USB driver restoration failed: {error}")))
    }

    async fn export_generation(
        &self,
        local: BoxStream,
        snapshot: DescriptorSnapshot,
        offer: Device,
        initial: Option<BoxStream>,
    ) -> io::Result<()> {
        let setup = async {
            validate_snapshot(&snapshot, &offer)?;
            if let Some(wan) = initial {
                Ok(wan)
            } else {
                let (grant, accepted) = oneshot::channel();
                self.updates
                    .try_send(Notice::Rebind(offer, grant))
                    .map_err(|_| full())?;
                self.bounded(DEADLINE, async { accepted.await.map_err(|_| closed()) })
                    .await?;
                self.bounded(CONNECT, self.stream()).await
            }
        };
        let wan = setup.await.map_err(export::wan_error)?;
        let (mut link, drive) =
            link::open(wan, self.options.clone(), link::Mode::AttachingExporter);
        tokio::pin!(drive);
        self.bounded(DEADLINE, async {
            // Queue the snapshot first and keep the same watchdog through attachment.
            link.tx.send(Body::Snapshot(snapshot.clone()), false)?;
            tokio::select! {
                result = &mut drive => {
                    result?;
                    Err(closed())
                }
                ack = link.rx.recv() => ack.ok_or_else(closed),
            }
        })
        .await
        .map_err(export::wan_error)?;
        self.pump(async {
            let device = crate::Device::new(&snapshot, &self.options)?;
            export::pump(local, device, link, drive, self.cancel.clone()).await
        })
        .await
    }

    pub(super) async fn export(
        mut self,
        mut device: DeviceInfo,
        mut approval: Approval,
    ) -> io::Result<()> {
        // Relay negotiation may take the full ticket lifetime. Keep the native
        // driver bound until a stream exists. Sticky recapture still runs first.
        let mut initial = Some(self.bounded(CONNECT, self.stream()).await?);
        let mut approved = mask(&approval.warnings);
        if approval.config.allow_unrouted_capture_nic {
            approved |= UNROUTED_CAPTURE_NIC;
        }
        loop {
            approval.context.rtt = *self.rtt.borrow();
            let offer = describe(
                self.options.device_id,
                self.options.generation,
                &device,
                &approval,
            )?;
            if offer.warnings & !approved != 0 || device.port.is_empty() {
                return Err(invalid("USB replacement requires new consent"));
            }
            approved = offer.warnings;
            let Captured {
                stream,
                snapshot,
                lease,
            } = self
                .bounded(DEADLINE, self.backend.capture(&device, &approval))
                .await?;
            let result = self
                .export_generation(stream, snapshot, offer, initial.take())
                .await;
            let deadline = Instant::now() + STICKY;
            // Only the importer drains local completions. Windows unbind can take 1.7s.
            Self::release(lease, RESTORE).await?;
            if *self.cancel.borrow() {
                return Ok(());
            }
            // Only a physical driver disconnect can authorize another capture.
            if !matches!(&result, Err(error) if error.kind() == io::ErrorKind::NotConnected) {
                return result;
            }
            let port = &device.port;
            let arrival = async {
                loop {
                    let candidate = self.backend.wait_for_arrival(port).await?;
                    if candidate.port == *port {
                        return Ok(candidate);
                    }
                    tokio::task::yield_now().await;
                }
            };
            device = self
                .bounded(deadline.saturating_duration_since(Instant::now()), arrival)
                .await?;
            if Instant::now() >= deadline {
                return Err(timeout("USB replacement window expired"));
            }
            self.options.generation = self
                .options
                .generation
                .checked_add(1)
                .ok_or_else(|| invalid("USB generation exhausted"))?;
            approval.config.allow_unrouted_capture_nic = false;
            self.options.streaming_endpoints = None;
        }
    }

    async fn import_generation(&self, device: &Device, mut wan: BoxStream) -> io::Result<()> {
        // Initial capture starts only after the data stream opens. Give local
        // attachment its own deadline once the exporter sends the snapshot.
        let Body::Snapshot(snapshot) = self.bounded(DEADLINE, self.read(&mut wan)).await? else {
            return Err(invalid("expected USB descriptor snapshot"));
        };
        let setup = async {
            validate_snapshot(&snapshot, device)?;
            let context = PolicyContext {
                rtt: *self.rtt.borrow(),
                importer_macos: self.local_platform == Platform::MacOS,
            };
            let policy = if device.generation == 1 {
                self.options.import_policy
            } else {
                Default::default()
            };
            match classify_incoming_with_config(&descriptor_facts(&snapshot)?, &policy, &context) {
                PolicyDecision::Allow => {}
                PolicyDecision::AllowWithWarning(required)
                    if mask(&required) & !device.warnings == 0 => {}
                decision => {
                    return Err(io::Error::new(
                        io::ErrorKind::PermissionDenied,
                        format!("USB snapshot denied by local policy: {decision:?}"),
                    ))
                }
            }
            self.backend.attach_approved(&snapshot, device).await
        };
        let Attached { stream, lease } = self.bounded(DEADLINE, setup).await?;
        let result = async {
            self.bounded(DEADLINE, self.send(&mut wan, Body::Pong(0)))
                .await?;
            #[cfg(windows)]
            if self.backend.uses_ude_relay() {
                return self
                    .pump(crate::run_ude_importer(
                        stream,
                        wan,
                        snapshot,
                        self.options.clone(),
                        self.cancel.clone(),
                    ))
                    .await;
            }
            self.pump(run_importer(
                stream,
                wan,
                snapshot,
                self.options.clone(),
                self.cancel.clone(),
            ))
            .await
        }
        .await;
        Self::release(lease, RESTORE - DRAIN).await?;
        result
    }

    pub(super) async fn import(
        mut self,
        mut device: Device,
        mut next: mpsc::Receiver<(u64, Device)>,
    ) -> io::Result<()> {
        loop {
            let wan = self.bounded(CONNECT, self.stream()).await?;
            let result = self.import_generation(&device, wan).await;
            match result {
                Err(error)
                    if matches!(
                        error.kind(),
                        io::ErrorKind::UnexpectedEof
                            | io::ErrorKind::ConnectionReset
                            | io::ErrorKind::ConnectionAborted
                            | io::ErrorKind::BrokenPipe
                            | io::ErrorKind::NotConnected
                    ) => {}
                _ => return result,
            }
            // Data EOF can precede a replacement offer or detach. Check cancellation
            // first in bounded even when the detach arrived during driver release.
            let replacement = self
                .bounded(STICKY + DEADLINE, async {
                    let (request, candidate) = next.recv().await.ok_or_else(closed)?;
                    self.backend.check_replacement(&candidate)?;
                    let (grant, ready) = oneshot::channel();
                    self.updates
                        .try_send(Notice::Cycle(request, candidate.clone(), grant))
                        .map_err(|_| full())?;
                    ready.await.map_err(|_| closed())?;
                    Ok(candidate)
                })
                .await?;
            if replacement.warnings & MASS_STORAGE != 0 {
                self.options.squelch_composite_msc = Some(false);
            } else if (replacement.vid, replacement.pid) != (device.vid, device.pid) {
                self.options.squelch_composite_msc = None;
            }
            device = replacement;
            self.options.generation = device.generation;
            self.options.streaming_endpoints = None;
        }
    }
}

fn validate_snapshot(snapshot: &DescriptorSnapshot, device: &Device) -> io::Result<()> {
    snapshot.validate()?;
    if snapshot.vid_pid()? != (device.vid, device.pid) {
        return Err(invalid("snapshot does not match the approved USB device"));
    }
    Ok(())
}
