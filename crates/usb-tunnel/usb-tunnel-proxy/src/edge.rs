use super::invalid;
use std::{collections::BTreeMap, io, time::Duration};
use tokio::time::Instant;
use usb_tunnel_proto::{DescriptorSnapshot, Interface, Urb, CMD_SUBMIT, DIR_IN, DIR_OUT};

#[cfg(test)]
mod tests;

struct Bulk {
    packet_size: u16,
    serial: bool,
    selectable: bool,
}

#[derive(PartialEq)]
struct Framing {
    class: (u8, u8, u8),
    packet_size: u16,
}

// Older v1 exporters accept only direct reads on these pipes by default.
fn direct_serial_device(id: (u16, u16), endpoint: u8, class: (u8, u8, u8)) -> bool {
    matches!(
        (id, endpoint, class),
        ((0x303a, 0x1001), 0x81, (0x0a, 2, 0))
            | ((0x0403, 0xfe72), 0x81, (0xff, 0xff, 0xff))
            | (
                (0x1a86 | 0x4348, 0x5523) | (0x9986, 0x7523) | (0x2184, 0x0057),
                0x82,
                (0xff, 1, 2)
            )
    )
}

pub(crate) struct Edge {
    snapshot: DescriptorSnapshot,
    cache_enabled: bool,
    bulk: BTreeMap<u8, Bulk>,
    late: BTreeMap<u8, Framing>,
    ftdi: bool,
    disk: Option<Disk>,
}

impl Edge {
    pub(crate) fn new(
        snapshot: &DescriptorSnapshot,
        squelch_composite_msc: Option<bool>,
    ) -> io::Result<Self> {
        let interfaces = snapshot.interfaces()?;
        let id = snapshot.vid_pid()?;
        let mut edge = Self {
            snapshot: snapshot.clone(),
            cache_enabled: true,
            bulk: BTreeMap::new(),
            late: BTreeMap::new(),
            ftdi: id.0 == 0x0403,
            disk: None,
        };

        // A snapshot doesn't tell us which configuration or alternate the host selected.
        // Never speculate on a pipe whose function can change under us.
        let single_config = snapshot.descriptors.iter().filter(|d| d.kind == 2).count() == 1;
        let mut alternate = [false; 256];
        let mut acm_config = [false; 256];
        for iface in &interfaces {
            alternate[iface.number as usize] |= iface.alternate != 0;
            acm_config[iface.configuration as usize] |= iface.class == 2 && iface.subclass == 2;
        }
        let stable = |iface: &Interface| single_config && !alternate[iface.number as usize];
        let acm = interfaces
            .iter()
            .any(|i| stable(i) && i.class == 2 && i.subclass == 2);
        let serial_bridge = matches!(
            id,
            (0x0403, 0x6001 | 0x6006 | 0x6015)
                | (0x10c4, 0xea60 | 0xea61 | 0xea63 | 0xea70 | 0xea7a | 0xea7b)
                | (0x1a86, 0x7522 | 0x7523)
                | (
                    0x067b,
                    0x2303 | 0x2304 | 0x23a3 | 0x23b3 | 0x23c3 | 0x23d3 | 0x23e3 | 0x23f3
                )
        );
        // These FTDI parts also support non-UART modes. Only read ahead by request.
        let multifunction_ftdi = matches!(id, (0x0403, 0x6010 | 0x6011 | 0x6014));
        let mut seen = [false; 256];
        for iface in &interfaces {
            let class = (iface.class, iface.subclass, iface.protocol);
            let cdc = class == (0x0a, 0, 0);
            let vendor = iface.class == 0xff && iface.subclass != 0x42;
            let bridge = serial_bridge && vendor;
            let preserve = class == (0xff, 0x42, 1)
                || bridge
                || (multifunction_ftdi && vendor)
                || (cdc && acm_config[iface.configuration as usize]);
            for ep in &iface.endpoints {
                let bulk = ep.attributes & 3 == 2;
                let input = ep.address & 0x80 != 0;
                let packet_size = ep.max_packet_size & 0x07ff;
                let direct =
                    stable(iface) && (vendor || acm) && direct_serial_device(id, ep.address, class);
                let late = (bulk && input && (preserve || direct))
                    .then_some(Framing { class, packet_size });
                // Reused addresses cannot be streamed or compressed. A completed read
                // is safe to retain only if every occurrence has the same framing.
                if std::mem::replace(&mut seen[ep.address as usize], true) {
                    edge.bulk.remove(&ep.address);
                    if direct || edge.late.get(&ep.address) != late.as_ref() {
                        edge.late.remove(&ep.address);
                    }
                    continue;
                }
                if let Some(framing) = late {
                    edge.late.insert(ep.address, framing);
                }
                if !bulk {
                    continue;
                }
                let selectable = input && stable(iface) && (iface.class == 0x0a || vendor);
                edge.bulk.insert(
                    ep.address,
                    Bulk {
                        packet_size,
                        serial: selectable && ((acm && cdc) || bridge),
                        selectable,
                    },
                );
            }
        }

        let debugger = matches!(id, (0x0d28, 0x0204) | (0x0483, 0x374b | 0x374e | 0x374f));
        if squelch_composite_msc.unwrap_or(debugger)
            && interfaces
                .iter()
                .any(|i| stable(i) && matches!(i.class, 2 | 3 | 0xff))
        {
            let mut disks = interfaces.iter().filter(|i| i.class == 8);
            if let (Some(iface), None) = (disks.next(), disks.next()) {
                if stable(iface) && (iface.subclass, iface.protocol) == (6, 0x50) {
                    edge.disk = Disk::from_interface(iface, &edge.bulk);
                }
            }
        }
        Ok(edge)
    }

