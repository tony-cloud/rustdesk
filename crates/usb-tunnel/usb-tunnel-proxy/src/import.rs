use super::{
    invalid, link, Barrier, Device, Ordered, PumpOptions, CANCELLED, MAX_BYTES, MAX_PENDING, STALL,
    WINDOW,
};
use std::{
    collections::{HashMap, VecDeque},
    io,
    time::Duration,
};
use tokio::{io::split, sync::watch, time::timeout};
use usb_tunnel_proto::{
    read_command, write_urb, Body, DescriptorSnapshot, Pending, Platform, TunnelStream, Urb,
    CMD_SUBMIT, CMD_UNLINK, DIR_IN, MAX_DATA, RET_UNLINK,
};

#[derive(Default)]
struct Stream {
    subscribed: bool,
    reads: Ordered,
    waiting: VecDeque<u32>,
    buffered: VecDeque<(i32, Vec<u8>)>,
    offset: usize,
    bytes: usize,
}

struct Importer {
    device: Device,
    exporter_platform: Option<Platform>,
    tx: link::Sender,
    // Cancellation ends local ownership immediately. WAN ownership lasts until
    // the corresponding completion or successful remote cancellation arrives.
    local: HashMap<u32, Pending>,
    // USB/IP completions omit the control setup packet.
    remote: HashMap<u32, (Pending, [u8; 8])>,
    streams: HashMap<u8, Stream>,
    configuring: Option<(u32, Barrier)>,
    bytes: usize,
}

fn address(req: &Pending) -> u8 {
    req.ep as u8 | ((req.direction as u8) << 7)
}

// FTDI drivers strip two status bytes at the start of each USB packet.
// Only advance the raw offset by original bytes, excluding repeated headers.
fn ftdi_read(
    data: &[u8],
    offset: usize,
    capacity: usize,
    packet_size: usize,
) -> Option<(usize, Vec<u8>)> {
    let start = offset - offset % packet_size;
    let remaining = data.len() - offset;
    if start == offset && (remaining == 0 || (capacity >= 2 && remaining <= capacity)) {
        return Some((data.len(), data[offset..].to_vec()));
    }
    if capacity <= 2 {
        return None;
    }
    if start == offset {
        let count = if capacity >= packet_size {
            capacity - capacity % packet_size
        } else {
            capacity
        };
        let end = offset + count;
        return Some((end, data[offset..end].to_vec()));
    }
    // A fragment with a repeated header ends the transfer as a short packet.
    let packet_end = data.len().min(start + packet_size);
    let end = packet_end.min(offset + capacity - 2);
    let mut bytes = Vec::with_capacity(2 + end - offset);
    bytes.extend_from_slice(&data[start..start + 2]);
    bytes.extend_from_slice(&data[offset..end]);
    Some((end, bytes))
}

impl Importer {
    // Linux usbip-host can discard a partial read on unlink. usbipd-win can
    // abort the entire pipe, including transfers that already completed.
    fn keep_read(&self, ep: u8) -> bool {
        self.exporter_platform == Some(Platform::Windows)
            || (self.exporter_platform == Some(Platform::Linux)
                && self.device.edge.preserve_late(ep))
    }

    fn subscribe(&mut self, endpoint: u8) -> io::Result<()> {
        let stream = self.streams.entry(endpoint).or_default();
        if !stream.subscribed {
            self.tx.send(
                Body::ReadAhead {
                    endpoint,
                    status: 0,
                    data: vec![self.device.depth as u8],
                },
                false,
            )?;
            stream.subscribed = true;
        }
        Ok(())
    }

    fn reconfigure(&mut self, seq: u32, barrier: Barrier) -> Vec<Urb> {
        self.configuring = Some((seq, barrier));
        if barrier.configuration.is_some() {
            self.device.configuration = 0;
        }
        let mut cancelled = Vec::new();
        self.streams.retain(|&ep, stream| {
            if !barrier.affects(ep) {
                return true;
            }
            let monitored = self.device.monitored(ep);
            for waiter in &stream.waiting {
                // Exporters leave unmonitored direct reads in flight across a control.
                if !monitored && self.remote.contains_key(waiter) {
                    continue;
                }
                if let Some(req) = self.local.get(waiter) {
                    cancelled.push(req.completion(CANCELLED, Vec::new()));
                }
            }
            // Outstanding direct reads retain their reservations until retirement.
            let outstanding: usize = stream
                .reads
                .0
                .iter()
                .filter_map(|(seq, _)| self.remote.get(seq))
                .map(|(req, _)| req.length as usize)
                .sum();
            self.bytes -= stream.bytes - outstanding;
            if !monitored && outstanding > 0 {
                // A late packet may already have satisfied a later read whose
                // physical transfer can still receive data after the control.
                stream
                    .reads
                    .0
                    .retain(|(seq, _)| self.remote.contains_key(seq));
                stream.waiting.retain(|seq| self.remote.contains_key(seq));
                stream.buffered.clear();
                stream.offset = 0;
                stream.bytes = outstanding;
                return true;
            }
            false
        });
        cancelled
    }

