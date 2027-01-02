//! One authenticated control connection and its approved device streams.
//! The caller must bind the stream provider and local approvals to the same
//! authenticated user session. Dropping either local channel revokes all leases.
use crate::PumpOptions;
use std::{
    collections::{HashMap, HashSet},
    io,
    sync::Arc,
    time::Duration,
};
use tokio::{
    sync::{mpsc, oneshot, watch},
    task::{JoinHandle, JoinSet},
    time::{self, Instant},
};
use usb_tunnel_platform::{Approval, Backend, DeviceInfo};
use usb_tunnel_policy::{classify, PolicyDecision, WarningKind};
use usb_tunnel_proto::{
    read_frame, write_frame, Body, Control, Device, Frame, Op, Platform, StreamProvider,
    TunnelStream,
};

mod device;
#[cfg(test)]
mod tests;

const HEARTBEAT: Duration = Duration::from_secs(1);
const DEADLINE: Duration = Duration::from_secs(3);
const RESTORE: Duration = Duration::from_secs(2);
const MAX_PENDING: usize = 64;
const MAX_DEVICES: usize = 32;
const MAX_IDS: usize = 4096;

pub const MASS_STORAGE: u32 = 1;
pub const BLUETOOTH: u32 = 2;
pub const ISOCHRONOUS: u32 = 4;
/// Generation-one capture NIC approved by the dialer on Share or Accept.
pub const UNROUTED_CAPTURE_NIC: u32 = 8;
const STANDARD_WARNINGS: u32 = MASS_STORAGE | BLUETOOTH | ISOCHRONOUS;

#[derive(Clone, Copy, Debug)]
pub struct SessionConfig {
    pub dialer: bool,
    pub platform: Platform,
    pub export: bool,
    pub import: bool,
    pub lz4: bool,
}

pub struct Export {
    /// Use a fresh odd number on the dialer, a fresh even number on the listener.
    pub device_id: u64,
    pub device: DeviceInfo,
    pub approval: Approval,
    pub options: PumpOptions,
}

pub enum Command {
    List,
    /// Only disclose devices the local user has elected to expose.
    Devices {
        request_id: u64,
        devices: Vec<Device>,
    },
    Request {
        device_id: u64,
        generation: u32,
    },
    /// None initiates a local offer. Some answers a matching peer request.
    Share {
        request_id: Option<u64>,
        export: Export,
    },
    Accept {
        request_id: u64,
        options: PumpOptions,
    },
    Reject {
        request_id: u64,
    },
    Detach {
        device_id: u64,
        generation: u32,
    },
}

#[derive(Debug)]
pub enum Event {
    Ready {
        platform: Platform,
        export: bool,
        import: bool,
        lz4: bool,
    },
    List {
        request_id: u64,
    },
    Devices(Vec<Device>),
    Request {
        request_id: u64,
        device: Device,
    },
    Offer {
        request_id: u64,
        device: Device,
        squelch: Option<bool>,
    },
    Active {
        device_id: u64,
        generation: u32,
        device: Device,
    },
    Detached {
        device_id: u64,
        generation: u32,
    },
    Failure {
        device_id: Option<u64>,
        error: io::Error,
    },
}

#[derive(Clone)]
pub struct Session {
    commands: mpsc::Sender<Command>,
    close: watch::Sender<bool>,
    rtt: watch::Receiver<Duration>,
}

impl Session {
    /// The latest control round trip, or the heartbeat deadline before negotiation.
    pub fn rtt(&self) -> Duration {
        *self.rtt.borrow()
    }

    pub async fn send(&self, command: Command) -> io::Result<()> {
        self.commands.send(command).await.map_err(|_| closed())
    }

    pub fn close(&self) {
        self.close.send_replace(true);
    }
}

pub fn start(
    control: impl TunnelStream,
    provider: Arc<dyn StreamProvider>,
    backend: Arc<dyn Backend>,
    config: SessionConfig,
) -> (Session, mpsc::Receiver<Event>, JoinHandle<io::Result<()>>) {
    start_with_warnings(control, provider, backend, config, STANDARD_WARNINGS)
}

