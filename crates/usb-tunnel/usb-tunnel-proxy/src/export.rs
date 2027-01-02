use super::{
    configuration, edge::FtdiFilter, invalid, link, Barrier, Device, Ordered, PumpOptions,
    CANCELLED, MAX_BYTES, MAX_PENDING, STALL, WINDOW,
};
use std::{collections::HashMap, future::Future, io, sync::Mutex};
use tokio::{
    io::split,
    sync::{mpsc, watch},
    time::Instant,
};
use usb_tunnel_proto::{
    read_reply, write_urb, Body, DescriptorSnapshot, Pending, TunnelStream, Urb, CMD_SUBMIT,
    CMD_UNLINK, DIR_IN, RET_UNLINK,
};

#[derive(Default)]
struct Ahead {
    reads: Ordered,
    depth: usize,
    sent: usize,
}

struct Physical {
    req: Pending,
    remote: Option<u32>,
    configuration: Option<u8>,
}

struct Exporter<'a> {
    device: Device,
    wan: link::Sender,
    local: mpsc::Sender<Urb>,
    pending: &'a Mutex<HashMap<u32, Physical>>,
    routes: HashMap<u32, u32>,
    bytes: usize,
    next_internal: u32,
    streams: HashMap<u8, Ahead>,
    ftdi: FtdiFilter,
}

