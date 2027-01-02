#![forbid(unsafe_code)]

mod edge;
mod export;
mod import;
mod link;
pub mod session;

use edge::Edge;
use std::{
    collections::{HashMap, VecDeque},
    io,
};
use usb_tunnel_policy::PolicyConfig;
use usb_tunnel_proto::{DescriptorSnapshot, Platform, Urb, CMD_SUBMIT, DIR_OUT};

pub use export::run_exporter;
pub use import::run_importer;
#[cfg(windows)]
pub use import::run_ude_importer;

#[derive(Clone, Debug)]
pub struct PumpOptions {
    pub device_id: u64,
    pub generation: u32,
    /// Direct importers should identify Linux and Windows exports to preserve
    /// in-flight reads. Sessions supply the peer's Hello platform.
    pub exporter_platform: Option<Platform>,
    /// Local policy for the first generation of a session `Command::Accept`.
    /// For a flagged capture NIC the dialer must opt in here. The listener
    /// may use defaults. Both must trust the exporter to verify the NIC is idle.
    pub import_policy: PolicyConfig,
    pub compression: bool,
    pub squelch_composite_msc: Option<bool>,
    /// Bulk IN endpoint addresses for serial/log streams. `None` selects known serial pipes.
    /// In v1 the importer may subscribe only to pipes enabled by the exporter.
    /// Match any explicit FTDI selections on both sides. The exporter rejects
    /// unauthorized subscriptions by closing that device stream without reading the pipe.
    pub streaming_endpoints: Option<Vec<u8>>,
    /// The exporter uses the smaller positive depth (2 through 4, default 2).
    /// Zero disables speculative reads while preserving ordered late data.
    /// If the exporter sets zero, the importer must also set zero.
    pub read_ahead_depth: u8,
}

impl Default for PumpOptions {
    fn default() -> Self {
        Self {
            device_id: 1,
            generation: 1,
            exporter_platform: None,
            import_policy: PolicyConfig::default(),
            compression: false,
            squelch_composite_msc: None,
            streaming_endpoints: None,
            read_ahead_depth: 2,
        }
    }
}

const MAX_PENDING: usize = 256;
const MAX_BYTES: usize = 16 * 1024 * 1024;
// Each credit covers one maximum-size USB packet, including empty completions.
const WINDOW: usize = 256;
const CANCELLED: i32 = -104;
const STALL: i32 = -32;

