//! Run with --ignored in a disposable Linux guest with vhci-hcd loaded and root access.
#![cfg(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64")
))]

use std::{
    ffi::c_ulong,
    fs::{self, File},
    io::{self, Read},
    os::{fd::AsRawFd, unix::fs::MetadataExt},
    path::{Path, PathBuf},
    time::{Duration, Instant},
};
use tokio::{
    io::{duplex, split, AsyncReadExt, AsyncWriteExt, DuplexStream, ReadHalf, WriteHalf},
    sync::watch,
    time::{sleep, timeout},
};
use usb_tunnel_platform::{Backend, LinuxBackend};
use usb_tunnel_proto::{
    read_command, write_urb, Descriptor, DescriptorSnapshot, CMD_SUBMIT, CMD_UNLINK,
};
use usb_tunnel_proxy::{run_exporter, run_importer, PumpOptions};

const DEVID: u32 = 0x00fe_007d;
const OUT: &[u8] = b"from usbfs\x00\xff";
const IN: &[u8] = b"from the exporter\xff\x00";
const LATE: &[u8] = b"late reply\x00\x01";
const NEXT: &[u8] = b"next reply\x00\x02";

fn snapshot(serial: &str) -> DescriptorSnapshot {
    let mut string = vec![2 + 2 * serial.len() as u8, 3];
    string.extend(serial.encode_utf16().flat_map(u16::to_le_bytes));
    let descriptor = |kind, index, w_index, data| Descriptor {
        kind,
        index,
        w_index,
        data,
    };
    DescriptorSnapshot {
        devid: DEVID,
        speed: 3,
        descriptors: vec![
            descriptor(
                1,
                0,
                0,
                vec![
                    18, 1, 0, 2, 0, 0, 0, 64, 255, 255, 253, 255, 0, 1, 0, 0, 1, 1,
                ],
            ),
            descriptor(
                2,
                0,
                0,
                vec![
                    9, 2, 32, 0, 1, 1, 0, 128, 1, // Configuration
                    9, 4, 0, 0, 2, 255, 0, 0, 0, // Vendor interface
                    7, 5, 0x01, 2, 0, 2, 0, // Bulk OUT
                    7, 5, 0x81, 2, 0, 2, 0, // Bulk IN
                ],
            ),
            descriptor(3, 0, 0, vec![4, 3, 9, 4]),
            descriptor(3, 1, 0x409, string),
        ],
    }
}

async fn relay(
    mut src: ReadHalf<DuplexStream>,
    mut dst: WriteHalf<DuplexStream>,
) -> io::Result<()> {
    let mut buf = [0; 8192];
    loop {
        let n = src.read(&mut buf).await?;
        if n == 0 {
            return dst.shutdown().await;
        }
        sleep(Duration::from_millis(80)).await;
        dst.write_all(&buf[..n]).await?;
    }
}

// Keep the last IN outstanding so disconnect must wake a real usbfs caller.
async fn serve(device: &mut DuplexStream) -> io::Result<()> {
    let mut configured = false;
    let mut written = false;
    let mut inputs = [IN, LATE, NEXT].into_iter();
    loop {
        let request = read_command(device).await?;
        let reply = match (request.command, request.endpoint()) {
            (CMD_SUBMIT, 0) if request.setup == [0, 9, 1, 0, 0, 0, 0, 0] => {
                configured = true;
                request.completion(0, vec![])
            }
            (CMD_SUBMIT, 0x01) if configured && !written && request.data == OUT => {
                written = true;
                request.completion(0, vec![])
            }
            (CMD_SUBMIT, 0x81) if written && request.length == 512 => {
                let Some(bytes) = inputs.next() else {
                    // The retry can reach us before its preceding reply reaches usbfs.
                    continue;
                };
                request.completion(0, bytes.to_vec())
            }
            (CMD_SUBMIT, 0x81) if inputs.len() == 0 && request.length == 64 => return Ok(()),
            (CMD_UNLINK, _) => request.completion(0, vec![]),
            (CMD_SUBMIT, 0 | 0x80) => request.completion(-32, vec![]),
            _ => {
                return Err(io::Error::other(format!(
                    "unexpected USB request {request:?}"
                )))
            }
        };
        write_urb(device, &reply).await?;
    }
}