    fn serve(&mut self, ep: u8) -> io::Result<Vec<Urb>> {
        let edge = &self.device.edge;
        let ftdi_packet = edge.packet_size(ep).filter(|&m| m > 2 && edge.is_ftdi());
        let stream = self.streams.entry(ep).or_default();
        let mut replies = Vec::new();
        while let Some((status, packet)) = stream.buffered.front_mut() {
            let Some(seq) = stream.waiting.pop_front() else {
                break;
            };
            let req = self
                .local
                .get(&seq)
                .ok_or_else(|| invalid("USB waiter missing"))?;
            let capacity = req.length as usize;
            let (end, bytes) = if let Some(size) = ftdi_packet {
                let Some(part) = ftdi_read(packet, stream.offset, capacity, size.into()) else {
                    replies.push(req.completion(-75, Vec::new())); // EOVERFLOW
                    continue;
                };
                part
            } else {
                let end = packet.len().min(stream.offset + capacity);
                (end, packet[stream.offset..end].to_vec())
            };
            replies.push(req.completion(*status, bytes));
            stream.offset = end;
            if end == packet.len() {
                if self.device.speculative(ep) {
                    if *status == STALL {
                        // The pipe stays halted until recovery. Return any payload
                        // once, then fail subsequent waiters without issuing credit.
                        packet.clear();
                        stream.offset = 0;
                        continue;
                    }
                    self.tx.send(
                        Body::ReadAhead {
                            endpoint: ep,
                            status: 0,
                            data: Vec::new(),
                        },
                        false,
                    )?;
                } else {
                    stream.bytes -= end;
                    self.bytes -= end;
                }
                stream.buffered.pop_front();
                stream.offset = 0;
            }
        }
        Ok(replies)
    }

    fn command(&mut self, request: Urb) -> io::Result<Vec<Urb>> {
        let seq = request.seqnum;
        let ep = request.endpoint();
        if !self.device.valid_route(&request)
            || self.local.contains_key(&seq)
            || self.remote.contains_key(&seq)
            || self
                .remote
                .values()
                .any(|(p, _)| p.command == CMD_UNLINK && p.unlink_seqnum == seq)
            || self
                .streams
                .values()
                .any(|stream| stream.reads.0.iter().any(|(s, _)| *s == seq))
        {
            return Err(invalid("invalid device or duplicate USB request"));
        }
        self.local.insert(seq, Pending::from(&request));
        if request.command == CMD_UNLINK {
            let target = request.unlink_seqnum;
            if !self
                .local
                .get(&target)
                .is_some_and(|r| r.command == CMD_SUBMIT)
            {
                return Ok(vec![request.completion(0, Vec::new())]);
            }
            let reply = request.completion(CANCELLED, Vec::new());
            if let Some(original) = self.local.remove(&target) {
                let endpoint = address(&original);
                let keep_alive = self.keep_read(endpoint);
                if let Some(stream) = self.streams.get_mut(&endpoint) {
                    if let Some(index) = stream.waiting.iter().position(|&s| s == target) {
                        stream.waiting.remove(index);
                        if keep_alive {
                            return Ok(vec![reply]);
                        }
                    }
                }
            }
            if self.remote.contains_key(&target) && self.remote.len() < 2 * MAX_PENDING {
                self.remote
                    .insert(seq, (Pending::from(&request), request.setup));
                self.tx.send(Body::Urb(request), false)?;
            }
            return Ok(vec![reply]);
        }
        if let Some(reply) = self.device.edge.intercept(&request)? {
            return Ok(vec![reply]);
        }
        let len = request.length as usize;
        let stream_read = len > 0 && request.iso.is_empty() && self.device.buffers_reads(ep);
        let barrier = self.device.barrier(&request);
        if self.local.len() > MAX_PENDING
            || self
                .configuring
                .is_some_and(|(_, active)| barrier.is_some() || (stream_read && active.affects(ep)))
        {
            return Ok(vec![request.completion(-11, Vec::new())]);
        }
        if stream_read {
            if self.device.speculative(ep) {
                self.subscribe(ep)?;
            }
            let keep_alive = self.keep_read(ep);
            let pipe = self.streams.entry(ep).or_default();
            if !pipe.buffered.is_empty()
                || self.device.speculative(ep)
                || (keep_alive && pipe.reads.0.len() > pipe.waiting.len())
            {
                pipe.waiting.push_back(seq);
                return self.serve(ep);
            }
            if pipe.bytes + len > MAX_DATA || pipe.reads.0.len() >= MAX_PENDING {
                return Ok(vec![request.completion(-11, Vec::new())]);
            }
        }
        if self.bytes + len > MAX_BYTES || self.remote.len() >= MAX_PENDING {
            return Ok(vec![request.completion(-11, Vec::new())]);
        }
        if stream_read {
            let pipe = self.streams.entry(ep).or_default();
            pipe.waiting.push_back(seq);
            pipe.reads.post(seq);
            pipe.bytes += len;
        }
        let replies = barrier
            .map(|scope| self.reconfigure(seq, scope))
            .unwrap_or_default();
        self.bytes += len;
        self.remote
            .insert(seq, (Pending::from(&request), request.setup));
        self.tx
            .send(Body::Urb(request), self.device.edge.is_bulk(ep))?;
        Ok(replies)
    }

