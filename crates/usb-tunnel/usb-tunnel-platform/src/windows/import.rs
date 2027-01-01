mod relay;

use super::{
    devices::{cm, winusb_interfaces},
    invalid,
};
use crate::{Attached, Lease};
use std::{
    io,
    net::Ipv4Addr,
    os::windows::process::CommandExt,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::{Duration, Instant},
};
use tokio::{net::TcpListener, time::timeout};
use usb_tunnel_proto::{read_operation, write_operation, DescriptorSnapshot, Operation, UsbDevice};
use windows_sys::{
    core::GUID,
    Win32::{
        Devices::DeviceAndDriverInstallation::CM_Get_Device_Interface_List_SizeW,
        System::Threading::CREATE_NO_WINDOW,
    },
};

pub(super) fn available() -> io::Result<bool> {
    const VHCI: GUID = GUID::from_u128(0xb4030c06_dc5f_4fcc_87eb_e5515a0935c0);
    let mut size = 0;
    cm(unsafe { CM_Get_Device_Interface_List_SizeW(&mut size, &VHCI, std::ptr::null(), 0) })?;
    Ok(size > 1 && executable()?.is_file())
}

fn executable() -> io::Result<PathBuf> {
    let root = std::env::var_os("ProgramFiles")
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "missing ProgramFiles"))?;
    let path = PathBuf::from(root).join("USBip").join("usbip.exe");
    if !path.is_absolute() {
        return Err(invalid("expected an absolute usbip-win2 installation path"));
    }
    Ok(path)
}

fn detach(exe: &Path, port: u16) -> io::Result<()> {
    let mut child = Command::new(exe)
        .args(["detach", "-p", &port.to_string()])
        .creation_flags(CREATE_NO_WINDOW)
        .stdin(Stdio::null())
        .spawn()?;
    let deadline = Instant::now() + Duration::from_millis(900);
    loop {
        if let Some(status) = child.try_wait()? {
            return if status.success() {
                Ok(())
            } else {
                Err(io::Error::other(format!(
                    "UDE detach on port {port} failed: {status}"
                )))
            };
        }
        if Instant::now() >= deadline {
            child.kill()?;
            child.wait()?;
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "UDE detach stalled",
            ));
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn parse_port(bytes: &[u8]) -> io::Result<u16> {
    std::str::from_utf8(bytes)
        .ok()
        .and_then(|s| s.trim().parse::<u16>().ok())
        .filter(|&p| p != 0)
        .ok_or_else(|| invalid("expected a single usbip-win2 port number"))
}

fn matching_port(listing: &[u8], uri: &str) -> io::Result<u16> {
    let text = String::from_utf8_lossy(listing);
    let mut found = None;
    let mut lines = text.lines();
    while let Some(line) = lines.next() {
        if let Some((port, _)) = line
            .strip_prefix("Port ")
            .and_then(|s| s.split_once(": device in use at "))
        {
            if lines.nth(1).map(str::trim) == Some(uri) {
                if found.is_some() {
                    return Err(invalid("ambiguous UDE port"));
                }
                found = Some(parse_port(port.as_bytes())?);
            }
        }
    }
    found.ok_or_else(|| invalid("could not locate the partially attached UDE device"))
}

async fn recover_port(exe: &Path, uri: &str) -> io::Result<u16> {
    let listing = timeout(
        Duration::from_millis(250),
        tokio::process::Command::new(exe)
            .arg("port")
            .creation_flags(CREATE_NO_WINDOW)
            .kill_on_drop(true)
            .stdin(Stdio::null())
            .output(),
    )
    .await??;
    if !listing.status.success() {
        return Err(io::Error::other("could not enumerate UDE ports"));
    }
    matching_port(&listing.stdout, uri)
}

pub(super) async fn attach(snapshot: &DescriptorSnapshot) -> io::Result<Attached> {
    let bulk = relay::BulkIn::new(snapshot)?;
    let exe = executable()?;
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
    let service = listener.local_addr()?.port().to_string();
    // A fresh local bus ID keeps peer data off the command line and prevents
    // an unrelated connection from importing the device by guessing the port.
    let mut token = [0u8; 15];
    getrandom::getrandom(&mut token).map_err(|e| io::Error::other(e.to_string()))?;
    let bus = token.iter().map(|b| format!("{b:02x}")).collect::<String>();
    let imported = Operation::Imported(UsbDevice::from_snapshot(&bus, snapshot)?);
    let uri = format!("-> usbip://127.0.0.1:{service}/{bus}");
    let child = tokio::process::Command::new(&exe)
        .args([
            "--tcp-port",
            &service,
            "attach",
            "-r",
            "127.0.0.1",
            "-b",
            &bus,
            "--once",
            "--terse",
            "--receive-mode",
            "low-latency",
        ])
        .creation_flags(CREATE_NO_WINDOW)
        .kill_on_drop(true)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .spawn()?;
    let mut output = Box::pin(child.wait_with_output());
    let (mut stream, peer) = tokio::select! {
        connection = listener.accept() => connection?,
        early = &mut output => return Err(io::Error::other(
            format!("usbip-win2 exited before import: {}", early?.status)
        )),
    };
    drop(listener);
    stream.set_nodelay(true)?;
    if peer.ip() != Ipv4Addr::LOCALHOST
        || read_operation(&mut stream).await? != Operation::Import(bus)
    {
        return Err(invalid("unexpected UDE import request"));
    }
    let socket = stream.into_std()?;
    let mut stream = tokio::net::TcpStream::from_std(socket.try_clone()?)?;
    write_operation(&mut stream, &imported).await?;
    // Only after the IMPORT reply can UDE claim a port. Keep the bounded
    // receipt and rollback alive across cancellation from this point on.
    tokio::spawn(async move {
        let receipt: io::Result<u16> = async {
            let result = timeout(Duration::from_millis(450), output).await??;
            if !result.status.success() {
                return Err(io::Error::other(format!(
                    "UDE attach failed: {}",
                    result.status
                )));
            }
            parse_port(&result.stdout)
        }
        .await;
        let port = match &receipt {
            Ok(port) => Ok(*port),
            Err(_) => recover_port(&exe, &uri).await,
        };
        let (client, drain) = relay::start(stream, receipt.as_ref().ok().copied(), bulk);
        let lease = Lease::new(move || {
            let drained = drain.finish();
            let detached = port.and_then(|number| detach(&exe, number));
            // Keep the socket occupied until the targeted detach finishes.
            drop(socket);
            detached.and(drained)
        });
        if let Err(error) = receipt {
            lease.release().await?;
            return Err(error);
        }
        Ok(Attached {
            stream: Box::new(client),
            lease,
        })
    })
    .await
    .map_err(io::Error::other)?
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_detach_the_single_reported_ude_port() {
        assert_eq!(parse_port(b"14\r\n").unwrap(), 14);
        for input in [b"0".as_slice(), b"all", b"1\n2\n", b"-1", b"65536"] {
            assert!(parse_port(input).is_err());
        }
    }

    #[test]
    fn recover_only_one_exact_loopback_lease() {
        let uri = "-> usbip://127.0.0.1:50173/fresh";
        let row = format!("Port 07: device in use at high speed\r\n   HID\r\n    {uri}\r\n");
        assert_eq!(matching_port(row.as_bytes(), uri).unwrap(), 7);
        assert!(matching_port(row.repeat(2).as_bytes(), uri).is_err());
        assert!(matching_port(row.as_bytes(), "-> usbip://127.0.0.1:50173/old").is_err());
    }
}