/// Use only when local policy permits idle capture NICs and the authenticated
/// parent confirmed both peers support bit 8. Hello does not negotiate it.
/// The dialer must approve each NIC on Share or Accept. The listener may use
/// a preconfigured export approval and default import options.
pub fn start_with_unrouted_capture_nic_support(
    control: impl TunnelStream,
    provider: Arc<dyn StreamProvider>,
    backend: Arc<dyn Backend>,
    config: SessionConfig,
) -> (Session, mpsc::Receiver<Event>, JoinHandle<io::Result<()>>) {
    start_with_warnings(
        control,
        provider,
        backend,
        config,
        STANDARD_WARNINGS | UNROUTED_CAPTURE_NIC,
    )
}

fn start_with_warnings(
    control: impl TunnelStream,
    provider: Arc<dyn StreamProvider>,
    backend: Arc<dyn Backend>,
    config: SessionConfig,
    supported_warnings: u32,
) -> (Session, mpsc::Receiver<Event>, JoinHandle<io::Result<()>>) {
    let (commands, requests) = mpsc::channel(MAX_PENDING);
    let (events, listener) = mpsc::channel(MAX_PENDING);
    let (close, stop) = watch::channel(false);
    let (measurements, rtt) = watch::channel(DEADLINE);
    let task = tokio::spawn(async move {
        let (mut reader, mut writer) = tokio::io::split(control);
        let (in_tx, incoming) = mpsc::channel(MAX_PENDING);
        let (outgoing, mut out_rx) = mpsc::channel(MAX_PENDING);
        let (updates, devices) = mpsc::channel(MAX_PENDING);
        let mut actor = Actor {
            config,
            supported_warnings,
            provider,
            backend,
            events,
            outgoing,
            updates,
            remote: None,
            ready: false,
            next_id: 1,
            last_received: 0,
            incoming: HashMap::new(),
            pending: HashMap::new(),
            advertised: HashMap::new(),
            listed: HashMap::new(),
            live: HashMap::new(),
            used: HashSet::new(),
            tasks: JoinSet::new(),
            rtt: measurements,
        };
        // Each I/O future owns its current frame until the entire session ends.
        let read = async {
            loop {
                let (frame, _) = read_frame(&mut reader, false).await?;
                if frame.device_id != 0 || frame.generation != 0 {
                    return Err(invalid("device traffic on control stream"));
                }
                in_tx.send(frame.body).await.map_err(|_| closed())?;
            }
        };
        let write = async {
            while let Some(frame) = out_rx.recv().await {
                write_frame(&mut writer, &frame, false, false).await?;
            }
            Err(closed())
        };
        let result = tokio::select! {
            result = read => result,
            result = write => result,
            result = actor.run(incoming, requests, devices, stop) => result,
        };
        // Close transport before waiting for local drivers, even on a blocked write.
        drop((reader, writer));
        actor.shutdown().await?;
        result
    });
    (
        Session {
            commands,
            close,
            rtt,
        },
        listener,
        task,
    )
}

fn invalid(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

fn closed() -> io::Error {
    io::Error::new(io::ErrorKind::ConnectionAborted, "USB session closed")
}

fn timeout(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::TimedOut, message)
}

fn full() -> io::Error {
    io::Error::new(
        io::ErrorKind::WouldBlock,
        "USB session queue full or closed",
    )
}

fn mask(warnings: &[WarningKind]) -> u32 {
    warnings.iter().fold(0, |bits, warning| {
        bits | match warning {
            WarningKind::MassStorage => MASS_STORAGE,
            WarningKind::Bluetooth => BLUETOOTH,
            WarningKind::Isochronous => ISOCHRONOUS,
        }
    })
}

fn describe(
    id: u64,
    generation: u32,
    device: &DeviceInfo,
    approval: &Approval,
) -> io::Result<Device> {
    approval.check(device)?;
    let mut warnings = match classify(&device.facts, &approval.config, &approval.context) {
        PolicyDecision::Allow => 0,
        PolicyDecision::AllowWithWarning(current) => mask(&current),
        _ => {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "USB policy denied capture",
            ))
        }
    };
    if device.facts.network.is_nic {
        warnings |= UNROUTED_CAPTURE_NIC;
    }
    Ok(Device {
        device_id: id,
        generation,
        label: device.label.clone(),
        vid: device.facts.vid,
        pid: device.facts.pid,
        warnings,
    })
}

