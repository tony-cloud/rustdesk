use super::{descriptors, device_path, invalid, pair, DRIVERS};
use crate::{Approval, Captured, DeviceInfo, Lease};
use std::{
    fs::{self, File, OpenOptions},
    io,
    num::NonZeroU32,
    os::fd::AsRawFd,
    path::{Path, PathBuf},
};

fn usbfs(devid: u32) -> PathBuf {
    PathBuf::from(format!(
        "/dev/bus/usb/{:03}/{:03}",
        devid >> 16,
        devid & 0xffff
    ))
}

fn matched(host: &Path, port: &str) -> io::Result<bool> {
    Ok(fs::read_to_string(host.join("match_busid"))?
        .split_whitespace()
        .any(|s| s == port))
}

struct Binding {
    port: String,
    id: String,
    device: PathBuf,
    original: PathBuf,
    host: PathBuf,
    // Keep references to the device and its parent until usbip-host has
    // forgotten its rebind target, including on a physical disconnect.
    _usb: File,
    _hub: File,
    detached: bool,
    added: bool,
    bound: bool,
}

impl Binding {
    fn verify(&self) -> io::Result<()> {
        if descriptors::identity(&self.device)?.0 != self.id {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                "USB device was replaced",
            ));
        }
        Ok(())
    }

    fn verify_bound(&self) -> io::Result<()> {
        self.verify()?;
        if self.device.join("driver").canonicalize()? != self.host {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                "USB device is no longer bound to usbip-host",
            ));
        }
        Ok(())
    }

    fn bind(&mut self, fd: i32) -> io::Result<()> {
        self.verify()?;
        fs::write(self.original.join("unbind"), &self.port)?;
        self.detached = true;
        self.verify()?;
        fs::write(self.host.join("match_busid"), format!("add {}", self.port))?;
        self.added = true;
        self.verify()?;
        fs::write(self.host.join("bind"), &self.port)?;
        self.bound = true;
        self.verify()?;
        // Mark the allocated entry for deletion now. Otherwise a physical
        // disconnect can make usbip-host claim the replacement before policy.
        fs::write(self.host.join("match_busid"), format!("del {}", self.port))?;
        self.added = false;
        let mut sockfd = OpenOptions::new()
            .write(true)
            .open(self.device.join("usbip_sockfd"))?;
        self.verify()?;
        std::io::Write::write_all(&mut sockfd, fd.to_string().as_bytes())
    }

    fn restore(&mut self) -> io::Result<()> {
        if !std::mem::take(&mut self.detached) {
            return Ok(());
        }
        let mut errors = Vec::new();
        let mut attempt = |step: &str, result: io::Result<()>| {
            if let Err(e) = result {
                errors.push(format!("{step}: {e}"));
            }
        };
        if self.added {
            attempt(
                "delete match",
                fs::write(self.host.join("match_busid"), format!("del {}", self.port)),
            );
        }
        if self.bound {
            // unbind synchronously shuts down the socket and joins USB/IP workers.
            if self.verify().is_ok() {
                if let Err(e) = fs::write(self.host.join("unbind"), &self.port) {
                    if self.verify().is_ok() {
                        return Err(io::Error::new(
                            e.kind(),
                            format!("usbip-host unbind failed: {e}"),
                        ));
                    }
                }
            }
            // Only a successful probe initializes the kernel rebind target.
            attempt("reprobe", fs::write(self.host.join("rebind"), &self.port));
        }
        attempt("restore USB driver", self.restore_original());
        // del can succeed while leaving a never-bound STUB_BUSID_ADDED in
        // the table. Its rebind target can be null. Never retry via rebind.
        if (self.added || self.bound) && matched(&self.host, &self.port)? {
            errors.push(format!(
                "usbip-host retained the match for {}. Avoid using that port until an administrator stops all USB exports and reloads usbip-host or reboots",
                self.port,
            ));
        }
        if errors.is_empty() {
            Ok(())
        } else {
            Err(io::Error::other(errors.join(", ")))
        }
    }

    fn restore_original(&self) -> io::Result<()> {
        if self.verify().is_ok() {
            let driver = self.device.join("driver");
            if !driver.try_exists()? {
                fs::write(self.original.join("bind"), &self.port)?;
            }
            if self.verify().is_ok() && driver.canonicalize()? != self.original {
                return Err(io::Error::other("original USB driver was not restored"));
            }
        }
        Ok(())
    }
}

impl Drop for Binding {
    fn drop(&mut self) {
        if let Err(e) = self.restore() {
            log::trace!("USB capture rollback failed: {e}");
        }
    }
}

