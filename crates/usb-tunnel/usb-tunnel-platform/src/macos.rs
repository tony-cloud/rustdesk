use crate::{blocking, Approval, Attached, Backend, Captured, DeviceInfo};
use std::{io, sync::OnceLock, time::Duration};
use tokio::sync::watch;
use usb_tunnel_proto::DescriptorSnapshot;

mod controller;
mod host;
mod inventory;

#[derive(Default)]
pub struct MacBackend {
    arrivals: OnceLock<watch::Receiver<bool>>,
}

impl MacBackend {
    pub fn import_available() -> bool {
        controller::import_available()
    }

    async fn monitor(&self) -> io::Result<watch::Receiver<bool>> {
        let mut events = self.arrivals.get_or_init(inventory::monitor).clone();
        if !*events.borrow_and_update() {
            events.changed().await.map_err(io::Error::other)?;
        }
        events.has_changed().map_err(io::Error::other)?;
        Ok(events)
    }
}

fn location(port: &str) -> io::Result<u32> {
    u32::from_str_radix(port, 16)
        .ok()
        .filter(|&n| n != 0 && format!("{n:08x}") == port)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "invalid USB location ID"))
}

#[async_trait::async_trait]
impl Backend for MacBackend {
    async fn enumerate(&self) -> io::Result<Vec<DeviceInfo>> {
        blocking(|| {
            Ok(inventory::records(0, 0)?
                .into_iter()
                .map(|r| r.info)
                .collect())
        })
        .await
    }

    async fn capture(&self, device: &DeviceInfo, approval: &Approval) -> io::Result<Captured> {
        let id = device
            .id
            .parse::<u64>()
            .ok()
            .filter(|&n| n != 0)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "invalid IORegistry ID"))?;
        let port = location(&device.port)?;
        self.monitor().await?;
        let expected = device.clone();
        let approval = approval.clone();
        let (liveness, active) = tokio::sync::oneshot::channel();
        let result = blocking(move || {
            let record = inventory::records(id, port)?.pop().ok_or_else(|| {
                io::Error::new(io::ErrorKind::NotFound, "USB device disconnected")
            })?;
            approval.check_fresh(&expected, &record.info)?;
            host::capture(id, record, &expected, &approval, liveness)
        })
        .await;
        drop(active);
        result
    }

    async fn attach(&self, snapshot: &DescriptorSnapshot) -> io::Result<Attached> {
        snapshot.validate()?;
        controller::attach(snapshot).await
    }

    async fn wait_for_arrival(&self, port: &str) -> io::Result<DeviceInfo> {
        let location = location(port)?;
        let mut events = self.monitor().await?;
        loop {
            let record = match blocking(move || inventory::records(0, location)).await {
                Ok(mut records) => records.pop(),
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => None,
                Err(e) => return Err(e),
            };
            if let Some(record) = record {
                let snapshot = &record.snapshot;
                let missing_config = snapshot
                    .get(1, 0, 0)
                    .and_then(|header| header.get(17))
                    .is_some_and(|&count| (0..count).any(|i| snapshot.get(2, i, 0).is_none()));
                if !crate::arrival::pending(&record.info.facts, missing_config) {
                    return Ok(record.info);
                }
            }
            // IOKit may publish HID collections without another device arrival.
            tokio::select! {
                result = events.changed() => result.map_err(io::Error::other)?,
                _ = tokio::time::sleep(Duration::from_millis(200)) => (),
            }
        }
    }
}