enum Awaiting {
    Hello(Instant),
    List,
    Request(Device),
    Offer(Export, Instant),
    Revoked(u64),
    Rebind(Device, oneshot::Sender<()>),
    Detach,
}

struct Live {
    device: Device,
    stop: watch::Sender<bool>,
    replacements: Option<mpsc::Sender<(u64, Device)>>,
    announced: u32,
    port: Option<String>,
}

enum Notice {
    Cycle(u64, Device, oneshot::Sender<()>),
    Active(u64, u32),
    Rebind(Device, oneshot::Sender<()>),
}

struct Actor {
    config: SessionConfig,
    supported_warnings: u32,
    provider: Arc<dyn StreamProvider>,
    backend: Arc<dyn Backend>,
    events: mpsc::Sender<Event>,
    outgoing: mpsc::Sender<Frame>,
    updates: mpsc::Sender<Notice>,
    remote: Option<Platform>,
    ready: bool,
    next_id: u64,
    last_received: u64,
    incoming: HashMap<u64, Op>,
    pending: HashMap<u64, Awaiting>,
    advertised: HashMap<u64, Device>,
    listed: HashMap<u64, Device>,
    live: HashMap<u64, Live>,
    used: HashSet<u64>,
    tasks: JoinSet<(u64, io::Result<()>)>,
    rtt: watch::Sender<Duration>,
}

impl Actor {
    fn event(&self, event: Event) -> io::Result<()> {
        self.events.try_send(event).map_err(|_| full())
    }

    fn send(&self, body: Body) -> io::Result<()> {
        self.outgoing
            .try_send(Frame {
                device_id: 0,
                generation: 0,
                body,
            })
            .map_err(|_| full())
    }

    fn reply(&self, request_id: u64, op: Op) -> io::Result<()> {
        self.send(Body::Control(Control { request_id, op }))
    }

    fn request(&mut self, op: Op, pending: Awaiting) -> io::Result<()> {
        if self.pending.len() >= MAX_PENDING {
            return Err(full());
        }
        let id = self.next_id;
        self.next_id = id.checked_add(1).ok_or_else(full)?;
        self.reply(id, op)?;
        self.pending.insert(id, pending);
        Ok(())
    }

    fn local(&self, id: u64) -> bool {
        (id & 1 == 1) == self.config.dialer
    }

    fn reserve(&mut self, device: &Device, local: bool) -> io::Result<()> {
        if self.used.len() >= MAX_IDS
            || self.live.len() >= MAX_DEVICES
            || device.device_id == 0
            || self.local(device.device_id) != local
            || device.generation != 1
            || device.warnings & !self.supported_warnings != 0
            || !self.used.insert(device.device_id)
        {
            return Err(invalid("invalid or reused device offer"));
        }
        Ok(())
    }

