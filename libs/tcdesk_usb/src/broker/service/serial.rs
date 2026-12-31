use super::denied;
use std::{
    ffi::CString,
    fs::{File, OpenOptions},
    io,
    os::{
        fd::{AsRawFd, FromRawFd},
        unix::fs::{MetadataExt, OpenOptionsExt},
    },
    path::Path,
};

const DIRECTORY: i32 = libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC;

pub(super) struct SerialLease {
    parent: File,
    port: CString,
    _lock: File,
}

pub(super) fn arm(port: &str) -> Option<SerialLease> {
    acquire(Path::new("/run/tcdesk-usb-serial"), port, (0, 0))
        .map_err(|error| log::trace!("USB serial access delay unavailable: {error}"))
        .ok()
}

fn acquire(path: &Path, port: &str, owner: (u32, u32)) -> io::Result<SerialLease> {
    fn component(s: &str) -> bool {
        !s.starts_with('0') && s.bytes().all(|b| b.is_ascii_digit()) && s.parse::<u16>().is_ok()
    }
    if port.len() >= 32
        || !port
            .split_once('-')
            .is_some_and(|(bus, path)| component(bus) && path.split('.').all(component))
    {
        return Err(denied());
    }
    let port = CString::new(port).map_err(|_| denied())?;
    let parent = OpenOptions::new()
        .read(true)
        .custom_flags(DIRECTORY)
        .open(path)?;
    let private = |dir: &File| -> io::Result<()> {
        let meta = dir.metadata()?;
        if (meta.uid(), meta.gid()) != owner || meta.mode() & 0o7777 != 0o700 {
            return Err(denied());
        }
        Ok(())
    };
    private(&parent)?;
    // Pin the systemd runtime directory through cleanup, even if it is replaced.
    let created = unsafe { libc::mkdirat(parent.as_raw_fd(), port.as_ptr(), 0o700) } == 0;
    if !created {
        let error = io::Error::last_os_error();
        if error.kind() != io::ErrorKind::AlreadyExists {
            return Err(error);
        }
    }
    let lock = (|| {
        let fd = unsafe {
            libc::openat(
                parent.as_raw_fd(),
                port.as_ptr(),
                DIRECTORY | libc::O_RDONLY,
            )
        };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: openat returned a new descriptor owned by this lease.
        let lock = unsafe { File::from_raw_fd(fd) };
        private(&lock)?;
        if unsafe { libc::flock(fd, libc::LOCK_EX | libc::LOCK_NB) } != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(lock)
    })()
    .inspect_err(|_| {
        if created {
            remove(&parent, &port);
        }
    })?;
    Ok(SerialLease {
        parent,
        port,
        _lock: lock,
    })
}

impl Drop for SerialLease {
    fn drop(&mut self) {
        remove(&self.parent, &self.port);
    }
}

fn remove(parent: &File, port: &CString) {
    if unsafe { libc::unlinkat(parent.as_raw_fd(), port.as_ptr(), libc::AT_REMOVEDIR) } != 0 {
        log::trace!(
            "USB serial lease cleanup failed: {}",
            io::Error::last_os_error()
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs, os::unix::fs::DirBuilderExt};

    #[test]
    fn only_the_shared_port_is_locked_until_release() {
        let root = std::env::temp_dir().join(format!("tcdesk-serial-{}", rand::random::<u64>()));
        fs::DirBuilder::new().mode(0o700).create(&root).unwrap();
        let meta = root.metadata().unwrap();
        let owner = (meta.uid(), meta.gid());
        let lease = acquire(&root, "1-2.3", owner).unwrap();
        assert!(acquire(&root, "1-2.3", owner).is_err());
        assert!(root.join("1-2.3").is_dir());
        assert!(acquire(&root, "1-2.3:1.0", owner).is_err());
        let other = acquire(&root, "1-2", owner).unwrap();
        drop(lease);
        assert!(!root.join("1-2.3").exists());
        assert!(root.join("1-2").is_dir());
        drop(other);
        fs::remove_dir(root).unwrap();
    }
}