impl Exporter<'_> {
    fn post(&mut self, mut urb: Urb, remote: Option<u32>) -> io::Result<u32> {
        let mut pending = self.pending.lock().unwrap();
        if pending.len() >= 2 * MAX_PENDING + 15 * 4 * 2 {
            return Err(invalid("too many pending physical USB requests"));
        }
        // Keep native sequence numbers when possible. Internal reads and the
        // peer's counter share the same namespace only on the physical socket.
        let reserved = |seq: u32| {
            pending.contains_key(&seq)
                || pending
                    .values()
                    .any(|p| p.req.command == CMD_UNLINK && p.req.unlink_seqnum == seq)
        };
        if remote.is_none() || reserved(urb.seqnum) {
            while reserved(self.next_internal) {
                self.next_internal = self.next_internal.wrapping_sub(1);
            }
            urb.seqnum = self.next_internal;
            self.next_internal = self.next_internal.wrapping_sub(1);
        }
        let seq = urb.seqnum;
        if let Some(original) = remote {
            self.routes.insert(original, seq);
            self.bytes += urb.length as usize;
        }
        pending.insert(
            seq,
            Physical {
                req: Pending::from(&urb),
                remote,
                configuration: configuration(&urb),
            },
        );
        self.local
            .try_send(urb)
            .map_err(|_| invalid("physical USB write queue full"))?;
        Ok(seq)
    }

    fn fill(&mut self, ep: u8) -> io::Result<()> {
        loop {
            let pipe = self.streams.entry(ep).or_default();
            let active = pipe.reads.0.len();
            if active >= pipe.depth || active + pipe.sent >= WINDOW {
                return Ok(());
            }
            let urb = Urb {
                command: CMD_SUBMIT,
                devid: self.device.devid,
                direction: DIR_IN,
                ep: (ep & 0x0f).into(),
                length: self.device.streams[&ep].into(),
                ..Urb::default()
            };
            let seq = self.post(urb, None)?;
            self.streams.entry(ep).or_default().reads.post(seq);
        }
    }

    fn quiesce(&mut self, barrier: Barrier) -> io::Result<()> {
        if barrier.configuration.is_some() {
            self.device.configuration = 0;
        }
        let mut targets = Vec::new();
        for ep in 0x81..=0x8f {
            if !barrier.affects(ep) {
                continue;
            }
            self.ftdi.reset(ep);
            let Some(pipe) = self.streams.remove(&ep) else {
                continue;
            };
            for (seq, ready) in pipe.reads.0 {
                if ready.is_none() {
                    targets.push((seq, u32::from(ep & 0x0f)));
                }
            }
        }
        // A direct read kept alive after a Windows timeout could consume
        // post-purge bytes even though the importer discarded its waiter.
        {
            let pending = self.pending.lock().unwrap();
            for p in pending.values() {
                let req = &p.req;
                let ep = req.ep as u8 | 0x80;
                if p.remote.is_some()
                    && req.command == CMD_SUBMIT
                    && req.direction == DIR_IN
                    && req.length > 0
                    && req.iso.is_empty()
                    && barrier.affects(ep)
                    && self.device.monitored(ep)
                    && !pending
                        .values()
                        .any(|p| p.req.command == CMD_UNLINK && p.req.unlink_seqnum == req.seqnum)
                {
                    targets.push((req.seqnum, req.ep));
                }
            }
        }
        // Queue unlinks before the control on the same physical socket. Keep
        // pending entries until a completion or successful unlink retires them.
        for (unlink_seqnum, ep) in targets {
            self.post(
                Urb {
                    command: CMD_UNLINK,
                    devid: self.device.devid,
                    direction: DIR_IN,
                    ep,
                    unlink_seqnum,
                    ..Urb::default()
                },
                None,
            )?;
        }
        Ok(())
    }

    fn receive(&mut self, body: Body, compressed: bool) -> io::Result<()> {
        match body {
            Body::ReadAhead {
                endpoint,
                data,
                status: 0,
            } if data.len() == 1 && (2..=4).contains(&data[0]) => {
                if !self.device.speculative(endpoint)
                    || self.streams.contains_key(&endpoint)
                    || self.pending.lock().unwrap().values().any(|p| {
                        p.remote.is_some()
                            && p.req.command == CMD_SUBMIT
                            && p.req.direction == DIR_IN
                            && p.req.length > 0
                            && p.req.ep == u32::from(endpoint & 0x0f)
                    })
                {
                    return Err(invalid("unauthorized USB read-ahead endpoint"));
                }
                self.streams.insert(
                    endpoint,
                    Ahead {
                        depth: self.device.depth.min(data[0] as usize),
                        ..Ahead::default()
                    },
                );
                self.fill(endpoint)
            }
            Body::ReadAhead {
                endpoint,
                data,
                status: 0,
            } if data.is_empty() => {
                let stream = self
                    .streams
                    .get_mut(&endpoint)
                    .ok_or_else(|| invalid("unexpected USB read-ahead credit"))?;
                stream.sent = stream
                    .sent
                    .checked_sub(1)
                    .ok_or_else(|| invalid("duplicate USB read-ahead credit"))?;
                self.fill(endpoint)
            }
            Body::Urb(mut request) => {
                let original = request.seqnum;
                if !self.device.valid_route(&request)
                    || !matches!(request.command, CMD_SUBMIT | CMD_UNLINK)
                    || self.routes.contains_key(&original)
                    || self.routes.len() >= 2 * MAX_PENDING
                    || self.bytes + request.length as usize > MAX_BYTES
                    || (compressed && !self.device.edge.is_bulk(request.endpoint()))
                {
                    return Err(invalid("invalid USB command, sequence or outstanding size"));
                }
                if request.command == CMD_UNLINK {
                    let Some(&target) = self.routes.get(&request.unlink_seqnum) else {
                        return self
                            .wan
                            .send(Body::Urb(request.completion(0, Vec::new())), false);
                    };
                    let pending = self.pending.lock().unwrap();
                    if !pending
                        .get(&target)
                        .is_some_and(|p| p.req.command == CMD_SUBMIT)
                        || pending
                            .values()
                            .any(|p| p.req.command == CMD_UNLINK && p.req.unlink_seqnum == target)
                    {
                        return Err(invalid("invalid USB unlink target"));
                    }
                    request.unlink_seqnum = target;
                } else if let Some(barrier) = self.device.barrier(&request) {
                    self.quiesce(barrier)?;
                } else if self.streams.contains_key(&request.endpoint()) && request.length > 0 {
                    return Err(invalid("direct read on a speculative USB endpoint"));
                }
                self.post(request, Some(original))?;
                Ok(())
            }
            _ => Err(invalid("unexpected exporter frame")),
        }
    }

    fn reply(&mut self, mut reply: Urb) -> io::Result<()> {
        let entry = self
            .pending
            .lock()
            .unwrap()
            .remove(&reply.seqnum)
            .ok_or_else(|| invalid("unknown physical USB completion"))?;
        let ep = reply.endpoint();
        if entry.remote.is_none() {
            if reply.command == RET_UNLINK {
                if matches!(reply.status, CANCELLED | -2) {
                    let mut pending = self.pending.lock().unwrap();
                    if let Some(cancelled) = pending.remove(&entry.req.unlink_seqnum) {
                        if let Some(original) = cancelled.remote {
                            self.routes.remove(&original);
                            self.bytes -= cancelled.req.length as usize;
                            let mut done = cancelled.req.completion(CANCELLED, Vec::new());
                            done.seqnum = original;
                            self.wan.send(Body::Urb(done), false)?;
                        }
                    }
                }
                return Ok(());
            }
            if !self
                .streams
                .get(&ep)
                .is_some_and(|pipe| pipe.reads.0.iter().any(|(seq, _)| *seq == reply.seqnum))
            {
                return Ok(());
            }
        }
        if matches!(reply.status, -19 | -108) {
            return Err(io::Error::new(
                io::ErrorKind::NotConnected,
                "physical USB device removed",
            ));
        }
        if let Some(original) = entry.remote {
            if let Some(value) = entry.configuration {
                if reply.status == 0 {
                    self.device.configuration = value;
                }
            }
            self.routes.remove(&original);
            self.bytes -= entry.req.length as usize;
            reply.seqnum = original;
            if reply.command == RET_UNLINK && matches!(reply.status, CANCELLED | -2) {
                let mut pending = self.pending.lock().unwrap();
                if let Some(cancelled) = pending.remove(&entry.req.unlink_seqnum) {
                    let target = cancelled
                        .remote
                        .ok_or_else(|| invalid("unlinked internal USB read"))?;
                    self.routes.remove(&target);
                    self.bytes -= cancelled.req.length as usize;
                }
            }
            return self
                .wan
                .send(Body::Urb(reply), self.device.edge.is_bulk(ep));
        }
        let pipe = self
            .streams
            .get_mut(&ep)
            .ok_or_else(|| invalid("unknown speculative pipe"))?;
        if reply.status == STALL {
            // Stop refilling even when an earlier read is still outstanding.
            pipe.depth = 0;
        }
        pipe.reads.finish(reply)?;
        while let Some(read) = pipe.reads.pop() {
            if self.device.edge.is_ftdi()
                && read.status == 0
                && !self.ftdi.forward(ep, &read.data, Instant::now())
            {
                continue;
            }
            self.wan.send(
                Body::ReadAhead {
                    endpoint: ep,
                    status: read.status,
                    data: read.data,
                },
                true,
            )?;
            pipe.sent += 1;
        }
        self.fill(ep)
    }
}