    fn retire(&mut self, request: Pending, reply: Option<Urb>) -> io::Result<Vec<Urb>> {
        let seq = request.seqnum;
        let ep = address(&request);
        let len = request.length as usize;
        if let Some((config_seq, barrier)) = self.configuring {
            if seq == config_seq {
                self.configuring = None;
                if let Some(value) = barrier
                    .configuration
                    .filter(|_| reply.as_ref().is_some_and(|r| r.status == 0))
                {
                    self.device.configuration = value;
                    if value != 0 && self.device.depth > 0 {
                        for endpoint in self.device.streams.keys().copied().collect::<Vec<_>>() {
                            self.subscribe(endpoint)?;
                        }
                    }
                }
            }
        }
        let keep_alive = self.keep_read(ep);
        if let Some(stream) = self.streams.get_mut(&ep) {
            let posted = stream.reads.0.iter().position(|(s, _)| *s == seq);
            if self
                .configuring
                .is_some_and(|(_, barrier)| barrier.affects(ep))
            {
                // Until the control reply, only the original waiter can consume a direct read.
                if let Some(index) = posted {
                    stream.reads.0.remove(index);
                    stream.waiting.retain(|&s| s != seq);
                    stream.bytes -= len;
                }
            } else if posted.is_some() {
                let mut retained = 0;
                match reply {
                    Some(reply)
                        if keep_alive
                            || self.local.contains_key(&seq)
                            || !reply.data.is_empty() =>
                    {
                        retained = reply.data.len();
                        stream.reads.finish(reply)?;
                    }
                    _ => stream.reads.0.retain(|(s, _)| *s != seq),
                }
                self.bytes -= len - retained;
                stream.bytes -= len - retained;
                while let Some(ordered) = stream.reads.pop() {
                    // A retry sharing an outstanding read must complete
                    // even if the device returns a zero-length packet or an error.
                    let reused = keep_alive
                        && stream.waiting.len() > stream.reads.0.len() + stream.buffered.len();
                    if reused
                        || self.local.contains_key(&ordered.seqnum)
                        || !ordered.data.is_empty()
                    {
                        stream.buffered.push_back((ordered.status, ordered.data));
                    }
                }
                return self.serve(ep);
            }
        }
        self.bytes -= len;
        Ok(reply
            .filter(|_| self.local.contains_key(&seq))
            .into_iter()
            .collect())
    }

