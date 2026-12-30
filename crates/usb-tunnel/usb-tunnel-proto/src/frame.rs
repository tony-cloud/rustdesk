use crate::{
    control::{array, take, MAX_CONTROL},
    descriptors::{MAX_DESCRIPTORS, MAX_SNAPSHOT},
    invalid, Body, Control, Descriptor, DescriptorSnapshot, Frame, Urb, MAX_DATA,
};
use std::io;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

const HEADER: usize = 28;
const PREFIX: &[u8; 5] = b"USBT\x01";

impl DescriptorSnapshot {
    fn encode(&self) -> io::Result<Vec<u8>> {
        self.validate()?;
        let mut buf = self.devid.to_be_bytes().to_vec();
        buf.extend_from_slice(&self.speed.to_be_bytes());
        buf.extend_from_slice(&(self.descriptors.len() as u16).to_be_bytes());
        for d in &self.descriptors {
            buf.extend_from_slice(&[d.kind, d.index]);
            buf.extend_from_slice(&d.w_index.to_be_bytes());
            buf.extend_from_slice(&(d.data.len() as u32).to_be_bytes());
            buf.extend_from_slice(&d.data);
        }
        Ok(buf)
    }

    fn decode(input: &mut &[u8]) -> io::Result<Self> {
        let devid = u32::from_be_bytes(array(input)?);
        let speed = u32::from_be_bytes(array(input)?);
        let count = u16::from_be_bytes(array(input)?) as usize;
        if count > MAX_DESCRIPTORS || count * 9 > input.len() {
            return Err(invalid("invalid descriptor count"));
        }
        let mut descriptors = Vec::with_capacity(count);
        for _ in 0..count {
            let [kind, index] = array(input)?;
            let w_index = u16::from_be_bytes(array(input)?);
            let size = u32::from_be_bytes(array(input)?) as usize;
            if size > u16::MAX as usize {
                return Err(invalid("oversized USB descriptor"));
            }
            descriptors.push(Descriptor {
                kind,
                index,
                w_index,
                data: take(input, size)?.to_vec(),
            });
        }
        let snapshot = Self {
            devid,
            speed,
            descriptors,
        };
        snapshot.validate()?;
        Ok(snapshot)
    }
}

fn check_record(kind: u8, device_id: u64, generation: u32, decoded: usize) -> io::Result<()> {
    let session = device_id == 0 && generation == 0;
    let data = device_id != 0 && generation != 0;
    let valid = match kind {
        1 => session && (9..=MAX_CONTROL).contains(&decoded),
        2 => data && (10..=MAX_SNAPSHOT).contains(&decoded),
        3 => data && (48..=MAX_DATA).contains(&decoded),
        4 | 5 => (session || data) && decoded == 8,
        6 => data && decoded == 0,
        7 => data && (5..=MAX_DATA).contains(&decoded),
        _ => false,
    };
    if !valid {
        return Err(invalid("invalid USB tunnel scope, kind or size"));
    }
    Ok(())
}

fn check_ahead(endpoint: u8, status: i32, size: usize) -> io::Result<()> {
    if !(0x81..=0x8f).contains(&endpoint) || !(-4095..=0).contains(&status) || size > MAX_DATA - 5 {
        return Err(invalid("invalid read-ahead record"));
    }
    Ok(())
}

impl Body {
    fn compressible(&self) -> bool {
        match self {
            Body::Urb(u) => u.ep != 0 && u.iso.is_empty() && u.data.len() > 128,
            Body::ReadAhead { data, .. } => data.len() > 128,
            _ => false,
        }
    }

    fn encode(&self) -> io::Result<(u8, Vec<u8>)> {
        Ok(match self {
            Body::Control(c) => (1, c.encode()?),
            Body::Snapshot(s) => (2, s.encode()?),
            Body::Urb(u) => (3, u.encode(false)?),
            Body::Ping(n) => (4, n.to_be_bytes().to_vec()),
            Body::Pong(n) => (5, n.to_be_bytes().to_vec()),
            Body::Reset => (6, Vec::new()),
            Body::ReadAhead {
                endpoint,
                status,
                data,
            } => {
                check_ahead(*endpoint, *status, data.len())?;
                let mut buf = Vec::with_capacity(5 + data.len());
                buf.push(*endpoint);
                buf.extend_from_slice(&status.to_be_bytes());
                buf.extend_from_slice(data);
                (7, buf)
            }
        })
    }