    pub(crate) fn is_bulk(&self, endpoint: u8) -> bool {
        self.bulk.contains_key(&endpoint)
    }

    pub(crate) fn packet_size(&self, endpoint: u8) -> Option<u16> {
        self.bulk
            .get(&endpoint)
            .map(|pipe| pipe.packet_size)
            .or_else(|| self.late.get(&endpoint).map(|pipe| pipe.packet_size))
    }

    pub(crate) fn is_ftdi(&self) -> bool {
        self.ftdi
    }

    pub(crate) fn can_stream(&self, endpoint: u8) -> bool {
        self.bulk.get(&endpoint).is_some_and(|p| p.selectable)
    }

    pub(crate) fn preserve_late(&self, endpoint: u8) -> bool {
        self.late.contains_key(&endpoint)
    }

    pub(crate) fn direct_replay(&self, endpoint: u8) -> bool {
        self.can_stream(endpoint)
            && self.late.get(&endpoint).is_some_and(|pipe| {
                self.snapshot
                    .vid_pid()
                    .is_ok_and(|id| direct_serial_device(id, endpoint, pipe.class))
            })
    }

    pub(crate) fn streaming_endpoints(&self) -> Vec<u8> {
        self.bulk
            .iter()
            .filter_map(|(&address, pipe)| pipe.serial.then_some(address))
            .collect()
    }

    pub(crate) fn invalidate(&mut self) {
        self.cache_enabled = false;
        if let Some(disk) = &mut self.disk {
            disk.reset();
        }
    }

    // Invalidation forces a physical read, but approval still belongs to this generation.
    pub(crate) fn validate_descriptor_reply(&self, setup: [u8; 8], reply: &Urb) -> io::Result<()> {
        if reply.ep != 0 || reply.direction != DIR_IN || reply.status != 0 {
            return Ok(());
        }
        let [recipient, code, index, kind, lo, hi, len_lo, len_hi] = setup;
        if !matches!((recipient, code, kind), (0x80..=0x9f, 6, 1 | 2 | 0x22)) {
            return Ok(());
        }
        let expected = self
            .snapshot
            .get(kind, index, u16::from_le_bytes([lo, hi]))
            .filter(|_| match kind {
                0x22 => recipient == 0x81 && index == 0,
                _ => recipient == 0x80,
            })
            .ok_or_else(|| invalid("unapproved USB descriptor"))?;
        let length = usize::from(u16::from_le_bytes([len_lo, len_hi]));
        if reply.data != expected[..length.min(expected.len())] {
            return Err(invalid("USB descriptor changed after approval"));
        }
        Ok(())
    }

    pub(crate) fn intercept(&mut self, request: &Urb) -> io::Result<Option<Urb>> {
        if request.command != CMD_SUBMIT
            || request.devid != self.snapshot.devid
            || !request.iso.is_empty()
        {
            return Ok(None);
        }
        if request.ep != 0 {
            return match &mut self.disk {
                Some(disk) => disk.intercept(request),
                None => Ok(None),
            };
        }
        let [recipient, code, index, kind, lo, hi, len_lo, len_hi] = request.setup;
        let w_index = u16::from_le_bytes([lo, hi]);
        if matches!(request.setup, [0x23, 3, 4, 0, ..]) {
            self.invalidate();
            return Ok(None);
        }
        if request.direction == DIR_OUT {
            if (recipient, code) == (0, 9) {
                self.invalidate();
            } else if let Some(disk) = &mut self.disk {
                if matches!((recipient, code), (0x21, 0xff) | (1, 11))
                    && w_index == u16::from(disk.interface)
                {
                    disk.reset();
                }
            }
            return Ok(None);
        }
        if request.direction != DIR_IN || code != 6 || !request.data.is_empty() {
            return Ok(None);
        }
        let valid = match (recipient, kind) {
            (0x80, 1 | 15) => index == 0 && w_index == 0,
            (0x80, 2) => w_index == 0,
            (0x80, 3) => index != 0 || w_index == 0,
            (0x81, 0x22) => index == 0 && hi == 0,
            _ => false,
        };
        if !valid || !self.cache_enabled {
            return Ok(None);
        }
        let length = u16::from_le_bytes([len_lo, len_hi]) as usize;
        let data = self.snapshot.get(kind, index, w_index);
        Ok(data.map(|bytes| {
            let count = bytes.len().min(length).min(request.length as usize);
            request.completion(0, bytes[..count].to_vec())
        }))
    }
}