    async fn run(
        &mut self,
        mut frames: mpsc::Receiver<Body>,
        mut commands: mpsc::Receiver<Command>,
        mut notices: mpsc::Receiver<Notice>,
        mut stop: watch::Receiver<bool>,
    ) -> io::Result<()> {
        let mut last = Instant::now();
        let mut tick = time::interval_at(last + HEARTBEAT, HEARTBEAT);
        tick.set_missed_tick_behavior(time::MissedTickBehavior::Skip);
        let mut nonce = 0u64;
        let mut sent = HashMap::new();
        self.request(
            Op::Hello {
                version: 1,
                platform: self.config.platform,
                export: self.config.export,
                import: self.config.import,
                lz4: self.config.lz4,
            },
            Awaiting::Hello(last),
        )?;
        loop {
            if *stop.borrow() || self.events.is_closed() {
                return Ok(());
            }
            let deadline = last + DEADLINE;
            tokio::select! {
                _ = stop.changed() => return Ok(()),
                _ = self.events.closed() => return Ok(()),
                _ = time::sleep_until(deadline) => return Err(timeout("USB heartbeat lost")),
                _ = tick.tick(), if self.ready => {
                    let expired: Vec<_> = self.pending.values().filter_map(|pending| match pending {
                        Awaiting::Offer(export, until) if *until <= Instant::now() => Some(export.device_id),
                        _ => None,
                    }).collect();
                    for device_id in expired {
                        self.command(Command::Detach { device_id, generation: 1 })?;
                    }
                    nonce = nonce.checked_add(1).ok_or_else(full)?;
                    let now = Instant::now();
                    sent.retain(|_, when| now.duration_since(*when) < DEADLINE);
                    sent.insert(nonce, now);
                    self.send(Body::Ping(nonce))?;
                }
                frame = frames.recv() => match frame.ok_or_else(closed)? {
                    Body::Ping(id) if self.ready => self.send(Body::Pong(id))?,
                    Body::Pong(id) if self.ready => {
                        let start = sent.remove(&id).filter(|start| start.elapsed() < DEADLINE)
                            .ok_or_else(|| invalid("expired or unexpected pong"))?;
                        last = start;
                        self.rtt.send_replace(start.elapsed());
                        sent.retain(|&key, _| key > id);
                    }
                    Body::Control(control) if !self.ready => {
                        let now = Instant::now();
                        if now >= deadline {
                            return Err(timeout("USB heartbeat lost"));
                        }
                        self.control(control)?;
                        if self.ready {
                            // Pings start only after the handshake, so give the first pong a full deadline.
                            last = now;
                        }
                    }
                    Body::Control(control) => self.control(control)?,
                    _ => return Err(invalid("unexpected control frame")),
                },
                command = commands.recv(), if self.ready => {
                    let Some(command) = command else { return Ok(()); };
                    let device_id = match &command {
                        Command::Share { export, .. } => Some(export.device_id),
                        Command::Request { device_id, .. } | Command::Detach { device_id, .. } => Some(*device_id),
                        Command::Accept { request_id, .. } | Command::Reject { request_id } => {
                            match self.incoming.get(request_id) {
                                Some(Op::Offer(device)) => Some(device.device_id),
                                Some(Op::Request { device_id, .. }) => Some(*device_id),
                                _ => None,
                            }
                        }
                        _ => None,
                    };
                    if let Err(error) = self.command(command) {
                        if error.kind() == io::ErrorKind::WouldBlock {
                            return Err(error);
                        }
                        self.event(Event::Failure { device_id, error })?;
                    }
                }
                next = notices.recv() => self.notice(next.ok_or_else(closed)?)?,
                result = self.tasks.join_next(), if !self.tasks.is_empty() => {
                    let (id, result) = result.ok_or_else(closed)?.map_err(io::Error::other)?;
                    let live = self.live.remove(&id).ok_or_else(closed)?;
                    let generation = live.device.generation;
                    if !*live.stop.borrow() {
                        self.request(Op::Detach { device_id: id, generation }, Awaiting::Detach)?;
                    }
                    if let Err(error) = result {
                        if !*live.stop.borrow() || error.kind() != io::ErrorKind::Interrupted {
                            self.event(Event::Failure { device_id: Some(id), error })?;
                        }
                    }
                    self.event(Event::Detached { device_id: id, generation })?;
                }
            }
        }
    }

    async fn shutdown(&mut self) -> io::Result<()> {
        for device in self.live.values() {
            device.stop.send_replace(true);
        }
        let drain = async {
            let mut failure = None;
            while let Some(task) = self.tasks.join_next().await {
                match task {
                    Ok((_, Ok(()))) => {}
                    Ok((_, Err(error))) if error.kind() == io::ErrorKind::Interrupted => {}
                    Ok((_, Err(error))) => failure = Some(error),
                    Err(error) => failure = Some(io::Error::other(error)),
                }
            }
            failure.map_or(Ok(()), Err)
        };
        time::timeout(RESTORE, drain)
            .await
            .map_err(|_| timeout("USB driver restoration overdue"))?
    }