pub(super) fn capture(
    device: DeviceInfo,
    approval: Approval,
    session: Option<NonZeroU32>,
    liveness: tokio::sync::oneshot::Sender<()>,
) -> io::Result<Captured> {
    let path = device_path(&device.port)?.canonicalize()?;
    let drivers = Path::new(DRIVERS);
    let host = drivers.join("usbip-host");
    let (observed, mut snapshot) = descriptors::inspect(&device.port, session)?;
    approval.check_fresh(&device, &observed)?;
    // The broker's selection also covers the label and network evidence.
    if observed != device {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            "USB device changed, select it again",
        ));
    }
    let original = path.join("driver").canonicalize()?;
    if original != drivers.join("usb") || matched(&host, &device.port)? {
        return Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            "USB device already reserved or bound to a special driver",
        ));
    }
    // Check every control file before unbinding the native driver.
    for file in [
        host.join("bind"),
        host.join("unbind"),
        host.join("rebind"),
        host.join("match_busid"),
        original.join("bind"),
        original.join("unbind"),
    ] {
        OpenOptions::new().write(true).open(file)?;
    }
    let usb = OpenOptions::new()
        .read(true)
        .write(true)
        .open(usbfs(snapshot.devid))?;
    // SAFETY: flock operates only on our open usbfs descriptor. The lock
    // remains held until release, excluding a concurrent local capture.
    if unsafe { libc::flock(usb.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
        return Err(io::Error::last_os_error());
    }
    let parent = path
        .parent()
        .ok_or_else(|| invalid("missing USB parent hub"))?;
    let hub = File::open(usbfs(descriptors::identity(parent)?.1))?;
    snapshot.validate()?;
    let (stream, kernel) = pair()?;
    let (fresh, current) = descriptors::inspect(&device.port, session)?;
    approval.check_fresh(&device, &fresh)?;
    if current != snapshot
        || path.join("driver").canonicalize()? != original
        || matched(&host, &device.port)?
    {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            "USB descriptors or driver changed",
        ));
    }
    let mut binding = Binding {
        port: device.port,
        id: device.id,
        device: path,
        original,
        host,
        _usb: usb,
        _hub: hub,
        detached: false,
        added: false,
        bound: false,
    };
    let check_active = || {
        if liveness.is_closed() {
            return Err(io::Error::new(
                io::ErrorKind::Interrupted,
                "USB capture cancelled",
            ));
        }
        Ok(())
    };
    check_active()?;
    let result = binding.bind(kernel.as_raw_fd()).and_then(|()| {
        // Binding invalidates the original usbfs handle for control requests.
        // Keep its lock and fetch optional descriptors while the socket is private.
        let usb = OpenOptions::new()
            .read(true)
            .write(true)
            .open(usbfs(snapshot.devid))?;
        binding.verify_bound()?;
        check_active()?;
        descriptors::prefetch(&usb, &mut snapshot);
        binding.verify_bound()?;
        snapshot.validate()?;
        check_active()
    });
    if let Err(cause) = result {
        if let Err(e) = binding.restore() {
            return Err(io::Error::other(format!(
                "USB capture failed ({cause}), restoration failed ({e})"
            )));
        }
        return Err(cause);
    }
    Ok(Captured {
        stream,
        snapshot,
        lease: Lease::new(move || binding.restore()),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    fn fixture(name: &str) -> io::Result<(PathBuf, Binding)> {
        let root = std::env::temp_dir().join(format!("usb-host-{name}-{}", std::process::id()));
        fs::create_dir(&root)?;
        let device = root.join("1-2");
        let original = root.join("usb");
        let host = root.join("usbip-host");
        for path in [&device, &original, &host] {
            fs::create_dir(path)?;
        }
        fs::write(device.join("busnum"), "1")?;
        fs::write(device.join("devnum"), "2")?;
        symlink(&original, device.join("driver"))?;
        let binding = Binding {
            port: "1-2".into(),
            id: descriptors::identity(&device)?.0,
            device,
            original,
            host,
            _usb: File::open("/dev/null")?,
            _hub: File::open("/dev/null")?,
            detached: false,
            added: false,
            bound: false,
        };
        Ok((root, binding))
    }

    #[test]
    fn failed_fd_injection_releases_host_and_reprobes_device() -> io::Result<()> {
        let (root, mut binding) = fixture("inject")?;
        // The synthetic driver accepts match commands but has no usbip_sockfd.
        symlink("/dev/null", binding.host.join("match_busid"))?;
        assert_eq!(
            binding.bind(10).unwrap_err().kind(),
            io::ErrorKind::NotFound
        );
        binding.restore()?;
        assert_eq!(fs::read_to_string(binding.host.join("unbind"))?, "1-2");
        assert_eq!(fs::read_to_string(binding.host.join("rebind"))?, "1-2");
        fs::remove_dir_all(root)
    }

    #[test]
    fn failed_probe_reports_a_retained_match_without_rebind() -> io::Result<()> {
        let (root, mut binding) = fixture("probe")?;
        // A regular file keeps the bus ID visible after a successful del write.
        fs::create_dir(binding.host.join("bind"))?;
        assert!(binding.bind(10).is_err());
        let error = binding.restore().unwrap_err();
        assert!(error.to_string().contains("retained the match for 1-2"));
        assert!(!binding.host.join("rebind").try_exists()?);
        fs::remove_dir_all(root)
    }
}
