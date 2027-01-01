use super::*;
use std::{
    collections::HashMap,
    sync::{mpsc, Arc, Mutex},
};
use tokio::{sync::oneshot, time};
use usb_tunnel_platform::{Approval, Attached, Backend, Captured, Lease};

async fn reply(stream: &mut BoxStream) -> io::Result<Reply> {
    match receive(stream).await? {
        Reply::Error(message) => Err(io::Error::other(message)),
        response => Ok(response),
    }
}

async fn ok(stream: &mut BoxStream) -> io::Result<()> {
    match reply(stream).await? {
        Reply::Ok => Ok(()),
        _ => Err(invalid()),
    }
}

pub(crate) async fn ping() -> io::Result<()> {
    ping_service(auth::connect().await?).await
}

async fn ping_service(mut stream: BoxStream) -> io::Result<()> {
    send(&mut stream, &Request::Ping).await?;
    ok(&mut stream).await
}

pub async fn capabilities() -> io::Result<(bool, bool)> {
    let mut stream = auth::connect().await?;
    send(&mut stream, &Request::SessionCapabilities).await?;
    match reply(&mut stream).await? {
        Reply::Capabilities(export, import) => Ok((export, import)),
        _ => Err(invalid()),
    }
}

#[derive(Hash, PartialEq, Eq)]
enum Key {
    Export(String),
    Import(u64),
}

type Channel = Arc<Mutex<Option<BoxStream>>>;

pub struct Broker {
    peer: String,
    channels: Mutex<HashMap<Key, Channel>>,
}

impl Broker {
    pub fn new(peer: String) -> Self {
        Self {
            peer,
            channels: Mutex::default(),
        }
    }

    async fn approve(&self, key: Key, request: Request) -> io::Result<()> {
        let mut stream = auth::connect().await?;
        send(&mut stream, &request).await?;
        ok(&mut stream).await?;
        self.install(key, stream)
    }

    fn install(&self, key: Key, stream: BoxStream) -> io::Result<()> {
        let mut channels = self.channels.lock().unwrap();
        if channels.len() >= 64 || channels.contains_key(&key) {
            return Err(denied());
        }
        channels.insert(key, Arc::new(Mutex::new(Some(stream))));
        Ok(())
    }

    pub async fn approve_export(&self, device: &DeviceInfo, approval: &Approval) -> io::Result<()> {
        approval.check(device)?;
        self.approve(
            Key::Export(device.port.clone()),
            Request::AuthorizeExport {
                peer: self.peer.clone(),
                id: device.id.clone(),
                warnings: mask(&approval.warnings),
                rtt: approval.context.rtt,
                importer_macos: approval.context.importer_macos,
            },
        )
        .await
    }

    pub async fn approve_import(&self, device: &Device, context: PolicyContext) -> io::Result<()> {
        self.approve(
            Key::Import(device.device_id),
            Request::AuthorizeImport {
                peer: self.peer.clone(),
                device: device.into(),
                rtt: context.rtt,
            },
        )
        .await
    }

    pub fn revoke_export(&self, port: &str) {
        self.channels
            .lock()
            .unwrap()
            .remove(&Key::Export(port.to_owned()));
    }

    pub fn revoke_import(&self, device_id: u64) {
        self.channels
            .lock()
            .unwrap()
            .remove(&Key::Import(device_id));
    }

    fn take(&self, key: Key) -> io::Result<(Channel, BoxStream)> {
        let channel = self
            .channels
            .lock()
            .unwrap()
            .get(&key)
            .cloned()
            .ok_or_else(denied)?;
        let stream = channel.lock().unwrap().take().ok_or_else(denied)?;
        Ok((channel, stream))
    }
}

async fn data(control: &mut BoxStream) -> io::Result<BoxStream> {
    let Reply::Channel(ticket) = reply(control).await? else {
        return Err(invalid());
    };
    let mut stream = auth::connect().await?;
    send(&mut stream, &Request::Data(ticket)).await?;
    ok(control).await?;
    Ok(stream)
}