    fn command(&mut self, command: Command) -> io::Result<()> {
        match command {
            Command::List if self.config.import => self.request(Op::List, Awaiting::List),
            Command::Devices {
                request_id,
                mut devices,
            } if matches!(self.incoming.get(&request_id), Some(Op::List)) => {
                if self.supported_warnings & UNROUTED_CAPTURE_NIC == 0 {
                    devices.retain(|d| d.warnings & UNROUTED_CAPTURE_NIC == 0);
                }
                self.advertised = self.catalogue(&devices, true)?;
                self.incoming.remove(&request_id);
                self.reply(request_id, Op::Devices(devices))
            }
            Command::Request {
                device_id,
                generation,
            } if self.config.import => {
                let device = self
                    .listed
                    .get(&device_id)
                    .filter(|d| d.generation == generation && !self.used.contains(&device_id))
                    .ok_or_else(|| invalid("unlisted device"))?
                    .clone();
                self.request(
                    Op::Request {
                        device_id,
                        generation,
                    },
                    Awaiting::Request(device),
                )
            }
            Command::Share {
                request_id,
                mut export,
            } if self.config.export => {
                let approval = &mut export.approval;
                approval.context.importer_macos = self.remote == Some(Platform::MacOS);
                approval.context.rtt = *self.rtt.borrow();
                // Reinspection can discover a NIC after an ordinary offer.
                approval.config.allow_unrouted_capture_nic &= export.device.facts.network.is_nic;
                let device = describe(export.device_id, 1, &export.device, approval)?;
                if device.warnings & !self.supported_warnings != 0 {
                    return self.failure(
                        Some(device.device_id),
                        "USB capture NIC support was not negotiated",
                    );
                }
                if export.options.squelch_composite_msc.is_some() && device.warnings != 0 {
                    return Err(invalid("storage override requires a warning-free offer"));
                }
                if let Some(id) = request_id {
                    if !matches!(self.incoming.get(&id), Some(Op::Request { device_id, generation: 1 })
                        if *device_id == device.device_id && self.advertised.get(device_id) == Some(&device))
                    {
                        return Err(invalid("stale USB request"));
                    }
                }
                if self.live.values().any(|d| d.port.as_ref() == Some(&export.device.port))
                    || self.pending.values().any(|p| matches!(p, Awaiting::Offer(e, _) if e.device.port == export.device.port))
                {
                    return Err(invalid("USB port is already reserved"));
                }
                approval
                    .warnings
                    .retain(|warning| mask(&[*warning]) & device.warnings != 0);
                self.reserve(&device, true)?;
                if let Some(id) = request_id {
                    self.incoming.remove(&id);
                    self.reply(id, Op::Ack)?;
                }
                let op = match export.options.squelch_composite_msc {
                    Some(squelch) => Op::OfferWithSquelch { device, squelch },
                    None => Op::Offer(device),
                };
                self.request(
                    op,
                    Awaiting::Offer(export, Instant::now() + Duration::from_secs(60)),
                )
            }
            Command::Accept {
                request_id,
                mut options,
            } => {
                let Some(Op::Offer(device)) = self.incoming.get(&request_id).cloned() else {
                    return Err(invalid("no matching USB offer"));
                };
                let id = device.device_id;
                let generation = device.generation;
                let nic = device.warnings & UNROUTED_CAPTURE_NIC != 0;
                if nic && self.config.dialer && !options.import_policy.allow_unrouted_capture_nic {
                    self.command(Command::Reject { request_id })?;
                    return self.failure(Some(id), "USB capture NIC requires client approval");
                }
                options.import_policy.allow_unrouted_capture_nic = nic;
                self.start_import(device, options)?;
                self.incoming.remove(&request_id);
                self.reply(
                    request_id,
                    Op::Accept {
                        device_id: id,
                        generation,
                    },
                )
            }
            Command::Reject { request_id } => {
                let reply = match self.incoming.remove(&request_id) {
                    Some(Op::Offer(d)) => Op::Reject {
                        device_id: d.device_id,
                        generation: d.generation,
                    },
                    Some(_) => Op::Error {
                        code: 1,
                        message: "Declined".into(),
                    },
                    None => return Err(invalid("no matching USB request")),
                };
                self.reply(request_id, reply)
            }
            Command::Detach {
                device_id,
                generation,
            } => {
                if generation == 1 && self.revoke(device_id)? {
                    return self.request(
                        Op::Detach {
                            device_id,
                            generation,
                        },
                        Awaiting::Detach,
                    );
                }
                let live = self
                    .live
                    .get(&device_id)
                    .filter(|d| d.announced == generation || d.device.generation == generation)
                    .ok_or_else(|| invalid("inactive USB device"))?;
                let generation = live.device.generation;
                if !live.stop.send_replace(true) {
                    self.request(
                        Op::Detach {
                            device_id,
                            generation,
                        },
                        Awaiting::Detach,
                    )?;
                }
                Ok(())
            }
            _ => Err(invalid("unsupported USB command")),
        }
    }

