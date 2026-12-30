use crate::{invalid, DescriptorSnapshot, Endpoint, Interface};
use std::{collections::HashSet, io};

pub(crate) const MAX_SNAPSHOT: usize = 1 << 20;
pub(crate) const MAX_DESCRIPTORS: usize = 4096;

fn le16(bytes: &[u8], pos: usize) -> u16 {
    u16::from_le_bytes([bytes[pos], bytes[pos + 1]])
}

fn next<'a>(bytes: &mut &'a [u8]) -> io::Result<&'a [u8]> {
    if bytes.len() < 2 || bytes[0] < 2 || bytes[0] as usize > bytes.len() {
        return Err(invalid("malformed nested USB descriptor"));
    }
    let (desc, rest) = bytes.split_at(bytes[0] as usize);
    *bytes = rest;
    Ok(desc)
}

fn parse_config(mut bytes: &[u8], interfaces: &mut Vec<Interface>) -> io::Result<()> {
    if bytes.len() < 9 || bytes[0] != 9 || bytes[1] != 2 || le16(bytes, 2) as usize != bytes.len() {
        return Err(invalid("invalid USB configuration length"));
    }
    let config = next(&mut bytes)?;
    let mut numbers = HashSet::new();
    let mut alternates = HashSet::new();
    let mut remaining = 0;
    while !bytes.is_empty() {
        let d = next(&mut bytes)?;
        match d[1] {
            4 if d.len() >= 9 && remaining == 0 => {
                if !alternates.insert((d[2], d[3])) || d[4] > 30 {
                    return Err(invalid("invalid USB interface"));
                }
                numbers.insert(d[2]);
                remaining = d[4];
                interfaces.push(Interface {
                    configuration: config[5],
                    number: d[2],
                    alternate: d[3],
                    class: d[5],
                    subclass: d[6],
                    protocol: d[7],
                    endpoints: Vec::new(),
                });
            }
            5 if d.len() >= 7 && remaining > 0 => {
                let intf = interfaces
                    .last_mut()
                    .ok_or_else(|| invalid("orphan USB endpoint"))?;
                let address = d[2];
                if address & 0x70 != 0
                    || address & 15 == 0
                    || intf.endpoints.iter().any(|e| e.address == address)
                {
                    return Err(invalid("invalid USB endpoint address"));
                }
                intf.endpoints.push(Endpoint {
                    address,
                    attributes: d[3],
                    max_packet_size: le16(d, 4),
                    interval: d[6],
                });
                remaining -= 1;
            }
            1 | 2 | 4 | 5 => return Err(invalid("invalid configuration descriptor layout")),
            _ => {}
        }
    }
    if remaining != 0
        || numbers.len() != config[4] as usize
        || numbers.iter().any(|&n| !alternates.contains(&(n, 0)))
    {
        return Err(invalid("incomplete USB configuration"));
    }
    Ok(())
}

fn validate_bos(mut bytes: &[u8]) -> io::Result<()> {
    if bytes.len() < 5 || bytes[0] != 5 || bytes[1] != 15 || le16(bytes, 2) as usize != bytes.len()
    {
        return Err(invalid("invalid BOS header"));
    }
    for _ in 0..next(&mut bytes)?[4] {
        let capability = next(&mut bytes)?;
        if capability.len() < 3 || capability[1] != 16 {
            return Err(invalid("invalid BOS capability"));
        }
    }
    if !bytes.is_empty() {
        return Err(invalid("invalid BOS capability count"));
    }
    Ok(())
}

impl DescriptorSnapshot {
    pub fn get(&self, kind: u8, index: u8, w_index: u16) -> Option<&[u8]> {
        self.descriptors
            .iter()
            .find(|d| (d.kind, d.index, d.w_index) == (kind, index, w_index))
            .map(|d| d.data.as_slice())
    }

    fn device(&self) -> io::Result<&[u8]> {
        self.get(1, 0, 0)
            .filter(|d| d.len() == 18 && d[..2] == [18, 1] && d[17] > 0)
            .ok_or_else(|| invalid("missing or invalid USB device descriptor"))
    }

    pub fn vid_pid(&self) -> io::Result<(u16, u16)> {
        let d = self.device()?;
        Ok((le16(d, 8), le16(d, 10)))
    }

    pub fn interfaces(&self) -> io::Result<Vec<Interface>> {
        if self.devid == 0
            || !(1..=6).contains(&self.speed)
            || self.descriptors.len() > MAX_DESCRIPTORS
        {
            return Err(invalid("invalid USB device metadata"));
        }
        let device = self.device()?;
        let mut keys = HashSet::new();
        let mut configs = HashSet::new();
        let mut total = 10;
        let mut interfaces = Vec::new();
        for d in &self.descriptors {
            let data = d.data.as_slice();
            if data.is_empty()
                || data.len() > u16::MAX as usize
                || total + 8 + data.len() > MAX_SNAPSHOT
                || !keys.insert((d.kind, d.index, d.w_index))
            {
                return Err(invalid("duplicate or oversized USB descriptor"));
            }
            total += 8 + data.len();
            match (d.kind, d.index, d.w_index) {
                (1, 0, 0) => {}
                (2, i, 0) if i < device[17] => {
                    parse_config(data, &mut interfaces)?;
                    if !configs.insert(data[5]) {
                        return Err(invalid("duplicate USB configuration value"));
                    }
                }
                (3, i, lang)
                    if (i != 0 || lang == 0)
                        && data.len() % 2 == 0
                        && data[0] as usize == data.len()
                        && data[1] == 3 => {}
                (15, 0, 0) => validate_bos(data)?,
                (0x22, _, intf) if intf <= 255 => {}
                _ => return Err(invalid("invalid USB descriptor record")),
            }
        }
        if configs.len() != device[17] as usize {
            return Err(invalid("missing USB configuration descriptor"));
        }
        Ok(interfaces)
    }

    pub fn validate(&self) -> io::Result<()> {
        self.interfaces().map(|_| ())
    }
}
