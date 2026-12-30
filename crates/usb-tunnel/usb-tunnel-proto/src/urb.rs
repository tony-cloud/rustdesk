use crate::{
    invalid, IsoPacket, Urb, CMD_SUBMIT, CMD_UNLINK, DIR_IN, DIR_OUT, MAX_DATA, RET_SUBMIT,
    RET_UNLINK,
};
use std::io;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

const HEADER: usize = 48;
const ISO_SIZE: usize = 16;
const MAX_PACKETS: usize = 1024;

/// Retain only the request metadata needed to interpret and validate a reply.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Pending {
    pub command: u32,
    pub seqnum: u32,
    pub devid: u32,
    pub direction: u32,
    pub ep: u32,
    pub length: u32,
    pub unlink_seqnum: u32,
    pub iso: Vec<IsoPacket>,
}

impl From<&Urb> for Pending {
    fn from(u: &Urb) -> Self {
        Self {
            command: u.command,
            seqnum: u.seqnum,
            devid: u.devid,
            direction: u.direction,
            ep: u.ep,
            length: u.length,
            unlink_seqnum: u.unlink_seqnum,
            iso: u.iso.clone(),
        }
    }
}

impl Pending {
    pub fn completion(&self, status: i32, data: Vec<u8>) -> Urb {
        let mut iso = self.iso.clone();
        for packet in &mut iso {
            packet.status = status;
            packet.actual_length = if status == 0 { packet.length } else { 0 };
        }
        Urb {
            command: if self.command == CMD_UNLINK {
                RET_UNLINK
            } else {
                RET_SUBMIT
            },
            seqnum: self.seqnum,
            devid: self.devid,
            direction: self.direction,
            ep: self.ep,
            length: if self.direction == DIR_OUT && status == 0 {
                self.length
            } else {
                data.len() as u32
            },
            status,
            data,
            error_count: if status == 0 { 0 } else { iso.len() as i32 },
            iso,
            ..Urb::default()
        }
    }
}

fn word(bytes: &[u8], offset: usize) -> u32 {
    u32::from_be_bytes([
        bytes[offset],
        bytes[offset + 1],
        bytes[offset + 2],
        bytes[offset + 3],
    ])
}

fn check_status(status: i32) -> io::Result<()> {
    if !(-4095..=0).contains(&status) {
        return Err(invalid("invalid USB/IP status"));
    }
    Ok(())
}

impl Urb {
    pub fn endpoint(&self) -> u8 {
        self.ep as u8 | if self.direction == DIR_IN { 0x80 } else { 0 }
    }

    pub fn completion(&self, status: i32, data: Vec<u8>) -> Urb {
        Pending::from(self).completion(status, data)
    }

    fn payload_len(&self) -> usize {
        match (self.command, self.direction) {
            (CMD_SUBMIT, DIR_OUT) | (RET_SUBMIT, DIR_IN) => self.length as usize,
            _ => 0,
        }
    }

    fn check_header(&self, packets: usize) -> io::Result<()> {
        if self.direction > 1
            || self.ep > 15
            || packets > MAX_PACKETS
            || self.length as usize > MAX_DATA - HEADER - packets * ISO_SIZE
        {
            return Err(invalid("invalid USB/IP endpoint or length"));
        }
        check_status(self.status)?;
        match self.command {
            CMD_SUBMIT => {
                if self.ep == 0
                    && (packets != 0
                        || u16::from_le_bytes([self.setup[6], self.setup[7]]) as u32 != self.length
                        || (self.length != 0 && u32::from(self.setup[0] >> 7) != self.direction))
                {
                    return Err(invalid("inconsistent control transfer"));
                }
            }
            RET_SUBMIT if self.error_count >= 0 && self.error_count as usize <= packets => {}
            CMD_UNLINK | RET_UNLINK if self.length == 0 && packets == 0 => {}
            _ => return Err(invalid("invalid USB/IP command or packet count")),
        }
        Ok(())
    }

