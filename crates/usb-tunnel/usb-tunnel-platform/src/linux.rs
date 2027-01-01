//! Linux usbip-host and vhci-hcd. The kernel receives a blocking socket and
//! Tokio owns only its nonblocking peer. Neither side listens on a TCP port.

mod descriptors;
mod host;
mod network;
mod vhci;

use crate::{blocking, Approval, Attached, Backend, Captured, DeviceInfo};
use std::{
    fs, io,
    num::NonZeroU32,
    os::{fd::AsRawFd, unix::net::UnixStream},
    path::{Path, PathBuf},
    time::Duration,
};
use tokio::io::unix::AsyncFd;
use usb_tunnel_proto::{BoxStream, DescriptorSnapshot};

const DEVICES: &str = "/sys/bus/usb/devices";
const DRIVERS: &str = "/sys/bus/usb/drivers";

#[derive(Clone, Copy, Default)]
pub struct LinuxBackend {
    session: Option<NonZeroU32>,
}

impl LinuxBackend {
    /// Supply the verified local session socket's interface index. With no
    /// correlation a network adapter remains blocked even in expert mode.
    pub fn with_session_interface(index: NonZeroU32) -> Self {
        Self {
            session: Some(index),
        }
    }
}

fn invalid(reason: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, reason)
}

fn number(path: &Path) -> io::Result<u32> {
    fs::read_to_string(path)?
        .trim()
        .parse()
        .map_err(|_| invalid("invalid sysfs number"))
}

fn device_path(port: &str) -> io::Result<PathBuf> {
    fn component(s: &str) -> bool {
        !s.starts_with('0') && s.bytes().all(|b| b.is_ascii_digit()) && s.parse::<u16>().is_ok()
    }
    if port.len() >= 32
        || !port
            .split_once('-')
            .is_some_and(|(bus, path)| component(bus) && path.split('.').all(component))
    {
        return Err(invalid("invalid USB topology path"));
    }
    Ok(Path::new(DEVICES).join(port))
}

fn pair() -> io::Result<(BoxStream, UnixStream)> {
    let (local, kernel) = UnixStream::pair()?;
    local.set_nonblocking(true)?;
    Ok((Box::new(tokio::net::UnixStream::from_std(local)?), kernel))
}

fn arrivals() -> io::Result<AsyncFd<std::os::fd::OwnedFd>> {
    let fd = network::socket(libc::NETLINK_KOBJECT_UEVENT, libc::SOCK_NONBLOCK)?;
    // SAFETY: zeroing initializes all padding, and bind reads only this address.
    unsafe {
        let mut address: libc::sockaddr_nl = std::mem::zeroed();
        address.nl_family = libc::AF_NETLINK as _;
        address.nl_groups = 1;
        if libc::bind(
            fd.as_raw_fd(),
            (&address as *const libc::sockaddr_nl).cast(),
            std::mem::size_of_val(&address) as _,
        ) < 0
        {
            return Err(io::Error::last_os_error());
        }
    }
    // Tokio 1.44 lacks register(). OwnedFd keeps the same descriptor open
    // throughout registration, and the event loop only borrows it.
    #[allow(deprecated)]
    let events = AsyncFd::new(fd);
    events
}

#[async_trait::async_trait]
impl Backend for LinuxBackend {
    async fn enumerate(&self) -> io::Result<Vec<DeviceInfo>> {
        let session = self.session;
        blocking(move || {
            let mut devices = Vec::new();
            for item in fs::read_dir(DEVICES)? {
                let name = item?.file_name();
                let Some(port) = name.to_str() else { continue };
                if device_path(port).is_err() {
                    continue; // root controllers and interface symlinks
                }
                match descriptors::inspect(port, session) {
                    Ok((info, _)) => devices.push(info),
                    Err(e) => log::trace!("Skipping unreadable USB device {port}: {e}"),
                }
            }
            devices.sort_by(|a, b| a.port.cmp(&b.port));
            Ok(devices)
        })
        .await
    }

    async fn capture(&self, device: &DeviceInfo, approval: &Approval) -> io::Result<Captured> {
        let (device, approval, session) = (device.clone(), approval.clone(), self.session);
        let (liveness, active) = tokio::sync::oneshot::channel();
        let result = blocking(move || host::capture(device, approval, session, liveness)).await;
        drop(active);
        result
    }