    fn decode(kind: u8, mut input: &[u8]) -> io::Result<Self> {
        let body = match kind {
            1 => Body::Control(Control::decode(&mut input)?),
            2 => Body::Snapshot(DescriptorSnapshot::decode(&mut input)?),
            3 => return Urb::decode(input).map(Body::Urb),
            4 => Body::Ping(u64::from_be_bytes(array(&mut input)?)),
            5 => Body::Pong(u64::from_be_bytes(array(&mut input)?)),
            6 => Body::Reset,
            7 => {
                let [endpoint] = array(&mut input)?;
                let status = i32::from_be_bytes(array(&mut input)?);
                check_ahead(endpoint, status, input.len())?;
                return Ok(Body::ReadAhead {
                    endpoint,
                    status,
                    data: input.to_vec(),
                });
            }
            _ => return Err(invalid("unknown USB record")),
        };
        if !input.is_empty() {
            return Err(invalid("trailing USB record bytes"));
        }
        Ok(body)
    }
}

/// The caller supplies the negotiated codec and whether the active endpoint is Bulk.
pub async fn write_frame<W: AsyncWrite + Unpin + ?Sized>(
    w: &mut W,
    frame: &Frame,
    lz4: bool,
    bulk: bool,
) -> io::Result<()> {
    let (kind, mut body) = frame.body.encode()?;
    let decoded = body.len();
    check_record(kind, frame.device_id, frame.generation, decoded)?;
    if lz4 && bulk && frame.body.compressible() {
        let compressed = lz4_flex::block::compress(&body);
        if compressed.len() < decoded {
            body = compressed;
        }
    }
    let mut header = [0; HEADER];
    header[..5].copy_from_slice(PREFIX);
    header[5] = kind;
    header[7] = u8::from(body.len() < decoded);
    header[8..16].copy_from_slice(&frame.device_id.to_be_bytes());
    header[16..20].copy_from_slice(&frame.generation.to_be_bytes());
    header[20..24].copy_from_slice(&(body.len() as u32).to_be_bytes());
    header[24..].copy_from_slice(&(decoded as u32).to_be_bytes());
    w.write_all(&header).await?;
    w.write_all(&body).await?;
    w.flush().await
}

/// The boolean indicates compression. Check it against the active Bulk endpoint
/// mapping before forwarding a record. Cancellation requires closing the stream.
pub async fn read_frame<R: AsyncRead + Unpin + ?Sized>(
    r: &mut R,
    lz4: bool,
) -> io::Result<(Frame, bool)> {
    let mut header = [0; HEADER];
    r.read_exact(&mut header).await?;
    if !header.starts_with(PREFIX) {
        return Err(invalid("invalid USB tunnel magic or version"));
    }
    let kind = header[5];
    let flags = u16::from_be_bytes([header[6], header[7]]);
    let mut fields = &header[8..];
    let device_id = u64::from_be_bytes(array(&mut fields)?);
    let generation = u32::from_be_bytes(array(&mut fields)?);
    let wire = u32::from_be_bytes(array(&mut fields)?) as usize;
    let decoded = u32::from_be_bytes(array(&mut fields)?) as usize;
    check_record(kind, device_id, generation, decoded)?;
    let compressed = match flags {
        0 if wire == decoded => false,
        1 if lz4 && matches!(kind, 3 | 7) && wire != 0 && wire < decoded && decoded > 128 => true,
        _ => return Err(invalid("invalid USB tunnel flags or wire length")),
    };
    let mut buf = vec![0; wire];
    r.read_exact(&mut buf).await?;
    if compressed {
        let mut out = vec![0; decoded];
        let written = lz4_flex::block::decompress_into(&buf, &mut out)
            .map_err(|_| invalid("invalid LZ4 block"))?;
        if written != decoded {
            return Err(invalid("incorrect LZ4 decoded length"));
        }
        buf = out;
    }
    let body = Body::decode(kind, &buf)?;
    if compressed && !body.compressible() {
        return Err(invalid("disallowed compressed USB payload"));
    }
    Ok((
        Frame {
            device_id,
            generation,
            body,
        },
        compressed,
    ))
}