// The native Lease API runs this callback on a dedicated restoration thread.
// Keep all async I/O on the owning session runtime.
fn lease(channel: Channel, mut control: BoxStream) -> Lease {
    let (stop, mut stopped) = oneshot::channel();
    let (finished, result) = mpsc::sync_channel(1);
    let channel = Arc::downgrade(&channel);
    tokio::spawn(async move {
        let task = async {
            let mut tick = time::interval(Duration::from_secs(1));
            tick.set_missed_tick_behavior(time::MissedTickBehavior::Skip);
            loop {
                tokio::select! {
                    biased;
                    _ = &mut stopped => break,
                    _ = tick.tick() => {
                        if channel.strong_count() == 0 {
                            break;
                        }
                        time::timeout(DEADLINE, control.write_u8(1)).await??;
                    }
                }
            }
            control.write_u8(0).await?;
            ok(&mut control).await?;
            if let Some(channel) = channel.upgrade() {
                *channel.lock().unwrap() = Some(control);
            }
            Ok(())
        };
        if finished.send(task.await).is_err() {
            log::trace!("USB lease observer closed");
        }
    });
    Lease::new(move || {
        let _ = stop.send(());
        result
            .recv_timeout(Duration::from_secs(2))
            .map_err(io::Error::other)?
    })
}

#[async_trait::async_trait]
impl Backend for Broker {
    #[cfg(windows)]
    fn uses_ude_relay(&self) -> bool {
        true
    }

    async fn enumerate(&self) -> io::Result<Vec<DeviceInfo>> {
        let mut stream = auth::connect().await?;
        send(&mut stream, &Request::Enumerate).await?;
        match reply(&mut stream).await? {
            Reply::Devices(devices) => Ok(devices.into_iter().map(DeviceInfo::from).collect()),
            _ => Err(invalid()),
        }
    }

    async fn capture(&self, device: &DeviceInfo, approval: &Approval) -> io::Result<Captured> {
        approval.check(device)?;
        let (channel, mut control) = self.take(Key::Export(device.port.clone()))?;
        send(
            &mut control,
            &Request::Capture(device.id.clone(), approval.context.rtt),
        )
        .await?;
        let stream = data(&mut control).await?;
        let snapshot = read_snapshot(&mut control).await?;
        Ok(Captured {
            stream,
            snapshot,
            lease: lease(channel, control),
        })
    }

    async fn attach(&self, _: &DescriptorSnapshot) -> io::Result<Attached> {
        Err(denied())
    }

    async fn attach_approved(
        &self,
        snapshot: &DescriptorSnapshot,
        device: &Device,
    ) -> io::Result<Attached> {
        let (channel, mut control) = self.take(Key::Import(device.device_id))?;
        send(&mut control, &Request::Attach(device.into())).await?;
        send_snapshot(&mut control, snapshot.clone()).await?;
        let stream = data(&mut control).await?;
        Ok(Attached {
            stream,
            lease: lease(channel, control),
        })
    }

    async fn wait_for_arrival(&self, port: &str) -> io::Result<DeviceInfo> {
        let (channel, mut control) = self.take(Key::Export(port.to_owned()))?;
        send(&mut control, &Request::Arrival).await?;
        let Reply::Devices(mut devices) = reply(&mut control).await? else {
            return Err(invalid());
        };
        let device = devices
            .pop()
            .filter(|d| d.port == port)
            .ok_or_else(denied)?;
        *channel.lock().unwrap() = Some(control);
        Ok(device.into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn login_needs_a_broker_ack_without_probing_drivers() {
        for response in [Reply::Ok, Reply::Error("denied".into())] {
            let (client, server) = tokio::io::duplex(64);
            let mut server: BoxStream = Box::new(server);
            let (result, ()) = tokio::join!(ping_service(Box::new(client)), async {
                assert!(matches!(receive(&mut server).await.unwrap(), Request::Ping));
                send(&mut server, &response).await.unwrap();
            });
            assert_eq!(result.is_ok(), matches!(response, Reply::Ok));
        }
    }
}
