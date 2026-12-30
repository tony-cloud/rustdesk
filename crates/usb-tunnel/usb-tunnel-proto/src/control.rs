use crate::{invalid, Control, Device, Op, Platform};
use std::{collections::HashSet, io};

pub(crate) const MAX_CONTROL: usize = 65536;
const MAX_DEVICES: usize = 256;
const MAX_TEXT: usize = 1024;

pub(crate) fn take<'a>(input: &mut &'a [u8], n: usize) -> io::Result<&'a [u8]> {
    if n > input.len() {
        return Err(invalid("truncated USB tunnel record"));
    }
    let (bytes, rest) = input.split_at(n);
    *input = rest;
    Ok(bytes)
}

pub(crate) fn array<const N: usize>(input: &mut &[u8]) -> io::Result<[u8; N]> {
    take(input, N)?
        .try_into()
        .map_err(|_| invalid("truncated USB tunnel field"))
}

fn check_text(text: &str) -> io::Result<()> {
    if text.len() > MAX_TEXT || text.chars().any(char::is_control) {
        return Err(invalid("invalid control message text"));
    }
    Ok(())
}

fn put_text(buf: &mut Vec<u8>, text: &str) -> io::Result<()> {
    check_text(text)?;
    buf.extend_from_slice(&(text.len() as u16).to_be_bytes());
    buf.extend_from_slice(text.as_bytes());
    Ok(())
}

fn get_text(input: &mut &[u8]) -> io::Result<String> {
    let size = u16::from_be_bytes(array(input)?) as usize;
    let text =
        std::str::from_utf8(take(input, size)?).map_err(|_| invalid("invalid control UTF-8"))?;
    check_text(text)?;
    Ok(text.to_owned())
}

fn check_id(device_id: u64, generation: u32) -> io::Result<()> {
    if device_id == 0 || generation == 0 {
        return Err(invalid("invalid device ID or generation"));
    }
    Ok(())
}

fn put_id(buf: &mut Vec<u8>, device_id: u64, generation: u32) -> io::Result<()> {
    check_id(device_id, generation)?;
    buf.extend_from_slice(&device_id.to_be_bytes());
    buf.extend_from_slice(&generation.to_be_bytes());
    Ok(())
}

fn get_id(input: &mut &[u8]) -> io::Result<(u64, u32)> {
    let device_id = u64::from_be_bytes(array(input)?);
    let generation = u32::from_be_bytes(array(input)?);
    check_id(device_id, generation)?;
    Ok((device_id, generation))
}

impl Device {
    fn put(&self, buf: &mut Vec<u8>) -> io::Result<()> {
        put_id(buf, self.device_id, self.generation)?;
        buf.extend_from_slice(&self.vid.to_be_bytes());
        buf.extend_from_slice(&self.pid.to_be_bytes());
        buf.extend_from_slice(&self.warnings.to_be_bytes());
        put_text(buf, &self.label)
    }

    fn get(input: &mut &[u8]) -> io::Result<Self> {
        let (device_id, generation) = get_id(input)?;
        Ok(Self {
            device_id,
            generation,
            vid: u16::from_be_bytes(array(input)?),
            pid: u16::from_be_bytes(array(input)?),
            warnings: u32::from_be_bytes(array(input)?),
            label: get_text(input)?,
        })
    }
}