    async fn attach(&self, snapshot: &DescriptorSnapshot) -> io::Result<Attached> {
        snapshot.validate()?;
        let (devid, speed) = (snapshot.devid, snapshot.speed);
        blocking(move || vhci::attach(devid, speed)).await
    }

    async fn wait_for_arrival(&self, port: &str) -> io::Result<DeviceInfo> {
        device_path(port)?;
        let events = arrivals()?;
        let session = self.session;
        loop {
            let port = port.to_owned();
            let found = blocking(move || descriptors::inspect(&port, session)).await;
            match found {
                Ok((info, _)) if crate::arrival::pending(&info.facts, false) => {}
                Ok((info, _)) => return Ok(info),
                Err(e)
                    if matches!(
                        e.kind(),
                        io::ErrorKind::NotFound | io::ErrorKind::WouldBlock
                    ) => {}
                Err(e) => return Err(e),
            }
            // Uevents are hints only. Always read this exact port from sysfs,
            // including on lost events, or if the replacement arrived early.
            let Ok(ready) =
                tokio::time::timeout(Duration::from_millis(100), events.readable()).await
            else {
                continue;
            };
            let mut ready = ready?;
            let mut buf = [0u8; 4096];
            let result = ready.try_io(|fd| {
                // SAFETY: the buffer is writable for its full length.
                let n =
                    unsafe { libc::recv(fd.as_raw_fd(), buf.as_mut_ptr().cast(), buf.len(), 0) };
                if n < 0 {
                    Err(io::Error::last_os_error())
                } else {
                    Ok(())
                }
            });
            if let Ok(Err(e)) = result {
                if e.raw_os_error() != Some(libc::ENOBUFS) {
                    return Err(e);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;
    use usb_tunnel_proto::{read_command, Descriptor, CMD_SUBMIT, DIR_IN};

    #[test]
    fn topology_keys_reject_interface_names_and_paths() {
        assert!(device_path("1-2.3").is_ok());
        for s in [
            "usb1",
            "1-2:1.0",
            "1-2/../../bind",
            "1-0",
            "1-2.",
            "1-2\n",
            "01-2",
        ] {
            assert!(device_path(s).is_err());
        }
    }

    #[tokio::test]
    #[ignore = "requires a disposable Linux guest with vhci-hcd loaded and root privileges"]
    async fn vhci_synthetic_attach_detach() -> io::Result<()> {
        check_vhci_attach_detach(3, 0x0200, 64).await?;
        check_vhci_attach_detach(6, 0x0310, 9).await
    }

    async fn check_vhci_attach_detach(speed: u32, bcd_usb: u16, ep0: u8) -> io::Result<()> {
        let [minor, major] = bcd_usb.to_le_bytes();
        let snapshot = DescriptorSnapshot {
            devid: 0x00fe_007e,
            speed,
            descriptors: vec![
                Descriptor {
                    kind: 1,
                    index: 0,
                    w_index: 0,
                    data: vec![
                        18, 1, minor, major, 0, 0, 0, ep0, 255, 255, 254, 255, 0, 1, 0, 0, 0, 1,
                    ],
                },
                Descriptor {
                    kind: 2,
                    index: 0,
                    w_index: 0,
                    data: vec![9, 2, 18, 0, 1, 1, 0, 128, 1, 9, 4, 0, 0, 0, 255, 0, 0, 0],
                },
            ],
        };
        let mut attached = LinuxBackend::default().attach(&snapshot).await?;
        // We leave the first descriptor request unanswered, which can delay the next enumeration.
        let timeout = Duration::from_secs(if speed == 6 { 15 } else { 3 });
        let result = tokio::time::timeout(timeout, read_command(&mut attached.stream)).await;
        let start = Instant::now();
        attached.lease.release().await?;
        let elapsed = start.elapsed();
        let command = result.map_err(io::Error::other)??;
        assert_eq!(
            (
                command.command,
                command.devid,
                command.direction,
                command.ep
            ),
            (CMD_SUBMIT, snapshot.devid, DIR_IN, 0)
        );
        assert_eq!(&command.setup[..4], &[0x80, 6, 0, 1]);
        assert!(elapsed < Duration::from_secs(2));
        eprintln!(
            "Kernel requested the device descriptor and released the virtual port in {elapsed:?} (requested speed {speed})"
        );
        Ok(())
    }
}