    fn receive(&mut self, body: Body, compressed: bool) -> io::Result<Vec<Urb>> {
        match body {
            Body::ReadAhead {
                endpoint,
                data,
                status,
            } => {
                if self
                    .configuring
                    .is_some_and(|(_, barrier)| barrier.affects(endpoint))
                {
                    return Ok(Vec::new());
                }
                if !self.device.speculative(endpoint)
                    || !self
                        .streams
                        .get(&endpoint)
                        .is_some_and(|stream| stream.subscribed)
                    || data.len() > self.device.streams[&endpoint] as usize
                {
                    return Err(invalid("unsolicited or oversized USB read-ahead"));
                }
                let pipe = self.streams.entry(endpoint).or_default();
                if pipe.buffered.len() >= WINDOW {
                    return Err(invalid("USB read-ahead exceeded available credits"));
                }
                pipe.buffered.push_back((status, data));
                self.serve(endpoint)
            }
            Body::Urb(reply) => {
                let (req, setup) = self
                    .remote
                    .remove(&reply.seqnum)
                    .ok_or_else(|| invalid("unknown USB completion"))?;
                reply.validate_reply(&req)?;
                if compressed && !self.device.edge.is_bulk(reply.endpoint()) {
                    return Err(invalid("compressed non-bulk USB reply"));
                }
                if reply.command == RET_UNLINK {
                    if matches!(reply.status, CANCELLED | -2) {
                        if let Some((target, _)) = self.remote.remove(&req.unlink_seqnum) {
                            return self.retire(target, None);
                        }
                    }
                    return Ok(Vec::new());
                }
                self.device.edge.validate_descriptor_reply(setup, &reply)?;
                self.retire(req, Some(reply))
            }
            Body::Reset => {
                self.device.edge.invalidate();
                Err(io::Error::new(
                    io::ErrorKind::ConnectionReset,
                    "USB generation reset",
                ))
            }
            _ => Err(invalid("unexpected importer frame")),
        }
    }
}

/// Run after snapshot validation and virtual port attachment. On any WAN loss
/// finish outstanding local work before the supervisor detaches the port.
pub async fn run_importer<L: TunnelStream, W: TunnelStream>(
    local: L,
    wan: W,
    snapshot: DescriptorSnapshot,
    options: PumpOptions,
    stop: watch::Receiver<bool>,
) -> io::Result<()> {
    run(local, wan, snapshot, options, stop, false).await
}

/// Use only with the Windows UDE relay, which owns the final Bulk IN completions.
#[cfg(any(windows, test))]
pub async fn run_ude_importer<L: TunnelStream, W: TunnelStream>(
    local: L,
    wan: W,
    snapshot: DescriptorSnapshot,
    options: PumpOptions,
    stop: watch::Receiver<bool>,
) -> io::Result<()> {
    run(local, wan, snapshot, options, stop, true).await
}

async fn run<L: TunnelStream, W: TunnelStream>(
    local: L,
    wan: W,
    snapshot: DescriptorSnapshot,
    options: PumpOptions,
    mut stop: watch::Receiver<bool>,
    ude: bool,
) -> io::Result<()> {
    let device = Device::new(&snapshot, &options)?;
    let exporter_platform = options.exporter_platform;
    let (link::Link { tx, mut rx }, drive) = link::open_importer(wan, options);
    let mut state = Importer {
        device,
        exporter_platform,
        tx,
        local: HashMap::new(),
        remote: HashMap::new(),
        streams: HashMap::new(),
        configuring: None,
        bytes: 0,
    };
    let (mut reader, mut writer) = split(local);
    tokio::pin!(drive);
    let mut command = Box::pin(read_command(&mut reader));
    let outcome = loop {
        let replies = tokio::select! {
            _ = link::stopped(&mut stop) => break Ok(()),
            result = &mut drive => break result,
            result = &mut command => {
                drop(command);
                command = Box::pin(read_command(&mut reader));
                result.and_then(|request| state.command(request))
            }
            Some((body, compressed)) = rx.recv() => state.receive(body, compressed),
        };
        let replies = match replies {
            Ok(replies) => replies,
            Err(err) => break Err(err),
        };
        // Never cancel a partially written USB/IP reply and append another one.
        timeout(Duration::from_millis(200), async {
            for reply in replies {
                write_urb(&mut writer, &reply).await?;
                state.local.remove(&reply.seqnum);
            }
            Ok::<_, io::Error>(())
        })
        .await??;
    };
    timeout(Duration::from_millis(250), async {
        for (_, req) in state.local.drain() {
            // Only the relay can identify the active Windows driver at disconnect.
            if ude
                && req.command == CMD_SUBMIT
                && req.direction == DIR_IN
                && req.length > 0
                && req.iso.is_empty()
                && state.device.edge.is_bulk(address(&req))
            {
                continue;
            }
            let status = if req.command == CMD_UNLINK {
                -2
            } else {
                CANCELLED
            };
            write_urb(&mut writer, &req.completion(status, Vec::new())).await?;
        }
        Ok::<_, io::Error>(())
    })
    .await??;
    outcome
}
