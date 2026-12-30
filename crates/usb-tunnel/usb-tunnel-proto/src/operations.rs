use crate::{invalid, DescriptorSnapshot};
use std::io;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

const MAX_DEVICES: usize = 256;
const VERSION: u16 = 0x0111;
const IMPORT: u16 = 3;
const DEVLIST: u16 = 5;
const REQ_IMPORT: u16 = 0x8003;
const REQ_DEVLIST: u16 = 0x8005;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Operation {
    DevList,
    Import(String),
    Devices(Vec<UsbDevice>),
    Imported(UsbDevice),
    ImportError(u32),
    DevListError(u32),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UsbDevice {
    pub path: String,
    pub busid: String,
    pub busnum: u32,
    pub devnum: u32,
    pub speed: u32,
    pub vid: u16,
    pub pid: u16,
    pub bcd_device: u16,
    pub class: u8,
    pub subclass: u8,
    pub protocol: u8,
    pub configuration: u8,
    pub num_configurations: u8,
    pub num_interfaces: u8,
    /// Class, subclass and protocol triples occur only in DEVLIST responses.
    pub interfaces: Vec<[u8; 3]>,
}

fn fixed<const N: usize>(s: &str) -> io::Result<[u8; N]> {
    if s.len() >= N || s.contains('\0') || (N == 32 && s.is_empty()) {
        return Err(invalid("invalid USB/IP string"));
    }
    let mut bytes = [0; N];
    bytes[..s.len()].copy_from_slice(s.as_bytes());
    Ok(bytes)
}

async fn string<const N: usize>(r: &mut (impl AsyncRead + Unpin + ?Sized)) -> io::Result<String> {
    let mut bytes = [0; N];
    r.read_exact(&mut bytes).await?;
    let end = bytes
        .iter()
        .position(|&b| b == 0)
        .ok_or_else(|| invalid("unterminated USB/IP string"))?;
    if (N == 32 && end == 0) || bytes[end..].iter().any(|&b| b != 0) {
        return Err(invalid("invalid USB/IP string padding"));
    }
    std::str::from_utf8(&bytes[..end])
        .map(str::to_owned)
        .map_err(|_| invalid("invalid USB/IP UTF-8"))
}

impl UsbDevice {
    pub fn from_snapshot(busid: &str, snapshot: &DescriptorSnapshot) -> io::Result<Self> {
        fixed::<32>(busid)?;
        let interfaces = snapshot.interfaces()?;
        let dev = snapshot
            .get(1, 0, 0)
            .ok_or_else(|| invalid("missing device descriptor"))?;
        let cfg = snapshot
            .get(2, 0, 0)
            .ok_or_else(|| invalid("missing USB configuration"))?;
        let (vid, pid) = snapshot.vid_pid()?;
        Ok(Self {
            path: format!("/sys/bus/usb/devices/{busid}"),
            busid: busid.to_owned(),
            busnum: snapshot.devid >> 16,
            devnum: snapshot.devid & 0xffff,
            speed: snapshot.speed,
            vid,
            pid,
            bcd_device: u16::from_le_bytes([dev[12], dev[13]]),
            class: dev[4],
            subclass: dev[5],
            protocol: dev[6],
            configuration: cfg[5],
            num_configurations: dev[17],
            num_interfaces: cfg[4],
            interfaces: interfaces
                .iter()
                .filter(|i| i.configuration == cfg[5] && i.alternate == 0)
                .map(|i| [i.class, i.subclass, i.protocol])
                .collect(),
        })
    }

    fn check(&self) -> io::Result<()> {
        if self.busnum > 0xffff || self.devnum > 0xffff || !(1..=6).contains(&self.speed) {
            return Err(invalid("invalid USB/IP device identity or speed"));
        }
        Ok(())
    }

    fn encode(&self, out: &mut Vec<u8>, list: bool) -> io::Result<()> {
        self.check()?;
        out.extend_from_slice(&fixed::<256>(&self.path)?);
        out.extend_from_slice(&fixed::<32>(&self.busid)?);
        for n in [self.busnum, self.devnum, self.speed] {
            out.extend_from_slice(&n.to_be_bytes());
        }
        for n in [self.vid, self.pid, self.bcd_device] {
            out.extend_from_slice(&n.to_be_bytes());
        }
        out.extend_from_slice(&[
            self.class,
            self.subclass,
            self.protocol,
            self.configuration,
            self.num_configurations,
            self.num_interfaces,
        ]);
        if list {
            if self.interfaces.len() != self.num_interfaces as usize {
                return Err(invalid("USB/IP interface count mismatch"));
            }
            for interface in &self.interfaces {
                out.extend_from_slice(interface);
                out.push(0);
            }
        }
        Ok(())
    }

    async fn read(r: &mut (impl AsyncRead + Unpin + ?Sized), list: bool) -> io::Result<Self> {
        let mut dev = Self {
            path: string::<256>(r).await?,
            busid: string::<32>(r).await?,
            busnum: r.read_u32().await?,
            devnum: r.read_u32().await?,
            speed: r.read_u32().await?,
            vid: r.read_u16().await?,
            pid: r.read_u16().await?,
            bcd_device: r.read_u16().await?,
            class: r.read_u8().await?,
            subclass: r.read_u8().await?,
            protocol: r.read_u8().await?,
            configuration: r.read_u8().await?,
            num_configurations: r.read_u8().await?,
            num_interfaces: r.read_u8().await?,
            interfaces: Vec::new(),
        };
        dev.check()?;
        if list {
            for _ in 0..dev.num_interfaces {
                let mut bytes = [0; 3];
                r.read_exact(&mut bytes).await?;
                if r.read_u8().await? != 0 {
                    return Err(invalid("invalid USB/IP interface padding"));
                }
                dev.interfaces.push(bytes);
            }
        }
        Ok(dev)
    }
}

pub async fn read_operation<R: AsyncRead + Unpin + ?Sized>(r: &mut R) -> io::Result<Operation> {
    if r.read_u16().await? != VERSION {
        return Err(invalid("unsupported USB/IP version"));
    }
    match (r.read_u16().await?, r.read_u32().await?) {
        (REQ_IMPORT, 0) => Ok(Operation::Import(string::<32>(r).await?)),
        (REQ_DEVLIST, 0) => Ok(Operation::DevList),
        (IMPORT, 0) => Ok(Operation::Imported(UsbDevice::read(r, false).await?)),
        (DEVLIST, 0) => {
            let count = r.read_u32().await? as usize;
            if count > MAX_DEVICES {
                return Err(invalid("too many USB/IP devices"));
            }
            let mut devices = Vec::with_capacity(count);
            for _ in 0..count {
                devices.push(UsbDevice::read(r, true).await?);
            }
            Ok(Operation::Devices(devices))
        }
        (IMPORT, status) => Ok(Operation::ImportError(status)),
        (DEVLIST, status) => Ok(Operation::DevListError(status)),
        _ => Err(invalid("invalid USB/IP operation")),
    }
}

pub async fn write_operation<W: AsyncWrite + Unpin + ?Sized>(
    w: &mut W,
    op: &Operation,
) -> io::Result<()> {
    let (code, status) = match op {
        Operation::DevList => (REQ_DEVLIST, 0),
        Operation::Import(_) => (REQ_IMPORT, 0),
        Operation::Devices(_) => (DEVLIST, 0),
        Operation::Imported(_) => (IMPORT, 0),
        Operation::ImportError(n) if *n != 0 => (IMPORT, *n),
        Operation::DevListError(n) if *n != 0 => (DEVLIST, *n),
        _ => return Err(invalid("invalid USB/IP failure status")),
    };
    let mut buf = Vec::new();
    buf.extend_from_slice(&VERSION.to_be_bytes());
    buf.extend_from_slice(&code.to_be_bytes());
    buf.extend_from_slice(&status.to_be_bytes());
    match op {
        Operation::Import(busid) => buf.extend_from_slice(&fixed::<32>(busid)?),
        Operation::Imported(dev) => dev.encode(&mut buf, false)?,
        Operation::Devices(devices) => {
            if devices.len() > MAX_DEVICES {
                return Err(invalid("too many USB/IP devices"));
            }
            buf.extend_from_slice(&(devices.len() as u32).to_be_bytes());
            for dev in devices {
                dev.encode(&mut buf, true)?;
            }
        }
        _ => {}
    }
    w.write_all(&buf).await?;
    w.flush().await
}
