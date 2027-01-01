use super::{invalid, pair};
use crate::{Attached, Lease};
use std::{
    fs, io,
    os::{fd::AsRawFd, unix::net::UnixStream},
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

const VHCI: &str = "/sys/devices/platform/vhci_hcd.0";
const FREE: u32 = 4;

#[derive(Debug)]
struct Port {
    ss: bool,
    index: u32,
    state: u32,
    devid: u32,
    fd: u32,
}

fn ports(text: &str) -> io::Result<Vec<Port>> {
    let bad = || invalid("invalid vhci-hcd port status");
    text.lines()
        .skip(1)
        .map(|line| {
            let mut fields = line.split_whitespace();
            let ss = match fields.next() {
                Some("hs") => false,
                Some("ss") => true,
                _ => return Err(bad()),
            };
            let mut next = || fields.next().ok_or_else(bad);
            let index = next()?.parse().map_err(|_| bad())?;
            let state = next()?.parse().map_err(|_| bad())?;
            next()?; // speed is unavailable until enumeration completes
            let devid = u32::from_str_radix(next()?, 16).map_err(|_| bad())?;
            let fd = next()?.parse().map_err(|_| bad())?;
            Ok(Port {
                ss,
                index,
                state,
                devid,
                fd,
            })
        })
        .collect()
}

fn detach(status: PathBuf, index: u32, devid: u32, kernel: UnixStream) -> io::Result<()> {
    let released = || {
        let rows = ports(&fs::read_to_string(&status)?)?;
        let row = rows
            .iter()
            .find(|p| p.index == index)
            .ok_or_else(|| invalid("VHCI port disappeared"))?;
        Ok::<_, io::Error>(
            row.state == FREE
                || (row.state == 6 && (row.devid != devid || row.fd != kernel.as_raw_fd() as u32)),
        )
    };
    if released()? {
        return Ok(());
    }
    // While enumerating, sysfs hides the port's identity. The live socket
    // distinguishes our connection from a port recycled after an earlier EOF.
    let mut event = libc::pollfd {
        fd: kernel.as_raw_fd(),
        events: 0,
        revents: 0,
    };
    // SAFETY: poll reads and writes one initialized pollfd.
    if unsafe { libc::poll(&mut event, 1, 0) } < 0 {
        return Err(io::Error::last_os_error());
    }
    if event.revents & libc::POLLHUP == 0 {
        if let Err(e) = fs::write(Path::new(VHCI).join("detach"), index.to_string()) {
            if !released()? {
                return Err(e);
            }
        }
    }
    // Closing the injected end alone leaves the kernel's socket reference open.
    // Shutdown also covers an EOF racing the explicit sysfs detach.
    if let Err(e) = kernel.shutdown(std::net::Shutdown::Both) {
        if e.kind() != io::ErrorKind::NotConnected {
            return Err(e);
        }
    }
    let deadline = Instant::now() + Duration::from_millis(1500);
    while !released()? {
        if Instant::now() >= deadline {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "VHCI port did not detach",
            ));
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    Ok(())
}

pub(super) fn attach(devid: u32, speed: u32) -> io::Result<Attached> {
    let root = Path::new(VHCI);
    let mut files = Vec::new();
    for entry in
        fs::read_dir(root).map_err(|e| io::Error::new(e.kind(), format!("check vhci-hcd: {e}")))?
    {
        let entry = entry?;
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if name == "status"
            || name
                .strip_prefix("status.")
                .is_some_and(|i| i.parse::<u32>().is_ok())
        {
            files.push(entry.path());
        }
    }
    files.sort();
    let (stream, kernel) = pair()?;
    for path in files {
        for p in ports(&fs::read_to_string(&path)?)? {
            if p.state != FREE || p.ss != (speed >= 5) {
                continue;
            }
            let index = p.index;
            let attach = |speed: u32| {
                let data = format!("{index} {} {devid} {speed}", kernel.as_raw_fd());
                fs::write(root.join("attach"), data)
            };
            // Older vhci-hcd kernels reject SuperSpeedPlus but accept SuperSpeed.
            let result = match attach(speed) {
                Err(e) if speed == 6 && e.raw_os_error() == Some(libc::EINVAL) => attach(5),
                result => result,
            };
            match result {
                Ok(()) => {
                    let lease = Lease::new(move || detach(path, index, devid, kernel));
                    return Ok(Attached { stream, lease });
                }
                Err(e) if e.raw_os_error() == Some(libc::EBUSY) => continue,
                Err(e) => return Err(e),
            }
        }
    }
    Err(io::Error::new(
        io::ErrorKind::WouldBlock,
        "no free speed-compatible VHCI port",
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mixed_hub_status_preserves_global_indices_and_hex_ids() {
        let ports = ports(
            "hub port sta spd dev sockfd local_busid\n\
            hs 0016 006 003 000a000b 000012 1-1\n\
            ss 0024 004 000 00000000 000000 0-0\n",
        )
        .unwrap();
        assert_eq!(
            (ports[0].index, ports[0].devid, ports[0].fd),
            (16, 0xa000b, 12)
        );
        assert!(ports[1].ss && ports[1].state == FREE && ports[1].index == 24);
    }
}