impl Control {
    pub(crate) fn encode(&self) -> io::Result<Vec<u8>> {
        if self.request_id == 0 {
            return Err(invalid("missing control request ID"));
        }
        let mut buf = self.request_id.to_be_bytes().to_vec();
        match &self.op {
            Op::Hello {
                version,
                platform,
                export,
                import,
                lz4,
            } => {
                if *version != 1 {
                    return Err(invalid("unsupported control version"));
                }
                let os = match platform {
                    Platform::Linux => 1,
                    Platform::Windows => 2,
                    Platform::MacOS => 3,
                };
                let flags = *export as u8 | (*import as u8) << 1 | (*lz4 as u8) << 2;
                buf.extend_from_slice(&[1, *version, os, flags]);
            }
            Op::List => buf.push(2),
            Op::Devices(devices) => {
                if devices.len() > MAX_DEVICES {
                    return Err(invalid("too many offered devices"));
                }
                buf.push(3);
                buf.extend_from_slice(&(devices.len() as u16).to_be_bytes());
                let mut ids = HashSet::new();
                for d in devices {
                    d.put(&mut buf)?;
                    if !ids.insert(d.device_id) || buf.len() > MAX_CONTROL {
                        return Err(invalid("duplicate device or oversized list"));
                    }
                }
            }
            Op::Offer(device) => {
                buf.push(4);
                device.put(&mut buf)?;
            }
            Op::OfferWithSquelch { device, squelch } => {
                buf.push(11);
                device.put(&mut buf)?;
                buf.push(u8::from(*squelch));
            }
            Op::Request {
                device_id,
                generation,
            }
            | Op::Accept {
                device_id,
                generation,
            }
            | Op::Reject {
                device_id,
                generation,
            }
            | Op::Detach {
                device_id,
                generation,
            } => {
                buf.push(match self.op {
                    Op::Request { .. } => 5,
                    Op::Accept { .. } => 6,
                    Op::Reject { .. } => 7,
                    _ => 8,
                });
                put_id(&mut buf, *device_id, *generation)?;
            }
            Op::Ack => buf.push(9),
            Op::Error { code, message } => {
                buf.push(10);
                buf.extend_from_slice(&code.to_be_bytes());
                put_text(&mut buf, message)?;
            }
        }
        Ok(buf)
    }

    pub(crate) fn decode(input: &mut &[u8]) -> io::Result<Self> {
        let request_id = u64::from_be_bytes(array(input)?);
        if request_id == 0 {
            return Err(invalid("missing control request ID"));
        }
        let [tag] = array(input)?;
        let op = match tag {
            1 => {
                let [version, os, flags] = array(input)?;
                if version != 1 || flags & !7 != 0 {
                    return Err(invalid("unsupported control version or capabilities"));
                }
                let platform = match os {
                    1 => Platform::Linux,
                    2 => Platform::Windows,
                    3 => Platform::MacOS,
                    _ => return Err(invalid("unknown USB platform")),
                };
                Op::Hello {
                    version,
                    platform,
                    export: flags & 1 != 0,
                    import: flags & 2 != 0,
                    lz4: flags & 4 != 0,
                }
            }
            2 => Op::List,
            3 => {
                let n = u16::from_be_bytes(array(input)?) as usize;
                if n > MAX_DEVICES || n * 22 > input.len() {
                    return Err(invalid("invalid device list count"));
                }
                let mut devices = Vec::with_capacity(n);
                let mut ids = HashSet::new();
                for _ in 0..n {
                    let device = Device::get(input)?;
                    if !ids.insert(device.device_id) {
                        return Err(invalid("duplicate offered device"));
                    }
                    devices.push(device);
                }
                Op::Devices(devices)
            }
            4 => Op::Offer(Device::get(input)?),
            5..=8 => {
                let (device_id, generation) = get_id(input)?;
                match tag {
                    5 => Op::Request {
                        device_id,
                        generation,
                    },
                    6 => Op::Accept {
                        device_id,
                        generation,
                    },
                    7 => Op::Reject {
                        device_id,
                        generation,
                    },
                    _ => Op::Detach {
                        device_id,
                        generation,
                    },
                }
            }
            9 => Op::Ack,
            10 => Op::Error {
                code: u16::from_be_bytes(array(input)?),
                message: get_text(input)?,
            },
            11 => Op::OfferWithSquelch {
                device: Device::get(input)?,
                squelch: match array(input)? {
                    [0] => false,
                    [1] => true,
                    _ => return Err(invalid("invalid USB storage setting")),
                },
            },
            _ => return Err(invalid("unknown USB control operation")),
        };
        Ok(Self { request_id, op })
    }
}
