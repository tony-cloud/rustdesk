#![forbid(unsafe_code)]

mod control;
mod descriptors;
mod frame;
mod operations;
mod urb;

use std::io;
use tokio::io::{AsyncRead, AsyncWrite};

pub use frame::{read_frame, write_frame};
pub use operations::*;
pub use urb::{read_command, read_reply, write_urb, Pending};

pub trait TunnelStream: AsyncRead + AsyncWrite + Unpin + Send + 'static {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send + 'static> TunnelStream for T {}
pub type BoxStream = Box<dyn TunnelStream>;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum StreamRole {
    Control,
    Data { device_id: u64, generation: u32 },
}

#[async_trait::async_trait]
pub trait StreamProvider: Send + Sync {
    async fn open(&self, role: StreamRole) -> io::Result<BoxStream>;
    async fn accept(&self, role: StreamRole) -> io::Result<BoxStream>;
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DescriptorSnapshot {
    pub devid: u32,
    pub speed: u32,
    pub descriptors: Vec<Descriptor>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Descriptor {
    pub kind: u8,
    pub index: u8,
    pub w_index: u16,
    pub data: Vec<u8>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Interface {
    pub configuration: u8,
    pub number: u8,
    pub alternate: u8,
    pub class: u8,
    pub subclass: u8,
    pub protocol: u8,
    pub endpoints: Vec<Endpoint>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Endpoint {
    pub address: u8,
    pub attributes: u8,
    pub max_packet_size: u16,
    pub interval: u8,
}

pub const CMD_SUBMIT: u32 = 1;
pub const CMD_UNLINK: u32 = 2;
pub const RET_SUBMIT: u32 = 3;
pub const RET_UNLINK: u32 = 4;
pub const DIR_IN: u32 = 1;
pub const DIR_OUT: u32 = 0;
pub const MAX_DATA: usize = 4 * 1024 * 1024;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Urb {
    pub command: u32,
    pub seqnum: u32,
    pub devid: u32,
    pub direction: u32,
    pub ep: u32,
    pub transfer_flags: u32,
    /// Requested length on submit and actual length on completion.
    pub length: u32,
    pub start_frame: i32,
    pub interval: i32,
    pub setup: [u8; 8],
    pub status: i32,
    pub error_count: i32,
    pub unlink_seqnum: u32,
    pub data: Vec<u8>,
    pub iso: Vec<IsoPacket>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct IsoPacket {
    pub offset: u32,
    pub length: u32,
    pub actual_length: u32,
    pub status: i32,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Frame {
    pub device_id: u64,
    pub generation: u32,
    pub body: Body,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Body {
    Control(Control),
    Snapshot(DescriptorSnapshot),
    Urb(Urb),
    Ping(u64),
    Pong(u64),
    Reset,
    ReadAhead {
        endpoint: u8,
        status: i32,
        data: Vec<u8>,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Platform {
    Linux,
    Windows,
    MacOS,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Control {
    pub request_id: u64,
    pub op: Op,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Op {
    Hello {
        version: u8,
        platform: Platform,
        export: bool,
        import: bool,
        lz4: bool,
    },
    List,
    Devices(Vec<Device>),
    Offer(Device),
    OfferWithSquelch {
        device: Device,
        squelch: bool,
    },
    Request {
        device_id: u64,
        generation: u32,
    },
    Accept {
        device_id: u64,
        generation: u32,
    },
    Reject {
        device_id: u64,
        generation: u32,
    },
    Detach {
        device_id: u64,
        generation: u32,
    },
    Ack,
    Error {
        code: u16,
        message: String,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Device {
    pub device_id: u64,
    pub generation: u32,
    pub label: String,
    pub vid: u16,
    pub pid: u16,
    pub warnings: u32,
}

fn invalid(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

#[cfg(test)]
mod tests;
