use crate::{blocking, Attached, Lease};
use std::{
    fs,
    io::{self, Read},
    net::Shutdown,
    os::{fd::OwnedFd, unix::fs::MetadataExt, unix::net::UnixStream},
    path::Path,
    process::{Child, Command, Stdio},
    thread,
    time::{Duration, Instant},
};
use usb_tunnel_proto::DescriptorSnapshot;

const HELPER: &str = concat!(
    "/Library/PrivilegedHelperTools/usb-tunnel-macos-import.app/",
    "Contents/MacOS/usb-tunnel-macos-import"
);

fn command() -> io::Result<Command> {
    let path = Path::new(HELPER);
    for entry in path.ancestors() {
        let metadata = fs::symlink_metadata(entry)?;
        let expected_type = if entry == path {
            metadata.is_file()
        } else {
            metadata.is_dir()
        };
        if metadata.uid() != 0 || metadata.mode() & 0o022 != 0 || !expected_type {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "Unsafe USB controller helper installation",
            ));
        }
    }
    let mut command = Command::new(path);
    command.env_clear().current_dir("/").stdin(Stdio::null());
    Ok(command)
}

fn reap(mut child: Child) -> io::Result<()> {
    let deadline = Instant::now() + Duration::from_secs(1);
    while Instant::now() < deadline {
        if let Some(status) = child.try_wait()? {
            return if status.success() {
                Ok(())
            } else {
                Err(io::Error::other(format!(
                    "USB controller exited with {status}"
                )))
            };
        }
        thread::sleep(Duration::from_millis(10));
    }
    child.kill()?;
    child.wait()?;
    Err(io::Error::new(
        io::ErrorKind::TimedOut,
        "USB controller did not shut down cleanly",
    ))
}

pub(super) fn import_available() -> bool {
    command()
        .and_then(|mut command| command.arg("--probe").spawn())
        .and_then(reap)
        .is_ok()
}

pub(super) async fn attach(snapshot: &DescriptorSnapshot) -> io::Result<Attached> {
    let (devid, speed) = (snapshot.devid, snapshot.speed);
    let (socket, lease) = blocking(move || {
        let (mut socket, peer) = UnixStream::pair()?;
        let stop = socket.try_clone()?;
        socket.set_read_timeout(Some(Duration::from_secs(2)))?;
        let child = command()?
            .args(["--attach", &devid.to_string(), &speed.to_string()])
            .stdin(Stdio::from(OwnedFd::from(peer)))
            .spawn()?;
        let lease = Lease::new(move || {
            let shutdown = stop.shutdown(Shutdown::Both);
            let result = reap(child);
            match shutdown {
                Err(error) if error.kind() != io::ErrorKind::NotConnected => Err(error),
                _ => result,
            }
        });
        let mut ready = [0];
        match socket.read_exact(&mut ready) {
            Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => {
                return Err(io::Error::other("USB helper failed to initialize"));
            }
            result => result?,
        }
        if ready != [1] {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "macOS denied USB host controller access",
            ));
        }
        socket.set_read_timeout(None)?;
        socket.set_nonblocking(true)?;
        Ok((socket, lease))
    })
    .await?;
    // Dropping the writer sends EOF even while the lease holds a shutdown fd.
    let (read, write) = tokio::net::UnixStream::from_std(socket)?.into_split();
    Ok(Attached {
        stream: Box::new(tokio::io::join(read, write)),
        lease,
    })
}