struct Port {
    index: u32,
    state: u32,
    devid: u32,
    busid: String,
}

fn ports() -> io::Result<Vec<Port>> {
    let mut ports = Vec::new();
    for entry in fs::read_dir("/sys/devices/platform/vhci_hcd.0")? {
        let entry = entry?;
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if name != "status" && !name.starts_with("status.") {
            continue;
        }
        for line in fs::read_to_string(entry.path())?.lines().skip(1) {
            let fields: Vec<_> = line.split_whitespace().collect();
            let [_, index, state, _, devid, _, busid] = fields[..] else {
                return Err(io::Error::other("unexpected vhci-hcd status"));
            };
            ports.push(Port {
                index: index.parse().map_err(io::Error::other)?,
                state: state.parse().map_err(io::Error::other)?,
                devid: u32::from_str_radix(devid, 16).map_err(io::Error::other)?,
                busid: busid.into(),
            });
        }
    }
    Ok(ports)
}

fn wait_for_device(serial: &str) -> io::Result<(Port, PathBuf)> {
    let start = Instant::now();
    while start.elapsed() < Duration::from_secs(5) {
        for port in ports()?
            .into_iter()
            .filter(|p| p.state == 6 && p.devid == DEVID)
        {
            let path = Path::new("/sys/bus/usb/devices").join(&port.busid);
            if !path.join(format!("{}:1.0", port.busid)).exists() {
                continue;
            }
            let path = path.canonicalize()?;
            let controller = path
                .strip_prefix("/sys/devices/platform")
                .unwrap()
                .iter()
                .next()
                .unwrap();
            assert!(controller.to_str().unwrap().starts_with("vhci_hcd."));
            assert_eq!(fs::read_to_string(path.join("serial"))?.trim(), serial);
            assert_eq!(
                path.join("driver").canonicalize()?,
                Path::new("/sys/bus/usb/drivers/usb")
            );
            return Ok((port, path));
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    Err(io::Error::new(io::ErrorKind::TimedOut, "VHCI enumeration"))
}

// linux/usbdevice_fs.h on x86_64 and aarch64.
extern "C" {
    fn ioctl(fd: i32, request: c_ulong, ...) -> i32;
}

#[repr(C)]
struct Bulk {
    endpoint: u32,
    length: u32,
    timeout_ms: u32,
    data: *mut u8,
}

fn bulk(file: &File, endpoint: u32, bytes: &mut [u8], timeout_ms: u32) -> io::Result<usize> {
    let mut transfer = Bulk {
        endpoint,
        length: bytes.len() as u32,
        timeout_ms,
        data: bytes.as_mut_ptr(),
    };
    let code = 0xc000_5502 | ((std::mem::size_of::<Bulk>() as c_ulong) << 16);
    // SAFETY: USBDEVFS_BULK is synchronous. Both the C structure and buffer live until return.
    let n = unsafe { ioctl(file.as_raw_fd(), code, &mut transfer) };
    if n < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(n as usize)
}

fn exercise(serial: String) -> io::Result<(u32, PathBuf)> {
    let (port, path) = wait_for_device(&serial)?;
    let number = |name| -> io::Result<u32> {
        fs::read_to_string(path.join(name))?
            .trim()
            .parse()
            .map_err(io::Error::other)
    };
    let (bus, dev) = (number("busnum")?, number("devnum")?);
    let mut file = File::options()
        .read(true)
        .write(true)
        .open(format!("/dev/bus/usb/{bus:03}/{dev:03}"))?;
    let minor = (bus - 1) * 128 + dev - 1;
    assert_eq!(
        file.metadata()?.rdev(),
        u64::from((189 << 8) | (minor & 255) | ((minor >> 8) << 20))
    );
    let mut descriptors = [0; 50];
    file.read_exact(&mut descriptors)?;
    assert_eq!(descriptors.as_slice(), fs::read(path.join("descriptors"))?);
    assert_eq!(fs::read_to_string(path.join("serial"))?.trim(), serial);
    let interface = 0u32;
    // SAFETY: USBDEVFS_CLAIMINTERFACE reads one live unsigned int. Close releases the claim.
    if unsafe { ioctl(file.as_raw_fd(), 0x8004_550f, &interface) } < 0 {
        return Err(io::Error::last_os_error());
    }
    let driver = path
        .join(format!("{}:1.0/driver", port.busid))
        .canonicalize()?;
    assert_eq!(driver, Path::new("/sys/bus/usb/drivers/usbfs"));

    let mut buffer = [0; 512];
    let start = Instant::now();
    assert_eq!(bulk(&file, 1, &mut OUT.to_vec(), 3000)?, OUT.len());
    let out = start.elapsed();
    let start = Instant::now();
    let n = bulk(&file, 0x81, &mut buffer, 3000)?;
    let input = start.elapsed();
    assert_eq!(&buffer[..n], IN);
    eprintln!(
        "{} bound to usbfs, Bulk OUT {out:?}, Bulk IN {input:?}",
        port.busid
    );
    assert!(out.min(input) > Duration::from_millis(150));
    let start = Instant::now();
    let error = bulk(&file, 0x81, &mut buffer, 50).unwrap_err();
    let cancelled = start.elapsed();
    assert_eq!(error.kind(), io::ErrorKind::TimedOut);
    assert!(cancelled < Duration::from_millis(150));
    for expected in [LATE, NEXT] {
        let n = bulk(&file, 0x81, &mut buffer, 3000)?;
        assert_eq!(&buffer[..n], expected);
    }
    eprintln!("50 ms read cancelled in {cancelled:?}, both replies recovered in order");
    let error = bulk(&file, 0x81, &mut buffer[..64], 3000).unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::ConnectionReset);
    Ok((port.index, path))
}

#[tokio::test]
#[ignore = "requires a disposable Linux guest with vhci-hcd loaded and root privileges"]
async fn vhci_bulk_over_wan() -> io::Result<()> {
    assert!(!ports()?.iter().any(|p| p.devid == DEVID));
    let serial = fs::read_to_string("/proc/sys/kernel/random/uuid")?
        .trim()
        .to_owned();
    let snapshot = snapshot(&serial);
    let attached = LinuxBackend::default().attach(&snapshot).await?;
    let (mut device, stub) = duplex(8192);
    let (import_wan, left) = duplex(8192);
    let (export_wan, right) = duplex(8192);
    let (left_rx, left_tx) = split(left);
    let (right_rx, right_tx) = split(right);
    let wan = tokio::spawn(async move {
        tokio::try_join!(relay(left_rx, right_tx), relay(right_rx, left_tx))
    });
    let (_stop, rx) = watch::channel(false);
    let options = PumpOptions {
        streaming_endpoints: Some(vec![0x81]),
        read_ahead_depth: 0,
        ..Default::default()
    };
    let exporter = tokio::spawn(run_exporter(
        stub,
        export_wan,
        snapshot.clone(),
        options.clone(),
        rx.clone(),
    ));
    let importer = tokio::spawn(run_importer(
        attached.stream,
        import_wan,
        snapshot,
        options,
        rx,
    ));
    let usbfs = tokio::task::spawn_blocking(move || exercise(serial));
    let transfer = timeout(Duration::from_secs(10), serve(&mut device)).await;

    let start = Instant::now();
    wan.abort();
    let pumps = timeout(Duration::from_secs(3), async {
        tokio::join!(importer, exporter)
    })
    .await;
    attached.lease.release().await?;
    let (index, path) = usbfs.await??;
    transfer.map_err(io::Error::other)??;
    let (imported, exported) = pumps.map_err(io::Error::other)?;
    for result in [imported?, exported?] {
        assert_eq!(result.unwrap_err().kind(), io::ErrorKind::UnexpectedEof);
    }
    while path.try_exists()? && start.elapsed() < Duration::from_secs(5) {
        sleep(Duration::from_millis(10)).await;
    }
    assert!(!path.try_exists()?);
    assert!(ports()?.iter().any(|p| p.index == index && p.state == 4));
    eprintln!(
        "VHCI port {index} released after WAN loss in {:?}",
        start.elapsed()
    );
    assert!(start.elapsed() < Duration::from_secs(5));
    Ok(())
}
