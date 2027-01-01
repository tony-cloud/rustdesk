//! Private channel between the CLI's VHCI owner and its session child.
use std::{
    io,
    net::Shutdown,
    os::unix::net::UnixStream as StdUnixStream,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{io::copy, net::UnixStream, sync::oneshot, time::timeout};
use usb_tunnel_platform::{
    descriptor_facts, native_backend, Approval, Attached, Backend, Captured, DeviceInfo, Lease,
};
use usb_tunnel_policy::{classify_incoming, PolicyContext, PolicyDecision};
use usb_tunnel_proto::{
    read_frame, write_frame, Body, Control, DescriptorSnapshot, Device, Frame, Op,
};

mod reconnect;

type Channel = Arc<Mutex<Option<(StdUnixStream, u32)>>>;

struct Import {
    channel: Channel,
    reconnect: bool,
    selector: (u16, u16),
}

pub(super) fn backend(
    socket: StdUnixStream,
    vid: u16,
    pid: u16,
    reconnect: bool,
) -> io::Result<Arc<dyn Backend>> {
    socket.set_nonblocking(true)?;
    Ok(Arc::new(Import {
        channel: Arc::new(Mutex::new(Some((socket, 1)))),
        reconnect,
        selector: (vid, pid),
    }))
}

fn denied() -> io::Error {
    io::Error::new(io::ErrorKind::PermissionDenied, "USB import not approved")
}

fn check_device(selector: (u16, u16), device: &Device, generation: u32) -> io::Result<()> {
    if (device.device_id, device.generation, device.warnings) != (1, generation, 0)
        || (device.vid, device.pid) != selector
    {
        return Err(denied());
    }
    Ok(())
}

fn check(
    selector: (u16, u16),
    device: &Device,
    snapshot: &DescriptorSnapshot,
    generation: u32,
) -> io::Result<()> {
    check_device(selector, device, generation)?;
    let facts = descriptor_facts(snapshot)?;
    // The privileged process cannot measure RTT. Require Allow even on a slow link.
    let context = PolicyContext {
        rtt: Duration::from_secs(3),
        importer_macos: false,
    };
    if (facts.vid, facts.pid) != selector
        || classify_incoming(&facts, &context) != PolicyDecision::Allow
    {
        return Err(denied());
    }
    Ok(())
}

fn control(op: Op) -> Frame {
    Frame {
        device_id: 0,
        generation: 0,
        body: Body::Control(Control { request_id: 1, op }),
    }
}

#[async_trait::async_trait]
impl Backend for Import {
    async fn enumerate(&self) -> io::Result<Vec<DeviceInfo>> {
        Err(denied())
    }

    async fn capture(&self, _: &DeviceInfo, _: &Approval) -> io::Result<Captured> {
        Err(denied())
    }

    async fn wait_for_arrival(&self, _: &str) -> io::Result<DeviceInfo> {
        Err(denied())
    }

    async fn attach(&self, _: &DescriptorSnapshot) -> io::Result<Attached> {
        Err(denied())
    }

    fn check_replacement(&self, device: &Device) -> io::Result<()> {
        if !self.reconnect || device.generation < 2 {
            return Err(denied());
        }
        let channel = self.channel.lock().unwrap();
        let (_, expected) = channel.as_ref().ok_or_else(denied)?;
        check_device(self.selector, device, *expected)
    }

    async fn attach_approved(
        &self,
        snapshot: &DescriptorSnapshot,
        device: &Device,
    ) -> io::Result<Attached> {
        let (channel, generation) = self.channel.lock().unwrap().take().ok_or_else(denied)?;
        check(self.selector, device, snapshot, generation)?;
        let shutdown = channel.try_clone()?;
        let mut stream = UnixStream::from_std(channel)?;
        let offer = control(Op::Offer(device.clone()));
        write_frame(&mut stream, &offer, false, false).await?;
        let frame = Frame {
            device_id: 1,
            generation,
            body: Body::Snapshot(snapshot.clone()),
        };
        write_frame(&mut stream, &frame, false, false).await?;
        if self.reconnect {
            return reconnect::receive(stream, self.channel.clone(), generation).await;
        }
        if read_frame(&mut stream, false).await?.0 != control(Op::Ack) {
            return Err(denied());
        }
        Ok(Attached {
            stream: Box::new(stream),
            lease: Lease::new(move || shutdown.shutdown(Shutdown::Both)),
        })
    }
}

async fn request(
    stream: &mut UnixStream,
    selector: (u16, u16),
    expected: u32,
) -> io::Result<DescriptorSnapshot> {
    let Body::Control(Control {
        request_id: 1,
        op: Op::Offer(device),
    }) = read_frame(stream, false).await?.0.body
    else {
        return Err(denied());
    };
    let Frame {
        device_id: 1,
        generation,
        body: Body::Snapshot(snapshot),
    } = read_frame(stream, false).await?.0
    else {
        return Err(denied());
    };
    if generation != expected {
        return Err(denied());
    }
    check(selector, &device, &snapshot, expected)?;
    // Until Ack, EOF means cancellation and any extra input is out of sequence.
    match stream.try_read(&mut [0]) {
        Err(e) if e.kind() == io::ErrorKind::WouldBlock => {}
        Err(e) => return Err(e),
        Ok(_) => return Err(denied()),
    }
    Ok(snapshot)
}

/// Serve one inherited socketpair endpoint. The caller must await cleanup after child exit.
pub async fn serve(
    mut stream: UnixStream,
    vid: u16,
    pid: u16,
    mut child_exit: oneshot::Receiver<()>,
    reconnect: bool,
) -> io::Result<()> {
    if reconnect {
        return reconnect::serve(stream, (vid, pid), child_exit).await;
    }
    let snapshot = tokio::select! {
        biased;
        _ = &mut child_exit => return Err(denied()),
        result = timeout(Duration::from_secs(300), request(&mut stream, (vid, pid), 1)) => result??,
    };
    let Attached {
        stream: mut driver,
        lease,
    } = native_backend().attach(&snapshot).await?;
    let forward = async {
        write_frame(&mut stream, &control(Op::Ack), false, false).await?;
        // A half-close ends the lease even if the other direction is idle.
        let (mut from_child, mut to_child) = stream.split();
        let (mut from_driver, mut to_driver) = tokio::io::split(&mut driver);
        tokio::select! {
            result = copy(&mut from_child, &mut to_driver) => result.map(|_| ()),
            result = copy(&mut from_driver, &mut to_child) => result.map(|_| ()),
        }
    };
    let result = tokio::select! {
        _ = child_exit => Ok(()),
        result = forward => result,
    };
    drop((driver, stream));
    timeout(Duration::from_secs(2), lease.release()).await??;
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use usb_tunnel_proto::Descriptor;

    pub(super) fn offer() -> (Device, DescriptorSnapshot) {
        let device = Device {
            device_id: 1,
            generation: 1,
            label: "USB".into(),
            vid: 1,
            pid: 2,
            warnings: 0,
        };
        let snapshot = DescriptorSnapshot {
            devid: 0x10002,
            speed: 3,
            descriptors: vec![
                Descriptor {
                    kind: 1,
                    index: 0,
                    w_index: 0,
                    data: vec![18, 1, 0, 2, 0, 0, 0, 64, 1, 0, 2, 0, 0, 1, 0, 0, 0, 1],
                },
                Descriptor {
                    kind: 2,
                    index: 0,
                    w_index: 0,
                    data: vec![9, 2, 18, 0, 1, 1, 0, 128, 1, 9, 4, 0, 0, 0, 0xff, 0, 0, 0],
                },
            ],
        };
        (device, snapshot)
    }

    #[tokio::test]
    async fn inherited_channel_becomes_one_data_stream_until_release() {
        let (device, snapshot) = offer();
        let (child, mut parent) = UnixStream::pair().unwrap();
        let importer = backend(child.into_std().unwrap(), 1, 2, false).unwrap();
        let (attached, ()) = tokio::join!(importer.attach_approved(&snapshot, &device), async {
            assert_eq!(request(&mut parent, (1, 2), 1).await.unwrap(), snapshot);
            write_frame(&mut parent, &control(Op::Ack), false, false)
                .await
                .unwrap();
        });
        let mut attached = attached.unwrap();
        assert!(importer.attach_approved(&snapshot, &device).await.is_err());
        parent.write_u8(42).await.unwrap();
        assert_eq!(attached.stream.read_u8().await.unwrap(), 42);
        attached.stream.write_u8(43).await.unwrap();
        assert_eq!(parent.read_u8().await.unwrap(), 43);
        attached.lease.release().await.unwrap();
        assert_eq!(parent.read(&mut [0]).await.unwrap(), 0);
        assert!(importer
            .check_replacement(&Device {
                generation: 2,
                ..device
            })
            .is_err());
    }

    #[test]
    fn import_requires_the_selected_device_and_warning_free_descriptors() {
        let (mut device, mut snapshot) = offer();
        assert!(check((1, 3), &device, &snapshot, 1).is_err());
        device.generation = 2;
        assert!(check((1, 2), &device, &snapshot, 1).is_err());
        device.generation = 1;
        device.warnings = 1;
        assert!(check((1, 2), &device, &snapshot, 1).is_err());
        device.warnings = 0;
        snapshot.descriptors[1].data[14] = 8; // Undeclared mass storage.
        assert!(check((1, 2), &device, &snapshot, 1).is_err());
    }
}