    pub fn validate(&self) -> io::Result<()> {
        self.check_header(self.iso.len())?;
        if self.payload_len() != self.data.len() {
            return Err(invalid("incorrect USB/IP payload size"));
        }
        let mut actual = 0u32;
        let mut end = 0;
        for p in &self.iso {
            check_status(p.status)?;
            if p.offset < end || p.actual_length > p.length {
                return Err(invalid("invalid ISO packet range"));
            }
            end = p
                .offset
                .checked_add(p.length)
                .ok_or_else(|| invalid("ISO offset overflow"))?;
            if end as usize > MAX_DATA || (self.command == CMD_SUBMIT && end > self.length) {
                return Err(invalid("ISO packet exceeds buffer"));
            }
            actual += p.actual_length;
        }
        if self.command == RET_SUBMIT && !self.iso.is_empty() && actual != self.length {
            return Err(invalid("incorrect ISO completion length"));
        }
        Ok(())
    }

    fn check_pending(&self, req: &Pending, packets: usize) -> io::Result<()> {
        if !matches!(
            (req.command, self.command),
            (CMD_SUBMIT, RET_SUBMIT) | (CMD_UNLINK, RET_UNLINK)
        ) || self.seqnum != req.seqnum
            || self.direction != req.direction
            || self.ep != req.ep
            || self.devid != req.devid
            || self.length > req.length
            || packets != req.iso.len()
        {
            return Err(invalid("USB/IP reply does not match request"));
        }
        Ok(())
    }

    pub fn validate_reply(&self, req: &Pending) -> io::Result<()> {
        self.validate()?;
        self.check_pending(req, self.iso.len())?;
        for (reply, request) in self.iso.iter().zip(&req.iso) {
            if reply.offset != request.offset || reply.length != request.length {
                return Err(invalid("ISO reply changed packet layout"));
            }
        }
        Ok(())
    }

    pub(crate) fn encode(&self, local: bool) -> io::Result<Vec<u8>> {
        self.validate()?;
        let mut buf = Vec::with_capacity(HEADER + self.data.len() + self.iso.len() * ISO_SIZE);
        let mut fields = [0u32; 12];
        fields[0] = self.command;
        fields[1] = self.seqnum;
        // Local USB/IP replies omit routing fields. WAN replies carry them so a
        // record can be parsed before the pending map is consulted.
        if !local || self.command == CMD_SUBMIT {
            fields[2..5].copy_from_slice(&[self.devid, self.direction, self.ep]);
        } else if self.command == CMD_UNLINK {
            fields[2] = self.devid;
        }
        match self.command {
            CMD_SUBMIT | RET_SUBMIT => {
                fields[5] = if self.command == CMD_SUBMIT {
                    self.transfer_flags
                } else {
                    self.status as u32
                };
                fields[6] = self.length;
                fields[7] = self.start_frame as u32;
                fields[8] = self.iso.len() as u32;
                fields[9] = if self.command == CMD_SUBMIT {
                    self.interval as u32
                } else {
                    self.error_count as u32
                };
            }
            CMD_UNLINK => fields[5] = self.unlink_seqnum,
            RET_UNLINK => fields[5] = self.status as u32,
            _ => return Err(invalid("unknown USB/IP command")),
        }
        for field in fields {
            buf.extend_from_slice(&field.to_be_bytes());
        }
        if self.command == CMD_SUBMIT {
            buf[40..48].copy_from_slice(&self.setup);
        }
        buf.extend_from_slice(&self.data);
        for p in &self.iso {
            for n in [p.offset, p.length, p.actual_length, p.status as u32] {
                buf.extend_from_slice(&n.to_be_bytes());
            }
        }
        Ok(buf)
    }