fn invalid(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

struct Device {
    edge: Edge,
    devid: u32,
    transfers: [u8; 256],
    interface_inputs: HashMap<(u8, u8), u16>,
    configuration: u8,
    streams: HashMap<u8, u16>,
    depth: usize,
}

impl Device {
    fn new(snapshot: &DescriptorSnapshot, options: &PumpOptions) -> io::Result<Self> {
        if options.device_id == 0
            || options.generation == 0
            || !matches!(options.read_ahead_depth, 0 | 2..=4)
        {
            return Err(invalid("invalid USB device generation or read-ahead depth"));
        }
        let edge = Edge::new(snapshot, options.squelch_composite_msc)?;
        let endpoints = options
            .streaming_endpoints
            .clone()
            .unwrap_or_else(|| edge.streaming_endpoints());
        let mut streams = HashMap::new();
        for ep in endpoints {
            let packet = edge.packet_size(ep).unwrap_or(0);
            if !edge.can_stream(ep)
                || !(1..=1024).contains(&packet)
                || streams.insert(ep, packet).is_some()
            {
                return Err(invalid("invalid or duplicate streaming USB endpoint"));
            }
        }
        let mut transfers = [0; 256];
        let mut interface_inputs = HashMap::new();
        for iface in snapshot.interfaces()? {
            for ep in iface.endpoints {
                transfers[ep.address as usize] |= if ep.attributes & 3 == 1 { 2 } else { 1 };
                if streams.contains_key(&ep.address) || edge.preserve_late(ep.address) {
                    // Configuration zero is the union until selection succeeds.
                    for config in [0, iface.configuration] {
                        *interface_inputs.entry((config, iface.number)).or_default() |=
                            1 << (ep.address & 0x0f);
                    }
                }
            }
        }
        Ok(Self {
            edge,
            devid: snapshot.devid,
            transfers,
            interface_inputs,
            configuration: 0,
            streams,
            depth: options.read_ahead_depth.into(),
        })
    }

    fn speculative(&self, ep: u8) -> bool {
        self.depth > 0 && self.streams.contains_key(&ep)
    }

    fn buffers_reads(&self, ep: u8) -> bool {
        self.streams.contains_key(&ep) || self.edge.preserve_late(ep)
    }

    fn monitored(&self, ep: u8) -> bool {
        self.streams.contains_key(&ep)
            || (self.edge.preserve_late(ep) && !self.edge.direct_replay(ep))
    }

    fn barrier(&self, request: &Urb) -> Option<Barrier> {
        if let Some(value) = configuration(request) {
            return Some(Barrier {
                inputs: u16::MAX,
                configuration: Some(value),
            });
        }
        if request.command != CMD_SUBMIT || request.ep != 0 || request.direction != DIR_OUT {
            return None;
        }
        let interface_inputs = |interface| {
            self.interface_inputs
                .get(&(self.configuration, interface))
                .copied()
                .unwrap_or_default()
        };
        let inputs = match request.setup {
            [1, 11, _, 0, interface, 0, 0, 0] => interface_inputs(interface),
            [2, 1, 0, 0, ep, 0, 0, 0] if self.buffers_reads(ep) => 1 << (ep & 0x0f),
            // FTDI SIO_RESET and PURGE_RX use one-based channel numbers.
            [0x40, 0, 0 | 1, 0, port, 0, 0, 0] if self.edge.is_ftdi() => {
                interface_inputs(port.saturating_sub(1))
            }
            _ => return None,
        };
        (inputs != 0).then_some(Barrier {
            inputs,
            configuration: None,
        })
    }

    fn valid_route(&self, request: &Urb) -> bool {
        let transfer = if request.iso.is_empty() { 1 } else { 2 };
        request.devid == self.devid
            && (request.command != CMD_SUBMIT
                || request.ep == 0
                || self.transfers[request.endpoint() as usize] & transfer != 0)
    }
}

fn configuration(request: &Urb) -> Option<u8> {
    if request.command != CMD_SUBMIT || request.ep != 0 {
        return None;
    }
    match request.setup {
        [0x23, 3, 4, 0, ..] => Some(0), // Linux usbip-host port reset
        [0, 9, value, 0, 0, 0, 0, 0] if request.direction == DIR_OUT => Some(value),
        _ => None,
    }
}

#[derive(Clone, Copy)]
struct Barrier {
    inputs: u16,
    configuration: Option<u8>,
}

impl Barrier {
    fn affects(self, ep: u8) -> bool {
        (0x81..=0x8f).contains(&ep) && self.inputs & (1 << (ep & 0x0f)) != 0
    }
}

// An out-of-order completion must keep its slot until all earlier reads retire.
#[derive(Default)]
struct Ordered(VecDeque<(u32, Option<Urb>)>);

impl Ordered {
    fn post(&mut self, seq: u32) {
        self.0.push_back((seq, None));
    }

    fn finish(&mut self, reply: Urb) -> io::Result<()> {
        let slot = self
            .0
            .iter_mut()
            .find(|(seq, _)| *seq == reply.seqnum)
            .ok_or_else(|| invalid("unexpected USB stream completion"))?;
        if slot.1.replace(reply).is_some() {
            return Err(invalid("duplicate USB stream completion"));
        }
        Ok(())
    }

    fn pop(&mut self) -> Option<Urb> {
        self.0.front()?.1.as_ref()?;
        self.0.pop_front()?.1
    }
}

#[cfg(test)]
mod pump_tests;
