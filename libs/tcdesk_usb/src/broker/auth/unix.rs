use super::{check, denied};
use std::{
    fs::{self, File, OpenOptions, Permissions},
    io,
    os::unix::{
        fs::{FileTypeExt, MetadataExt, OpenOptionsExt, PermissionsExt},
        io::AsRawFd,
    },
    path::Path,
};
use tokio::net::{UnixListener, UnixStream};
use usb_tunnel_proto::BoxStream;

#[cfg(target_os = "linux")]
#[path = "linux.rs"]
mod platform;
#[cfg(target_os = "macos")]
#[path = "macos.rs"]
mod platform;

#[cfg(target_os = "linux")]
const SOCKET: &str = "/run/tcdesk-usb-v1.sock";
#[cfg(target_os = "macos")]
const SOCKET: &str = "/private/var/db/tcdesk/usb/tcdesk-usb-v1.sock";

pub(in crate::broker) struct Listener {
    socket: UnixListener,
    _lock: File,
}

pub(in crate::broker) struct Caller(platform::Session);

impl Caller {
    pub(in crate::broker) fn matches(&self, other: &Self) -> bool {
        self.0 == other.0
    }

    pub(in crate::broker) async fn active(&self) -> bool {
        let session = self.0.clone();
        check(move || session.verify()).await.is_ok()
    }
}

fn protected(path: &Path) -> io::Result<fs::Metadata> {
    let meta = fs::symlink_metadata(path)?;
    if meta.uid() != 0 || meta.mode() & 0o022 != 0 || meta.file_type().is_symlink() {
        return Err(denied());
    }
    Ok(meta)
}

#[cfg(target_os = "macos")]
fn directory(path: &Path) -> io::Result<()> {
    let meta = protected(path)?;
    if !meta.is_dir() || meta.mode() & 0o001 == 0 {
        return Err(denied());
    }
    Ok(())
}

#[cfg(target_os = "macos")]
fn socket_directory(create: bool) -> io::Result<()> {
    let dir = Path::new(SOCKET).parent().ok_or_else(denied)?;
    let mut path = std::path::PathBuf::new();
    for component in dir.components() {
        path.push(component);
        // Only the root service creates app directories. Verify each parent
        // before descending so a pre-existing symlink cannot redirect the bind.
        if create && path.starts_with("/private/var/db/tcdesk") {
            match fs::create_dir(&path) {
                Ok(()) => fs::set_permissions(&path, Permissions::from_mode(0o755))?,
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
                Err(error) => return Err(error),
            }
        }
        directory(&path)?;
    }
    Ok(())
}

#[cfg(target_os = "linux")]
fn socket_directory(_create: bool) -> io::Result<()> {
    protected(Path::new(SOCKET).parent().ok_or_else(denied)?)?;
    Ok(())
}

fn verify_socket() -> io::Result<()> {
    socket_directory(false)?;
    let meta = fs::symlink_metadata(SOCKET)?;
    if !meta.file_type().is_socket() || meta.uid() != 0 {
        return Err(denied());
    }
    Ok(())
}

pub(in crate::broker) fn bind() -> io::Result<Listener> {
    if unsafe { libc::geteuid() } != 0 {
        return Err(denied());
    }
    socket_directory(true)?;
    let lock = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(format!("{SOCKET}.lock"))?;
    if unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
        return Err(io::Error::last_os_error());
    }
    match verify_socket() {
        Ok(()) => fs::remove_file(SOCKET)?,
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(e),
    }
    let socket = UnixListener::bind(SOCKET)?;
    // The console owner can change while the daemon runs. No caller gets a
    // command channel until its kernel credentials and login are verified.
    fs::set_permissions(SOCKET, Permissions::from_mode(0o666))?;
    Ok(Listener {
        socket,
        _lock: lock,
    })
}

impl Listener {
    pub(in crate::broker) async fn accept(&mut self) -> io::Result<(BoxStream, Caller)> {
        let (socket, _) = self.socket.accept().await?;
        check(move || {
            let session = platform::Session::from_peer(&socket)?;
            session.verify()?;
            Ok((Box::new(socket) as BoxStream, Caller(session)))
        })
        .await
    }
}

pub(in crate::broker) async fn connect() -> io::Result<BoxStream> {
    verify_socket()?;
    let socket = UnixStream::connect(SOCKET).await?;
    let cred = socket.peer_cred()?;
    if cred.uid() != 0 {
        return Err(denied());
    }
    check(move || platform::service(cred.pid().filter(|pid| *pid > 0).ok_or_else(denied)?)).await?;
    Ok(Box::new(socket))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(target_os = "macos")]
    #[test]
    fn broker_base_directory_is_protected_and_traversable_by_the_gui() {
        for path in Path::new(SOCKET).ancestors().skip(1) {
            if path.starts_with("/private/var/db/tcdesk") && !path.try_exists().unwrap() {
                continue;
            }
            directory(path).unwrap();
        }
    }

    #[tokio::test]
    async fn an_uninstalled_process_cannot_open_a_broker_channel() {
        let (_peer, socket) = UnixStream::pair().unwrap();
        assert!(platform::Session::from_peer(&socket)
            .and_then(|peer| peer.verify())
            .is_err());
    }
}
