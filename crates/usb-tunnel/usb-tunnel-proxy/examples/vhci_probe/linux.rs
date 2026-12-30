use super::{invalid, validate_snapshot, DEVICE_ID, GENERATION};
use std::{
    ffi::c_ulong,
    fs::{self, File},
    io::{self, Read, Write},
    os::{
        fd::{AsFd, AsRawFd},
        unix::fs::{FileTypeExt, MetadataExt},
    },
    path::{Path, PathBuf},
    time::{Duration, Instant},
};
use tokio::{
    io::{join, AsyncWriteExt},
    net::unix::pipe::{Receiver, Sender},
    sync::watch,
    time::{sleep, timeout},
};
use usb_tunnel_platform::{Backend, LinuxBackend};
use usb_tunnel_proto::{read_frame, write_frame, Body, Frame, Platform};
use usb_tunnel_proxy::{run_importer, PumpOptions};

const VHCI: &str = "/sys/devices/platform/vhci_hcd.0";
const FREE: u32 = 4;
const USED: u32 = 6;

struct Port {
    index: u32,
    state: u32,
    devid: u32,
    busid: String,
}

fn ports() -> io::Result<Vec<Port>> {
    let mut rows = Vec::new();
    for entry in fs::read_dir(VHCI)? {
        let entry = entry?;
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if name != "status" && !name.starts_with("status.") {
            continue;
        }
        for line in fs::read_to_string(entry.path())?.lines().skip(1) {
            let fields: Vec<_> = line.split_whitespace().collect();
            let [_, index, state, _, devid, _, busid] = fields[..] else {
                return Err(invalid("unexpected VHCI status"));
            };
            rows.push(Port {
                index: index.parse().map_err(io::Error::other)?,
                state: state.parse().map_err(io::Error::other)?,
                devid: u32::from_str_radix(devid, 16).map_err(io::Error::other)?,
                busid: busid.into(),
            });
        }
    }
    Ok(rows)
}

fn open_device(path: &Path, descriptors: &[u8], config: u8) -> io::Result<File> {
    let path = path.canonicalize()?;
    let controller = path
        .strip_prefix("/sys/devices/platform")
        .ok()
        .and_then(|p| p.iter().next())
        .and_then(|s| s.to_str());
    if !controller.is_some_and(|name| name.starts_with("vhci_hcd."))
        || path.join("driver").canonicalize()? != Path::new("/sys/bus/usb/drivers/usb")
        || fs::read(path.join("descriptors"))? != descriptors
    {
        return Err(invalid("unexpected VHCI device"));
    }
    let number = |name: &str| -> io::Result<u32> {
        fs::read_to_string(path.join(name))?
            .trim()
            .parse()
            .map_err(io::Error::other)
    };
    let (bus, dev) = (number("busnum")?, number("devnum")?);
    if !(1..=255).contains(&bus)
        || !(1..=127).contains(&dev)
        || number("bConfigurationValue")? != u32::from(config)
    {
        return Err(invalid("unexpected VHCI address or configuration"));
    }
    // usbfs requires write access even for standard IN control transfers.
    let mut file = File::options()
        .read(true)
        .write(true)
        .open(format!("/dev/bus/usb/{bus:03}/{dev:03}"))?;
    let minor = (bus - 1) * 128 + dev - 1;
    let metadata = file.metadata()?;
    if !metadata.file_type().is_char_device()
        || metadata.rdev() != u64::from((189 << 8) | (minor & 255) | ((minor >> 8) << 20))
    {
        return Err(invalid("unexpected usbfs node"));
    }
    let mut bytes = vec![0; descriptors.len()];
    file.read_exact(&mut bytes)?;
    if bytes != descriptors || number("devnum")? != dev {
        return Err(invalid("usbfs device changed"));
    }
    Ok(file)
}

// USBDEVFS_CONTROL from linux/usbdevice_fs.h on x86_64 and aarch64.
#[repr(C)]
struct Control {
    request_type: u8,
    request: u8,
    value: u16,
    index: u16,
    length: u16,
    timeout_ms: u32,
    data: *mut u8,
}

extern "C" {
    fn ioctl(fd: i32, request: c_ulong, ...) -> i32;
}

fn exercise(file: File, config: u8) -> io::Result<()> {
    for attempt in 1..=2 {
        let mut value = 0u8;
        let mut control = Control {
            request_type: 0x80,
            request: 8,
            value: 0,
            index: 0,
            length: 1,
            timeout_ms: 2500,
            data: &mut value,
        };
        let code = 0xc000_5500 | ((std::mem::size_of::<Control>() as c_ulong) << 16);
        let start = Instant::now();
        // SAFETY: Both the C request and the one-byte buffer outlive this synchronous ioctl.
        let n = unsafe { ioctl(file.as_raw_fd(), code, &mut control) };
        if n < 0 {
            return Err(io::Error::last_os_error());
        }
        let elapsed = start.elapsed();
        if n != 1 || value != config {
            return Err(invalid("GET_CONFIGURATION mismatch"));
        }
        if elapsed < Duration::from_millis(150) {
            return Err(invalid("GET_CONFIGURATION took less than 150 ms"));
        }
        writeln!(
            io::stderr(),
            "VHCI GET_CONFIGURATION {attempt} {} ms",
            elapsed.as_millis()
        )?;
    }
    Ok(())
}