    fn revoke(&mut self, device_id: u64) -> io::Result<bool> {
        if let Some(pending) = self
            .pending
            .values_mut()
            .find(|p| matches!(p, Awaiting::Offer(export, _) if export.device_id == device_id))
        {
            // Discard every capability to capture, while still consuming one racing reply.
            *pending = Awaiting::Revoked(device_id);
        } else if let Some(id) = self.incoming.iter().find_map(|(id, op)| match op {
            Op::Offer(device) if device.device_id == device_id => Some(*id),
            _ => None,
        }) {
            self.command(Command::Reject { request_id: id })?;
        } else {
            return Ok(false);
        }
        self.event(Event::Detached {
            device_id,
            generation: 1,
        })?;
        Ok(true)
    }

    fn catalogue(&self, devices: &[Device], local: bool) -> io::Result<HashMap<u64, Device>> {
        let mut entries = HashMap::new();
        for device in devices {
            if device.device_id == 0
                || self.local(device.device_id) != local
                || device.generation != 1
                || device.warnings & !self.supported_warnings != 0
                || entries.insert(device.device_id, device.clone()).is_some()
            {
                return Err(invalid("invalid device list"));
            }
        }
        Ok(entries)
    }

    fn control(&mut self, Control { request_id: id, op }: Control) -> io::Result<()> {
        let (op, squelch) = match op {
            Op::OfferWithSquelch { device, squelch } => {
                if device.generation != 1 || device.warnings != 0 {
                    return Err(invalid("invalid USB storage override"));
                }
                (Op::Offer(device), Some(squelch))
            }
            op => (op, None),
        };
        match op {
            Op::Hello { .. } | Op::List | Op::Offer(_) | Op::Request { .. } | Op::Detach { .. } => {
                if id <= self.last_received {
                    return Err(invalid("replayed USB request"));
                }
                self.last_received = id;
            }
            response => return self.response(id, response),
        }
        if let Op::Hello {
            version: 1,
            platform,
            export,
            import,
            lz4,
        } = op
        {
            if self.remote.replace(platform).is_some() {
                return Err(invalid("duplicate USB handshake"));
            }
            self.config.export &= import;
            self.config.import &= export;
            self.config.lz4 &= lz4;
            return self.reply(id, Op::Ack);
        }
        if !self.ready || self.incoming.len() >= MAX_PENDING {
            return Err(invalid("unexpected USB control request"));
        }
        let event = match &op {
            Op::List if self.config.export => Event::List { request_id: id },
            Op::Request {
                device_id,
                generation,
            } if self.config.export => {
                let Some(device) = self
                    .advertised
                    .get(device_id)
                    .filter(|d| d.generation == *generation && !self.used.contains(device_id))
                else {
                    return self.reply(
                        id,
                        Op::Error {
                            code: 2,
                            message: "Device unavailable".into(),
                        },
                    );
                };
                Event::Request {
                    request_id: id,
                    device: device.clone(),
                }
            }
            Op::Offer(device) if self.config.import => {
                let reject = Op::Reject {
                    device_id: device.device_id,
                    generation: device.generation,
                };
                if let Some(live) = self.live.get(&device.device_id) {
                    let sender = live
                        .replacements
                        .as_ref()
                        .ok_or_else(|| invalid("wrong exporter"))?;
                    if live.device.generation.checked_add(1) != Some(device.generation)
                        || device.warnings & UNROUTED_CAPTURE_NIC != 0
                        || device.warnings & !live.device.warnings != 0
                    {
                        return Err(invalid("unapproved replacement device"));
                    }
                    if *live.stop.borrow() {
                        return self.reply(id, reject);
                    }
                    return match sender.try_send((id, device.clone())) {
                        Ok(()) => Ok(()),
                        Err(mpsc::error::TrySendError::Closed(_)) => self.reply(id, reject),
                        Err(mpsc::error::TrySendError::Full(_)) => Err(full()),
                    };
                }
                // A replacement can cross our detach even after the worker exits.
                if device.generation > 1
                    && device.warnings & !STANDARD_WARNINGS == 0
                    && !self.local(device.device_id)
                    && self.used.contains(&device.device_id)
                    && !self
                        .incoming
                        .values()
                        .any(|op| matches!(op, Op::Offer(d) if d.device_id == device.device_id))
                {
                    return self.reply(id, reject);
                }
                self.reserve(device, false)?;
                Event::Offer {
                    request_id: id,
                    device: device.clone(),
                    squelch,
                }
            }
            Op::Detach {
                device_id,
                generation,
            } => {
                if let Some(live) = self.live.get(device_id) {
                    // A detach for the active generation can cross a replacement accept.
                    if live.announced != *generation && live.device.generation != *generation {
                        return Err(invalid("stale USB detach"));
                    }
                    live.stop.send_replace(true);
                } else if !self.used.contains(device_id) {
                    return Err(invalid("unknown USB detach"));
                } else if *generation == 1 {
                    self.revoke(*device_id)?;
                }
                return self.reply(id, Op::Ack);
            }
            _ => return Err(invalid("unnegotiated USB request")),
        };
        self.incoming.insert(id, op);
        self.event(event)
    }