fn physical_error(error: io::Error) -> io::Error {
    match error.kind() {
        io::ErrorKind::UnexpectedEof
        | io::ErrorKind::ConnectionReset
        | io::ErrorKind::BrokenPipe => io::Error::new(io::ErrorKind::NotConnected, error),
        _ => error,
    }
}

pub(super) fn wan_error(error: io::Error) -> io::Error {
    if error.kind() == io::ErrorKind::NotConnected {
        io::Error::new(io::ErrorKind::ConnectionAborted, error)
    } else {
        error
    }
}

/// Run after the peer has accepted this generation's snapshot. Only physical
/// disconnects return NotConnected, allowing the supervisor to watch the port.
pub async fn run_exporter<L: TunnelStream, W: TunnelStream>(
    local: L,
    wan: W,
    snapshot: DescriptorSnapshot,
    options: PumpOptions,
    stop: watch::Receiver<bool>,
) -> io::Result<()> {
    let device = Device::new(&snapshot, &options)?;
    let (link, drive) = link::open(wan, options, link::Mode::Exporter);
    pump(local, device, link, drive, stop).await
}

pub(super) async fn pump<L: TunnelStream>(
    local: L,
    device: Device,
    link::Link { tx, mut rx }: link::Link,
    drive: impl Future<Output = io::Result<()>>,
    mut stop: watch::Receiver<bool>,
) -> io::Result<()> {
    let (mut reader, mut writer) = split(local);
    let (local, mut writes) = mpsc::channel(2 * MAX_PENDING + 15 * 4 * 2);
    let pending = Mutex::new(HashMap::new());
    let mut state = Exporter {
        device,
        wan: tx,
        local,
        pending: &pending,
        routes: HashMap::new(),
        bytes: 0,
        next_internal: u32::MAX,
        streams: HashMap::new(),
        ftdi: FtdiFilter::default(),
    };
    let write = async {
        while let Some(urb) = writes.recv().await {
            write_urb(&mut writer, &urb).await.map_err(physical_error)?;
        }
        Err(invalid("physical USB writer stopped"))
    };
    tokio::pin!(drive, write);
    let lookup = |seq| {
        pending
            .lock()
            .unwrap()
            .get(&seq)
            .map(|entry| entry.req.clone())
    };
    let outcome = 'pump: loop {
        let read = read_reply(&mut reader, lookup);
        tokio::pin!(read);
        loop {
            // A refill can fail on driver close while earlier replies are still
            // buffered. Those reads are bounded by the outstanding submissions.
            tokio::select! {
                biased;
                _ = link::stopped(&mut stop) => return Ok(()),
                result = &mut drive => return result.map_err(wan_error),
                result = &mut read => {
                    if let Err(err) = result.map_err(physical_error).and_then(|urb| state.reply(urb)) {
                        break 'pump Err(err);
                    }
                    break;
                }
                result = &mut write => break 'pump result,
                Some((body, compressed)) = rx.recv() => state.receive(body, compressed)?,
            }
        }
    };
    if outcome
        .as_ref()
        .is_err_and(|err| err.kind() == io::ErrorKind::NotConnected)
    {
        let drain = tokio::select! {
            _ = link::stopped(&mut stop) => return Ok(()),
            result = state.wan.shutdown(drive) => result,
        };
        drain.map_err(|err| {
            io::Error::new(
                io::ErrorKind::NotConnected,
                format!("physical USB disconnected, WAN drain failed: {err}"),
            )
        })?;
    }
    outcome
}