#[derive(Default)]
pub(crate) struct FtdiFilter {
    last: BTreeMap<u8, ([u8; 2], Instant)>,
}

impl FtdiFilter {
    pub(crate) fn reset(&mut self, endpoint: u8) {
        self.last.remove(&endpoint);
    }

    pub(crate) fn forward(&mut self, endpoint: u8, data: &[u8], now: Instant) -> bool {
        let [a, b] = data else {
            self.last.remove(&endpoint);
            return true;
        };
        let status = [*a, *b];
        if self.last.get(&endpoint).is_some_and(|&(previous, time)| {
            previous == status && now.saturating_duration_since(time) < Duration::from_secs(1)
        }) {
            return false;
        }
        self.last.insert(endpoint, (status, now));
        true
    }
}

struct Disk {
    interface: u8,
    input: u8,
    output: u8,
    pending: Option<BotReply>,
    sense: Option<u8>,
    passthrough_out: u32,
}

struct BotReply {
    data: Option<Vec<u8>>,
    csw: [u8; 13],
}

impl Disk {
    fn from_interface(iface: &Interface, bulk: &BTreeMap<u8, Bulk>) -> Option<Self> {
        let [a, b] = iface.endpoints.as_slice() else {
            return None;
        };
        let (output, input) = (a.address.min(b.address), a.address.max(b.address));
        if output >= 0x80
            || input < 0x80
            || !bulk.contains_key(&output)
            || !bulk.contains_key(&input)
        {
            return None;
        }
        Some(Self {
            interface: iface.number,
            input,
            output,
            pending: None,
            sense: None,
            passthrough_out: 0,
        })
    }

    fn reset(&mut self) {
        self.pending = None;
        self.sense = None;
        self.passthrough_out = 0;
    }

    fn intercept(&mut self, request: &Urb) -> io::Result<Option<Urb>> {
        if request.endpoint() == self.output {
            if self.passthrough_out != 0 {
                // Payload of a forwarded write can itself look like a command wrapper.
                self.passthrough_out = self.passthrough_out.saturating_sub(request.length);
                return Ok(None);
            }
            if self.pending.is_some() {
                return Err(invalid("overlapping BOT commands"));
            }
            if request.length == 31 && self.command(&request.data) {
                return Ok(Some(request.completion(0, Vec::new())));
            }
        } else if request.endpoint() == self.input {
            if let Some(reply) = &mut self.pending {
                let data = if let Some(data) = reply.data.take() {
                    data
                } else {
                    let status = reply.csw.to_vec();
                    self.pending = None;
                    status
                };
                if data.len() > request.length as usize {
                    return Err(invalid("short BOT read buffer"));
                }
                return Ok(Some(request.completion(0, data)));
            }
            // A forwarded command can finish early with a short write and a CSW.
            self.passthrough_out = 0;
        }
        Ok(None)
    }

    fn command(&mut self, cbw: &[u8]) -> bool {
        if cbw.len() != 31 || &cbw[..4] != b"USBC" || cbw[12] & 0x7f != 0 || cbw[13] > 15 {
            return false;
        }
        let size = u32::from_le_bytes([cbw[8], cbw[9], cbw[10], cbw[11]]);
        let input = cbw[12] == 0x80;
        let lun = cbw[13];
        let cdb = &cbw[15..];
        let mut failed = true;
        let data = match (cdb[0], cbw[14]) {
            (0x00, 6) if size == 0 => None,
            (0x25, 10) if input && size == 8 => Some(Vec::new()),
            (0x9e, 16)
                if input && cdb[1] == 0x10 && size != 0 && cdb[10..14] == size.to_be_bytes() =>
            {
                Some(Vec::new())
            }
            (0x03, 6) if self.sense == Some(lun) && input && size > 0 && cdb[1] <= 1 => {
                failed = false;
                let mut sense = if cdb[1] == 1 {
                    vec![0x72, 2, 0x3a, 0, 0, 0, 0, 0]
                } else {
                    vec![0x70, 0, 2, 0, 0, 0, 0, 10, 0, 0, 0, 0, 0x3a, 0, 0, 0, 0, 0]
                };
                sense.truncate((size as usize).min(cdb[4] as usize));
                Some(sense)
            }
            _ => {
                if !input {
                    self.passthrough_out = size;
                }
                self.sense = None;
                return false;
            }
        };
        self.sense = failed.then_some(lun);
        let residue = size - data.as_ref().map_or(0, |d| d.len() as u32);
        let mut csw = [0u8; 13];
        csw[..4].copy_from_slice(b"USBS");
        csw[4..8].copy_from_slice(&cbw[4..8]);
        csw[8..12].copy_from_slice(&residue.to_le_bytes());
        csw[12] = u8::from(failed);
        self.pending = Some(BotReply { data, csw });
        true
    }
}