    fn response(&mut self, id: u64, response: Op) -> io::Result<()> {
        let pending = self
            .pending
            .remove(&id)
            .ok_or_else(|| invalid("unsolicited USB reply"))?;
        match (pending, response) {
            (Awaiting::Hello(sent), Op::Ack) => {
                let platform = self.remote.ok_or_else(|| invalid("missing USB hello"))?;
                self.ready = true;
                self.rtt.send_replace(sent.elapsed());
                let SessionConfig {
                    export,
                    import,
                    lz4,
                    ..
                } = self.config;
                self.event(Event::Ready {
                    platform,
                    export,
                    import,
                    lz4,
                })
            }
            (Awaiting::Hello(_), _) => Err(invalid("USB handshake failed")),
            (Awaiting::List, Op::Devices(devices)) => {
                self.listed = self.catalogue(&devices, false)?;
                self.event(Event::Devices(devices))
            }
            (Awaiting::Request(_), Op::Ack) | (Awaiting::Detach, Op::Ack) => Ok(()),
            (
                Awaiting::Offer(mut export, until),
                Op::Accept {
                    device_id,
                    generation: 1,
                },
            ) if export.device_id == device_id => {
                if Instant::now() >= until {
                    self.request(
                        Op::Detach {
                            device_id,
                            generation: 1,
                        },
                        Awaiting::Detach,
                    )?;
                    return self.failure(Some(device_id), "USB offer expired");
                }
                export.approval.context.rtt = *self.rtt.borrow();
                self.start_export(export)
            }
            (
                Awaiting::Offer(export, _),
                Op::Reject {
                    device_id,
                    generation: 1,
                },
            ) if export.device_id == device_id => {
                self.failure(Some(device_id), "USB offer declined")
            }
            (
                Awaiting::Rebind(device, _),
                Op::Reject {
                    device_id,
                    generation,
                },
            ) if device.device_id == device_id && device.generation == generation => Ok(()),
            (
                Awaiting::Rebind(device, grant),
                Op::Accept {
                    device_id,
                    generation,
                },
            ) if device.device_id == device_id && device.generation == generation => {
                if let Some(live) = self.live.get_mut(&device_id) {
                    live.device = device;
                    if grant.send(()).is_err() {
                        live.stop.send_replace(true);
                        self.request(
                            Op::Detach {
                                device_id,
                                generation,
                            },
                            Awaiting::Detach,
                        )?;
                    }
                }
                Ok(())
            }
            (
                Awaiting::Revoked(expected),
                Op::Accept {
                    device_id,
                    generation: 1,
                }
                | Op::Reject {
                    device_id,
                    generation: 1,
                },
            ) if expected == device_id => Ok(()),
            (pending, Op::Error { message, .. }) => {
                let device_id = match pending {
                    Awaiting::Offer(export, _) => Some(export.device_id),
                    Awaiting::Request(device) | Awaiting::Rebind(device, _) => {
                        Some(device.device_id)
                    }
                    _ => None,
                };
                self.failure(device_id, &message)
            }
            _ => Err(invalid("mismatched USB reply")),
        }
    }

