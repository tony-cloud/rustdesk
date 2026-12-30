//! Each local approval owns one authenticated control connection. A separate
//! single-use data connection keeps a stalled driver off the lease heartbeat.
mod auth;
mod client;
mod service;

pub(crate) use client::ping;
pub use client::{capabilities, Broker};
pub use service::{start, Service};

use rand::{rngs::OsRng, RngCore};
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use std::{io, time::Duration};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use usb_tunnel_platform::DeviceInfo;
use usb_tunnel_policy::{DeviceFacts, InterfaceFacts, NetworkFacts, PolicyContext, WarningKind};
use usb_tunnel_proto::{
    read_frame, write_frame, Body, BoxStream, DescriptorSnapshot, Device, Frame,
};
use usb_tunnel_proxy::session::{BLUETOOTH, ISOCHRONOUS, MASS_STORAGE};

const DEADLINE: Duration = Duration::from_secs(3);
const STICKY: Duration = Duration::from_secs(10);
const MAX_MESSAGE: usize = 512 * 1024;
type Token = [u8; 32];

fn token() -> io::Result<Token> {
    let mut bytes = [0; 32];
    OsRng.try_fill_bytes(&mut bytes).map_err(io::Error::other)?;
    Ok(bytes)
}

fn denied() -> io::Error {
    io::Error::new(
        io::ErrorKind::PermissionDenied,
        "USB approval expired or did not match",
    )
}

fn invalid() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, "Invalid USB service message")
}

fn mask(warnings: &[WarningKind]) -> u32 {
    warnings.iter().fold(0, |bits, w| {
        bits | match w {
            WarningKind::MassStorage => MASS_STORAGE,
            WarningKind::Bluetooth => BLUETOOTH,
            WarningKind::Isochronous => ISOCHRONOUS,
        }
    })
}

// Different request names keep older brokers and clients from silently
// applying the wrong approval rules.
#[derive(Serialize, Deserialize)]
enum Request {
    Ping,
    SessionCapabilities,
    Enumerate,
    AuthorizeExport {
        peer: String,
        id: String,
        warnings: u32,
        rtt: Duration,
        importer_macos: bool,
    },
    AuthorizeImport {
        peer: String,
        device: Offer,
        rtt: Duration,
    },
    Capture(String, Duration),
    Arrival,
    Attach(Offer),
    Data(Token),
}

#[derive(Serialize, Deserialize)]
enum Reply {
    Capabilities(bool, bool),
    Devices(Vec<Info>),
    Channel(Token),
    Ok,
    Error(String),
}

#[derive(Serialize, Deserialize)]
struct Offer {
    id: u64,
    generation: u32,
    label: String,
    vid: u16,
    pid: u16,
    warnings: u32,
}

impl From<&Device> for Offer {
    fn from(device: &Device) -> Self {
        Self {
            id: device.device_id,
            generation: device.generation,
            label: device.label.clone(),
            vid: device.vid,
            pid: device.pid,
            warnings: device.warnings,
        }
    }
}

// Keep application serialization out of the portable policy crate.
#[derive(Serialize, Deserialize)]
struct Info {
    id: String,
    port: String,
    label: String,
    vid: u16,
    pid: u16,
    class: (u8, u8, u8),
    virtual_bus: Option<bool>,
    interfaces: Vec<Interface>,
    network: [bool; 5],
}

#[derive(Serialize, Deserialize)]
struct Interface {
    #[serde(default)]
    identity: (u8, u8, u8),
    class: (u8, u8, u8),
    endpoints: Vec<u8>,
    hid: Vec<(u16, u16)>,
}