    fn header(buf: &[u8]) -> io::Result<(Urb, usize)> {
        if buf.len() < HEADER {
            return Err(invalid("short USB/IP header"));
        }
        let mut u = Urb {
            command: word(buf, 0),
            seqnum: word(buf, 4),
            devid: word(buf, 8),
            direction: word(buf, 12),
            ep: word(buf, 16),
            ..Urb::default()
        };
        let mut packets = 0;
        let padding = match u.command {
            RET_SUBMIT => 40,
            CMD_UNLINK | RET_UNLINK => 24,
            _ => HEADER,
        };
        if buf[padding..HEADER].iter().any(|&b| b != 0) {
            return Err(invalid("invalid USB/IP padding"));
        }
        match u.command {
            CMD_SUBMIT | RET_SUBMIT => {
                u.length = word(buf, 24);
                u.start_frame = word(buf, 28) as i32;
                packets = match word(buf, 32) {
                    u32::MAX => 0,
                    n => n as usize,
                };
                if u.command == CMD_SUBMIT {
                    u.transfer_flags = word(buf, 20);
                    u.interval = word(buf, 36) as i32;
                    u.setup.copy_from_slice(&buf[40..48]);
                } else {
                    u.status = word(buf, 20) as i32;
                    u.error_count = word(buf, 36) as i32;
                }
            }
            CMD_UNLINK => u.unlink_seqnum = word(buf, 20),
            RET_UNLINK => u.status = word(buf, 20) as i32,
            _ => return Err(invalid("unknown USB/IP command")),
        }
        u.check_header(packets)?;
        Ok((u, packets))
    }

    fn finish(mut self, tail: &[u8], packets: usize) -> io::Result<Self> {
        let n = self.payload_len();
        if tail.len() != n + packets * ISO_SIZE {
            return Err(invalid("incorrect USB/IP record size"));
        }
        self.data.extend_from_slice(&tail[..n]);
        for buf in tail[n..].chunks_exact(ISO_SIZE) {
            self.iso.push(IsoPacket {
                offset: word(buf, 0),
                length: word(buf, 4),
                actual_length: word(buf, 8),
                status: word(buf, 12) as i32,
            });
        }
        self.validate()?;
        Ok(self)
    }

    pub(crate) fn decode(buf: &[u8]) -> io::Result<Self> {
        let (u, packets) = Self::header(buf)?;
        u.finish(&buf[HEADER..], packets)
    }
}

async fn read_local<R: AsyncRead + Unpin + ?Sized>(
    reader: &mut R,
    lookup: Option<impl FnOnce(u32) -> Option<Pending>>,
) -> io::Result<Urb> {
    let mut header = [0; HEADER];
    reader.read_exact(&mut header).await?;
    let (mut u, packets) = Urb::header(&header)?;
    let pending = match (lookup, u.command) {
        (None, CMD_SUBMIT | CMD_UNLINK) => None,
        (Some(find), RET_SUBMIT | RET_UNLINK) => {
            let req = find(u.seqnum).ok_or_else(|| invalid("unknown USB/IP reply sequence"))?;
            if (u.devid != 0 && u.devid != req.devid)
                || (u.ep != 0 && u.ep != req.ep)
                || (u.direction != 0 && u.direction != req.direction)
            {
                return Err(invalid("incorrect USB/IP reply route"));
            }
            u.devid = req.devid;
            u.direction = req.direction;
            u.ep = req.ep;
            u.check_pending(&req, packets)?;
            Some(req)
        }
        _ => return Err(invalid("unexpected USB/IP message direction")),
    };
    let mut tail = vec![0; u.payload_len() + packets * ISO_SIZE];
    reader.read_exact(&mut tail).await?;
    let u = u.finish(&tail, packets)?;
    if let Some(req) = pending {
        u.validate_reply(&req)?;
    }
    Ok(u)
}

/// Keep one reader alive for the entire record. On cancellation close the stream.
pub async fn read_command<R: AsyncRead + Unpin + ?Sized>(reader: &mut R) -> io::Result<Urb> {
    read_local(reader, None::<fn(u32) -> Option<Pending>>).await
}

pub async fn read_reply<R: AsyncRead + Unpin + ?Sized>(
    reader: &mut R,
    lookup: impl FnOnce(u32) -> Option<Pending>,
) -> io::Result<Urb> {
    read_local(reader, Some(lookup)).await
}

pub async fn write_urb<W: AsyncWrite + Unpin + ?Sized>(
    writer: &mut W,
    urb: &Urb,
) -> io::Result<()> {
    writer.write_all(&urb.encode(true)?).await?;
    writer.flush().await
}
