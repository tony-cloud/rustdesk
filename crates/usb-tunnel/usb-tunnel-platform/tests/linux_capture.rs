#![cfg(target_os = "linux")]

use std::{env, fs, io, path::Path, time::Duration};
use tokio::time::{sleep, timeout, Instant};
use usb_tunnel_platform::{Approval, Backend, Captured, DeviceInfo, Lease, LinuxBackend};
use usb_tunnel_proto::{read_reply, write_urb, Pending, Urb, CMD_SUBMIT, DIR_IN};

const GADGET: &str = "/sys/kernel/config/usb_gadget/rdtest";
const UDC: &str = "dummy_udc.0";
const PORT: &str = "1-1";
const DEVICE: &str = "/sys/bus/usb/devices/1-1";
const HOST: &str = "/sys/bus/usb/drivers/usbip-host";
const NATIVE: &str = "/sys/bus/usb/drivers/usb";
const LIMIT: Duration = Duration::from_secs(2);

fn check_fixture() -> io::Result<()> {
    assert_eq!(env::var("USB_TUNNEL_TEST_DUMMY_HCD").as_deref(), Ok("1"));
    let gadget = Path::new(GADGET);
    assert_eq!(fs::read_to_string(gadget.join("UDC"))?.trim(), UDC);
    assert_eq!(
        fs::canonicalize(gadget.join("configs/c.1/Loopback.usb0"))?,
        gadget.join("functions/Loopback.usb0")
    );
    assert_eq!(
        fs::canonicalize("/sys/class/udc/dummy_udc.0")?,
        Path::new("/sys/devices/platform/dummy_udc.0/udc/dummy_udc.0")
    );
    assert_eq!(
        fs::canonicalize(DEVICE)?,
        Path::new("/sys/devices/platform/dummy_hcd.0/usb1/1-1")
    );
    for (field, expected) in [
        ("idVendor", "1d6b"),
        ("idProduct", "0104"),
        ("bcdDevice", "0100"),
        ("bNumConfigurations", "1"),
        ("manufacturer", "USB Tunnel"),
        ("product", "Loopback"),
        ("serial", "RDTEST001"),
    ] {
        let value = fs::read_to_string(Path::new(DEVICE).join(field))?;
        assert_eq!(value.trim(), expected, "{field}");
    }
    Ok(())
}

fn matched() -> io::Result<bool> {
    Ok(fs::read_to_string(Path::new(HOST).join("match_busid"))?
        .split_whitespace()
        .any(|port| port == PORT))
}

async fn capture(backend: &LinuxBackend, device: &DeviceInfo) -> io::Result<Captured> {
    check_fixture()?;
    assert_eq!(device.port, PORT);
    assert_eq!((device.facts.vid, device.facts.pid), (0x1d6b, 0x0104));
    assert_eq!(device.facts.interfaces.len(), 1);
    let interface = &device.facts.interfaces[0];
    assert_eq!(interface.class, 0xff);
    assert_eq!(interface.endpoint_attributes, [2, 2]);
    let path = Path::new(DEVICE);
    assert_eq!(
        fs::read_to_string(path.join("bConfigurationValue"))?.trim(),
        "1"
    );
    assert_eq!(fs::canonicalize(path.join("driver"))?, Path::new(NATIVE));
    assert!(!matched()?);
    let approval = Approval::default();
    approval.check(device)?;
    let mut captured = backend.capture(device, &approval).await?;
    assert_eq!(fs::canonicalize(path.join("driver"))?, Path::new(HOST));
    let desc = captured.snapshot.get(1, 0, 0).unwrap();
    let langs = captured.snapshot.get(3, 0, 0).unwrap();
    let lang = u16::from_le_bytes([langs[2], langs[3]]);
    for (index, text) in desc[14..17]
        .iter()
        .zip(["USB Tunnel", "Loopback", "RDTEST001"])
    {
        let string = captured.snapshot.get(3, *index, lang).unwrap();
        let expected: Vec<_> = text.encode_utf16().flat_map(u16::to_le_bytes).collect();
        assert_eq!(&string[2..], expected);
    }

    let request = Urb {
        command: CMD_SUBMIT,
        seqnum: 1,
        devid: captured.snapshot.devid,
        direction: DIR_IN,
        length: 18,
        setup: [0x80, 6, 0, 1, 0, 0, 18, 0],
        ..Urb::default()
    };
    let reply = timeout(LIMIT, async {
        write_urb(&mut captured.stream, &request).await?;
        read_reply(&mut captured.stream, |_| Some(Pending::from(&request))).await
    })
    .await
    .map_err(io::Error::other)??;
    assert_eq!(reply.status, 0);
    assert_eq!(reply.data, captured.snapshot.get(1, 0, 0).unwrap());
    eprintln!("USB/IP GET_DESCRIPTOR returned {} bytes", reply.data.len());
    Ok(captured)
}

async fn restore(lease: &Lease) -> io::Result<()> {
    let start = Instant::now();
    timeout(LIMIT, lease.release())
        .await
        .map_err(io::Error::other)??;
    assert!(!matched()?);
    assert_eq!(
        fs::canonicalize(Path::new(DEVICE).join("driver"))?,
        Path::new(NATIVE)
    );
    let elapsed = start.elapsed();
    assert!(elapsed < LIMIT);
    eprintln!("Restored native USB driver in {elapsed:?}");
    Ok(())
}

#[tokio::test]
#[ignore = "requires root and the dedicated dummy_hcd Loopback gadget in a disposable Linux guest"]
async fn capture_release_and_unplug() -> io::Result<()> {
    check_fixture()?;
    let backend = LinuxBackend::default();
    let devices = backend.enumerate().await?;
    let [device] = devices.as_slice() else {
        panic!("expected only the dummy_hcd Loopback gadget");
    };
    let mut stale = device.clone();
    stale.label.clear();
    assert!(matches!(
        backend.capture(&stale, &Approval::default()).await,
        Err(e) if e.kind() == io::ErrorKind::NotFound
    ));
    for drop_stream in [false, true] {
        let Captured { stream, lease, .. } = capture(&backend, device).await?;
        if drop_stream {
            drop(stream);
        }
        restore(&lease).await?;
    }

    let captured = capture(&backend, device).await?;
    check_fixture()?;
    let udc = Path::new(GADGET).join("UDC");
    fs::write(&udc, "\n")?;
    let result = timeout(LIMIT, async {
        while Path::new(DEVICE).try_exists()? {
            sleep(Duration::from_millis(10)).await;
        }
        captured.lease.release().await?;
        matched()
    })
    .await;
    assert!(!result.map_err(io::Error::other)??);
    fs::write(&udc, UDC)?;
    let replacement = timeout(Duration::from_secs(5), backend.wait_for_arrival(PORT))
        .await
        .map_err(io::Error::other)??;
    assert_ne!(device.id, replacement.id);
    let recaptured = capture(&backend, &replacement).await?;
    restore(&recaptured.lease).await
}