impl From<DeviceInfo> for Info {
    fn from(d: DeviceInfo) -> Self {
        let f = d.facts;
        let n = f.network;
        Self {
            id: d.id,
            port: d.port,
            label: d.label,
            vid: f.vid,
            pid: f.pid,
            class: (f.class, f.subclass, f.protocol),
            virtual_bus: f.virtual_bus,
            interfaces: f
                .interfaces
                .into_iter()
                .map(|i| Interface {
                    identity: (i.configuration, i.number, i.alternate),
                    class: (i.class, i.subclass, i.protocol),
                    endpoints: i.endpoint_attributes,
                    hid: i.hid_applications,
                })
                .collect(),
            network: [
                n.complete,
                n.is_nic,
                n.has_ip,
                n.has_route,
                n.carries_session,
            ],
        }
    }
}

impl From<Info> for DeviceInfo {
    fn from(d: Info) -> Self {
        let [complete, is_nic, has_ip, has_route, carries_session] = d.network;
        Self {
            id: d.id,
            port: d.port,
            label: d.label,
            facts: DeviceFacts {
                vid: d.vid,
                pid: d.pid,
                class: d.class.0,
                subclass: d.class.1,
                protocol: d.class.2,
                virtual_bus: d.virtual_bus,
                interfaces: d
                    .interfaces
                    .into_iter()
                    .map(|i| InterfaceFacts {
                        configuration: i.identity.0,
                        number: i.identity.1,
                        alternate: i.identity.2,
                        class: i.class.0,
                        subclass: i.class.1,
                        protocol: i.class.2,
                        endpoint_attributes: i.endpoints,
                        hid_applications: i.hid,
                    })
                    .collect(),
                network: NetworkFacts {
                    complete,
                    is_nic,
                    has_ip,
                    has_route,
                    carries_session,
                },
            },
        }
    }
}

async fn send(stream: &mut BoxStream, value: &impl Serialize) -> io::Result<()> {
    let bytes = serde_json::to_vec(value)?;
    if bytes.len() > MAX_MESSAGE {
        return Err(invalid());
    }
    stream.write_u32(bytes.len() as u32).await?;
    stream.write_all(&bytes).await
}

async fn receive<T: DeserializeOwned>(stream: &mut BoxStream) -> io::Result<T> {
    let len = stream.read_u32().await? as usize;
    if len == 0 || len > MAX_MESSAGE {
        return Err(invalid());
    }
    let mut bytes = vec![0; len];
    stream.read_exact(&mut bytes).await?;
    Ok(serde_json::from_slice(&bytes)?)
}

async fn read_snapshot(stream: &mut BoxStream) -> io::Result<DescriptorSnapshot> {
    let (frame, _) = read_frame(stream, false).await?;
    match frame {
        Frame {
            device_id: 1,
            generation: 1,
            body: Body::Snapshot(snapshot),
        } => {
            snapshot.validate()?;
            Ok(snapshot)
        }
        _ => Err(invalid()),
    }
}

async fn send_snapshot(stream: &mut BoxStream, snapshot: DescriptorSnapshot) -> io::Result<()> {
    let frame = Frame {
        device_id: 1,
        generation: 1,
        body: Body::Snapshot(snapshot),
    };
    write_frame(stream, &frame, false, false).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inventory_keeps_companion_identity_and_warns_if_it_is_missing() {
        let interface = |class, number| InterfaceFacts {
            configuration: 2,
            number,
            class,
            ..Default::default()
        };
        let device = DeviceInfo {
            id: "probe".into(),
            port: "1-1".into(),
            label: "Probe".into(),
            facts: DeviceFacts {
                interfaces: vec![interface(8, 0), interface(0xff, 1)],
                ..Default::default()
            },
        };
        let mut entry = serde_json::to_value(Info::from(device)).unwrap();
        let warnings = |entry| {
            let info = serde_json::from_value::<Info>(entry).unwrap();
            usb_tunnel_policy::descriptor_warnings(
                &DeviceInfo::from(info).facts,
                &Default::default(),
            )
        };
        assert!(warnings(entry.clone()).is_empty());
        entry["interfaces"][1]
            .as_object_mut()
            .unwrap()
            .remove("identity");
        assert_eq!(warnings(entry), [WarningKind::MassStorage]);
    }
}
