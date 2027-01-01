//! Windows 10/11. See windows/README.md for the paired driver packages.
mod devices;
mod export;
mod import;
mod network;

use crate::{blocking, Approval, Attached, Backend, Captured, DeviceInfo};
use std::{io, time::Duration};
use usb_tunnel_proto::DescriptorSnapshot;

#[derive(Default)]
pub struct WindowsBackend;

impl WindowsBackend {
    /// Read-only readiness probes for the export service and UDE importer.
    pub async fn capabilities() -> (bool, bool) {
        let export = tokio::time::timeout(Duration::from_secs(1), export::connect()).await;
        let import = blocking(import::available).await;
        (matches!(export, Ok(Ok(_))), matches!(import, Ok(true)))
    }
}

#[async_trait::async_trait]
impl Backend for WindowsBackend {
    fn uses_ude_relay(&self) -> bool {
        true
    }

    async fn enumerate(&self) -> io::Result<Vec<DeviceInfo>> {
        blocking(|| devices::enumerate(None)).await
    }

    async fn capture(&self, device: &DeviceInfo, approval: &Approval) -> io::Result<Captured> {
        approval.check(device)?;
        tokio::time::timeout(Duration::from_secs(10), export::capture(device, approval)).await?
    }

    async fn attach(&self, snapshot: &DescriptorSnapshot) -> io::Result<Attached> {
        snapshot.validate()?;
        tokio::time::timeout(Duration::from_millis(2400), import::attach(snapshot)).await?
    }

    async fn wait_for_arrival(&self, port: &str) -> io::Result<DeviceInfo> {
        let _registration = devices::Registration::new()?;
        loop {
            let changed = devices::ARRIVAL.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            let port = port.to_owned();
            let mut matches = blocking(move || devices::enumerate(Some(&port))).await?;
            if let Some(device) = matches.pop() {
                if !crate::arrival::pending(&device.facts, false) {
                    return Ok(device);
                }
            }
            // Device interfaces can arrive before their HID collections are ready.
            tokio::select! {
                _ = changed => (),
                _ = tokio::time::sleep(Duration::from_millis(200)) => (),
            }
        }
    }
}

fn invalid(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain([0]).collect()
}

fn win32(status: u32) -> io::Result<()> {
    if status == 0 {
        Ok(())
    } else {
        Err(io::Error::from_raw_os_error(status as i32))
    }
}