    fn failure(&self, device_id: Option<u64>, message: &str) -> io::Result<()> {
        self.event(Event::Failure {
            device_id,
            error: io::Error::new(io::ErrorKind::PermissionDenied, message.to_owned()),
        })
    }

    fn notice(&mut self, notice: Notice) -> io::Result<()> {
        match notice {
            Notice::Cycle(request, device, grant) => {
                let device_id = device.device_id;
                let generation = device.generation;
                if let Some(live) = self.live.get_mut(&device_id) {
                    if !*live.stop.borrow()
                        && live.device.generation.checked_add(1) == Some(generation)
                        && grant.send(()).is_ok()
                    {
                        live.device = device;
                        return self.reply(
                            request,
                            Op::Accept {
                                device_id,
                                generation,
                            },
                        );
                    }
                }
                self.reply(
                    request,
                    Op::Reject {
                        device_id,
                        generation,
                    },
                )
            }
            Notice::Active(device_id, generation) => {
                if let Some(live) = self.live.get_mut(&device_id) {
                    if !*live.stop.borrow() && live.device.generation == generation {
                        live.announced = generation;
                        let device = live.device.clone();
                        self.event(Event::Active {
                            device_id,
                            generation,
                            device,
                        })?;
                    }
                }
                Ok(())
            }
            Notice::Rebind(device, grant) => {
                if let Some(live) = self.live.get(&device.device_id) {
                    if !*live.stop.borrow() {
                        self.request(Op::Offer(device.clone()), Awaiting::Rebind(device, grant))?;
                    }
                }
                Ok(())
            }
        }
    }

    fn launch(&mut self, device: Device, mut options: PumpOptions) -> io::Result<device::Worker> {
        if self.live.len() >= MAX_DEVICES || self.live.contains_key(&device.device_id) {
            return Err(full());
        }
        let (stop, cancel) = watch::channel(false);
        options.compression = self.config.lz4;
        options.device_id = device.device_id;
        options.generation = device.generation;
        self.live.insert(
            device.device_id,
            Live {
                announced: device.generation,
                device,
                stop,
                replacements: None,
                port: None,
            },
        );
        Ok(device::Worker {
            backend: self.backend.clone(),
            provider: self.provider.clone(),
            updates: self.updates.clone(),
            dialer: self.config.dialer,
            local_platform: self.config.platform,
            options,
            cancel,
            rtt: self.rtt.subscribe(),
        })
    }

    fn start_import(&mut self, device: Device, mut options: PumpOptions) -> io::Result<()> {
        let id = device.device_id;
        options.exporter_platform = self.remote;
        let worker = self.launch(device.clone(), options)?;
        let (tx, rx) = mpsc::channel(1);
        self.live.get_mut(&id).ok_or_else(closed)?.replacements = Some(tx);
        self.tasks
            .spawn(async move { (id, worker.import(device, rx).await) });
        Ok(())
    }

    fn start_export(&mut self, export: Export) -> io::Result<()> {
        let Export {
            device_id,
            device,
            approval,
            options,
        } = export;
        let offer = match describe(device_id, 1, &device, &approval) {
            Ok(offer) => offer,
            Err(error) => {
                self.request(
                    Op::Detach {
                        device_id,
                        generation: 1,
                    },
                    Awaiting::Detach,
                )?;
                return self.event(Event::Failure {
                    device_id: Some(device_id),
                    error,
                });
            }
        };
        let worker = self.launch(offer, options)?;
        self.live.get_mut(&device_id).ok_or_else(closed)?.port = Some(device.port.clone());
        self.tasks
            .spawn(async move { (device_id, worker.export(device, approval).await) });
        Ok(())
    }
}