fn wait_for_device(
    devid: u32,
    free: &[u32],
    path: &mut Option<PathBuf>,
    descriptors: &[u8],
    config: u8,
    interface: u8,
    stop: &watch::Sender<bool>,
) -> io::Result<File> {
    let start = Instant::now();
    while start.elapsed() < Duration::from_secs(8) && !stop.is_closed() {
        let mut matching = ports()?.into_iter().filter(|p| p.devid == devid);
        if let Some(port) = matching.next() {
            if matching.next().is_some() || !free.contains(&port.index) {
                return Err(invalid("ambiguous VHCI device"));
            }
            if port.state == USED {
                let device = Path::new("/sys/bus/usb/devices").join(&port.busid);
                let node = format!("{}:{config}.{interface}", port.busid);
                let device = path.insert(device);
                if device.join(node).try_exists()? {
                    return open_device(device, descriptors, config);
                }
            }
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    Err(io::Error::new(io::ErrorKind::TimedOut, "VHCI enumeration"))
}

async fn verify_release(
    start: Instant,
    devid: u32,
    free: &[u32],
    path: Option<PathBuf>,
) -> io::Result<()> {
    while start.elapsed() < Duration::from_secs(5) {
        let rows = ports()?;
        let present = path
            .as_ref()
            .map(|p| p.try_exists())
            .transpose()?
            .unwrap_or(false);
        if !present
            && !rows.iter().any(|p| p.devid == devid)
            && free
                .iter()
                .all(|index| rows.iter().any(|p| p.index == *index && p.state == FREE))
        {
            return writeln!(
                io::stderr(),
                "VHCI released {} ms",
                start.elapsed().as_millis()
            );
        }
        sleep(Duration::from_millis(10)).await;
    }
    Err(io::Error::new(io::ErrorKind::TimedOut, "VHCI release"))
}

pub(super) async fn run(args: &[String]) -> io::Result<()> {
    if args != ["--import"] || !cfg!(any(target_arch = "x86_64", target_arch = "aarch64")) {
        return Err(invalid("use --import on x86_64 or aarch64 Linux"));
    }
    let mut wan = join(
        Receiver::from_owned_fd(io::stdin().as_fd().try_clone_to_owned()?)?,
        Sender::from_owned_fd(io::stdout().as_fd().try_clone_to_owned()?)?,
    );
    if !ports()?.iter().any(|p| p.state == FREE) {
        return Err(invalid("no free VHCI port"));
    }
    wan.write_all(b"VHCI-READY\n").await?;
    let (frame, _) = timeout(Duration::from_secs(130), read_frame(&mut wan, false)).await??;
    let Frame {
        device_id: DEVICE_ID,
        generation: GENERATION,
        body: Body::Snapshot(snapshot),
    } = frame
    else {
        return Err(invalid("expected scoped USB snapshot"));
    };
    let config = validate_snapshot(&snapshot)?;
    let interface = snapshot
        .interfaces()?
        .first()
        .ok_or_else(|| invalid("missing interface"))?
        .number;
    let devid = snapshot.devid;
    let descriptors = [
        snapshot
            .get(1, 0, 0)
            .ok_or_else(|| invalid("missing device"))?,
        snapshot
            .get(2, 0, 0)
            .ok_or_else(|| invalid("missing configuration"))?,
    ]
    .concat();
    let before = ports()?;
    // VHCI hides the device number of a port that is still enumerating.
    if before
        .iter()
        .any(|p| p.devid == devid || !matches!(p.state, FREE | USED))
    {
        return Err(invalid("conflicting or unidentified VHCI attachment"));
    }
    let free: Vec<_> = before
        .iter()
        .filter(|p| p.state == FREE)
        .map(|p| p.index)
        .collect();
    let attached = LinuxBackend::default().attach(&snapshot).await?;
    let mut path = None;
    let result = async {
        let ack = Frame {
            device_id: DEVICE_ID,
            generation: GENERATION,
            body: Body::Pong(0),
        };
        timeout(
            Duration::from_secs(3),
            write_frame(&mut wan, &ack, false, false),
        )
        .await??;
        let options = PumpOptions {
            device_id: DEVICE_ID,
            generation: GENERATION,
            exporter_platform: Some(Platform::MacOS),
            read_ahead_depth: 0,
            ..Default::default()
        };
        let (stop, rx) = watch::channel(false);
        let closed = stop.clone();
        let available = free.clone();
        let worker = tokio::task::spawn_blocking(move || {
            let mut observed = None;
            let result = wait_for_device(
                devid,
                &available,
                &mut observed,
                &descriptors,
                config,
                interface,
                &closed,
            )
            .and_then(|file| exercise(file, config));
            (result, observed)
        });
        let (pump, probe) = tokio::join!(
            run_importer(attached.stream, wan, snapshot, options, rx),
            async {
                let result = worker.await;
                stop.send_replace(true);
                result
            },
        );
        let (probe, observed) = probe?;
        path = observed;
        pump.and(probe)
    }
    .await;
    let start = Instant::now();
    let release = attached.lease.release().await;
    let verified = verify_release(start, devid, &free, path).await;
    release.and(verified).and(result)
}
