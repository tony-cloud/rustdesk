use hbb_common::{
    libc,
    tokio::io::{unix::AsyncFd, Interest},
};
use std::{
    ffi::{CStr, CString},
    fs::{File, Metadata},
    io,
    mem::{self, MaybeUninit},
    os::{
        fd::{AsRawFd, FromRawFd, OwnedFd},
        unix::fs::MetadataExt,
    },
    ptr,
};

#[derive(Clone, Copy, Eq, PartialEq)]
pub(crate) enum Kind {
    Directory,
    InstalledExecutable,
    Policy,
}

struct Node {
    file: File,
    name: CString,
    kind: Kind,
    metadata: Metadata,
}

pub(crate) struct Vnodes {
    queue: OwnedFd,
    nodes: Vec<Node>,
    policy_parent: Option<usize>,
    missing: Option<CString>,
}

#[derive(Default)]
pub(crate) struct Notice {
    pub(crate) write: bool,
    pub(crate) gap: bool,
}

impl Notice {
    pub(crate) fn observed(&self) -> bool {
        self.write || self.gap
    }
}

impl Vnodes {
    pub(crate) fn new() -> io::Result<Self> {
        let fd = unsafe { libc::kqueue() };
        check(fd)?;
        let queue = unsafe { OwnedFd::from_raw_fd(fd) };
        check(unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) })?;
        Ok(Self {
            queue,
            nodes: Vec::new(),
            policy_parent: None,
            missing: None,
        })
    }

    pub(crate) fn pin(&mut self, name: &CStr, file: File, kind: Kind) -> io::Result<()> {
        let flags = libc::NOTE_DELETE
            | libc::NOTE_WRITE
            | libc::NOTE_EXTEND
            | libc::NOTE_ATTRIB
            | libc::NOTE_LINK
            | libc::NOTE_RENAME
            | libc::NOTE_REVOKE;
        let mut event: libc::kevent = unsafe { mem::zeroed() };
        event.ident = file.as_raw_fd() as libc::uintptr_t;
        event.filter = libc::EVFILT_VNODE;
        event.flags = libc::EV_ADD | libc::EV_CLEAR;
        event.fflags = flags;
        let fd = self.queue.as_raw_fd();
        check(unsafe { libc::kevent(fd, &event, 1, ptr::null_mut(), 0, ptr::null()) })?;
        let metadata = file.metadata()?;
        self.nodes.push(Node {
            file,
            name: name.to_owned(),
            metadata,
            kind,
        });
        Ok(())
    }

    pub(crate) fn last(&self) -> io::Result<&File> {
        self.nodes
            .last()
            .map(|node| &node.file)
            .ok_or_else(bad_watch)
    }

    pub(crate) fn watch_policy_parent(&mut self, missing: Option<&CStr>) -> io::Result<()> {
        self.policy_parent = Some(self.nodes.len().checked_sub(1).ok_or_else(bad_watch)?);
        self.missing = missing.map(CStr::to_owned);
        Ok(())
    }

    pub(crate) fn confirm_names(&self) -> io::Result<bool> {
        let mut parent = libc::AT_FDCWD;
        for node in &self.nodes {
            let Some(current) = stat_at(parent, &node.name)? else {
                return Ok(false);
            };
            if current.st_dev as u64 != node.metadata.dev()
                || current.st_ino != node.metadata.ino()
                || u32::from(current.st_mode) != node.metadata.mode()
                || current.st_uid != node.metadata.uid()
                || current.st_gid != node.metadata.gid()
            {
                return Ok(false);
            }
            parent = node.file.as_raw_fd();
        }
        let still_absent = match &self.missing {
            Some(name) => stat_at(parent, name)?.is_none(),
            None => true,
        };
        Ok(still_absent)
    }

    pub(crate) fn drain(&self) -> io::Result<Notice> {
        self.drain_pending(false)
    }

    pub(crate) fn drain_baseline(&self) -> io::Result<Notice> {
        self.drain_pending(true)
    }

    pub(crate) fn into_async(self) -> io::Result<AsyncFd<Self>> {
        // Darwin only permits the read filter on a nested kqueue.
        AsyncFd::with_interest(self, Interest::READABLE)
    }

    fn drain_pending(&self, baselining: bool) -> io::Result<Notice> {
        let mut notice = Notice::default();
        let mut events = [MaybeUninit::<libc::kevent>::uninit(); 16];
        let now = libc::timespec {
            tv_sec: 0,
            tv_nsec: 0,
        };
        // Each registered descriptor has at most one pending event at a time.
        let count = loop {
            let result = unsafe {
                libc::kevent(
                    self.queue.as_raw_fd(),
                    ptr::null(),
                    0,
                    events.as_mut_ptr().cast(),
                    events.len() as i32,
                    &now,
                )
            };
            match check(result) {
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                result => break result?,
            }
        };
        if count as usize == events.len() {
            return Err(bad_watch());
        }
        for event in &events[..count as usize] {
            let event = unsafe { event.assume_init() };
            if event.flags & (libc::EV_ERROR | libc::EV_EOF) != 0 {
                notice.gap = true;
                continue;
            }
            let Some((index, node)) = self
                .nodes
                .iter()
                .enumerate()
                .find(|(_, node)| node.file.as_raw_fd() as libc::uintptr_t == event.ident)
            else {
                return Err(bad_watch());
            };
            let flags = event.fflags;
            let lost = flags & (libc::NOTE_DELETE | libc::NOTE_RENAME | libc::NOTE_REVOKE);
            match node.kind {
                Kind::Directory => {
                    notice.gap |= lost != 0 || flags & libc::NOTE_ATTRIB != 0;
                    if baselining || Some(index) == self.policy_parent {
                        notice.write |=
                            flags & (libc::NOTE_WRITE | libc::NOTE_EXTEND | libc::NOTE_LINK) != 0;
                    }
                }
                Kind::InstalledExecutable => notice.gap |= flags != 0,
                Kind::Policy => {
                    notice.gap |= flags & libc::NOTE_REVOKE != 0;
                    if flags & (libc::NOTE_ATTRIB | libc::NOTE_LINK) != 0 {
                        // Atomic replacement may also report an attribute change on the unlinked inode.
                        notice.gap |=
                            flags & libc::NOTE_DELETE == 0 || node.file.metadata()?.nlink() != 0;
                    }
                    notice.write |= flags != 0;
                }
            }
        }
        Ok(notice)
    }
}

impl AsRawFd for Vnodes {
    fn as_raw_fd(&self) -> libc::c_int {
        self.queue.as_raw_fd()
    }
}

pub(crate) fn open_at(parent: Option<&File>, name: &CStr, flags: libc::c_int) -> io::Result<File> {
    let fd = unsafe {
        libc::openat(
            parent.map_or(libc::AT_FDCWD, AsRawFd::as_raw_fd),
            name.as_ptr(),
            flags | libc::O_CLOEXEC | libc::O_NOFOLLOW | libc::O_NONBLOCK,
        )
    };
    check(fd)?;
    Ok(unsafe { File::from_raw_fd(fd) })
}

fn stat_at(parent: libc::c_int, name: &CStr) -> io::Result<Option<libc::stat>> {
    let mut stat = MaybeUninit::uninit();
    let result = unsafe {
        libc::fstatat(
            parent,
            name.as_ptr(),
            stat.as_mut_ptr(),
            libc::AT_SYMLINK_NOFOLLOW,
        )
    };
    match check(result) {
        Ok(_) => Ok(Some(unsafe { stat.assume_init() })),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

fn check(result: libc::c_int) -> io::Result<libc::c_int> {
    if result < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(result)
    }
}

fn bad_watch() -> io::Error {
    io::Error::other("Invalid desktop authority vnode watch")
}

#[cfg(test)]
mod tests {
    use super::*;
    use hbb_common::tokio::{self, time};
    use std::{
        fs,
        os::unix::{ffi::OsStrExt, fs::DirBuilderExt},
        path::{Path, PathBuf},
        process::Command,
        time::Duration,
    };

    struct TempDir(PathBuf);

    impl Drop for TempDir {
        fn drop(&mut self) {
            if let Err(error) = fs::remove_dir_all(&self.0) {
                eprintln!("Could not remove Desktop vnode test directory: {error}");
            }
        }
    }

    fn watch_root(root: &Path) -> Vnodes {
        let root = CString::new(root.as_os_str().as_bytes()).unwrap();
        let mut watch = Vnodes::new().unwrap();
        watch
            .pin(
                &root,
                open_at(None, &root, libc::O_RDONLY | libc::O_DIRECTORY).unwrap(),
                Kind::Directory,
            )
            .unwrap();
        watch
    }

    fn child(root: &Path, operation: &str) {
        assert!(Command::new("/bin/sh")
            .arg("-ec")
            .arg(operation)
            .arg("sh")
            .arg(root)
            .status()
            .unwrap()
            .success());
    }

    async fn delivered(watch: &AsyncFd<Vnodes>) -> Notice {
        let mut ready = time::timeout(Duration::from_secs(2), watch.readable())
            .await
            .expect("Vnode queue did not become readable")
            .unwrap();
        let notice = ready.get_inner().drain().unwrap();
        ready.clear_ready();
        assert!(notice.observed());
        notice
    }

    #[tokio::test]
    async fn owned_vnodes_deliver_missing_policy_atomic_replacement_and_install_loss() {
        let root = std::env::temp_dir().join(format!("tcdesk-watch-test-{}", uuid::Uuid::new_v4()));
        fs::DirBuilder::new().mode(0o700).create(&root).unwrap();
        let root = TempDir(root);

        let mut watch = watch_root(&root.0);
        watch.watch_policy_parent(Some(c"store")).unwrap();
        let watch = watch.into_async().unwrap();
        child(
            &root.0,
            r#"mkdir "$1/store"; printf first >"$1/store/state"; rm "$1/store/state"; rmdir "$1/store""#,
        );
        assert!(delivered(&watch).await.observed());
        assert!(watch.get_ref().confirm_names().unwrap());

        child(
            &root.0,
            r#"mkdir "$1/store"; printf first >"$1/store/state""#,
        );
        let mut watch = watch_root(&root.0);
        let dir = open_at(
            Some(watch.last().unwrap()),
            c"store",
            libc::O_RDONLY | libc::O_DIRECTORY,
        )
        .unwrap();
        watch.pin(c"store", dir, Kind::Directory).unwrap();
        watch.watch_policy_parent(None).unwrap();
        let state = open_at(Some(watch.last().unwrap()), c"state", libc::O_RDONLY).unwrap();
        watch.pin(c"state", state, Kind::Policy).unwrap();
        assert!(watch.confirm_names().unwrap());
        let watch = watch.into_async().unwrap();
        child(
            &root.0,
            r#"printf second >"$1/store/replacement"; mv -f "$1/store/replacement" "$1/store/state""#,
        );
        let replacement = delivered(&watch).await;
        assert!(replacement.write && !replacement.gap);
        assert!(!watch.get_ref().confirm_names().unwrap());

        child(
            &root.0,
            r#"mkdir -p "$1/app/Contents"; printf app >"$1/app/Contents/executable""#,
        );
        let mut watch = watch_root(&root.0);
        for name in [c"app", c"Contents"] {
            let directory = open_at(
                Some(watch.last().unwrap()),
                name,
                libc::O_RDONLY | libc::O_DIRECTORY,
            )
            .unwrap();
            watch.pin(name, directory, Kind::Directory).unwrap();
        }
        let executable =
            open_at(Some(watch.last().unwrap()), c"executable", libc::O_RDONLY).unwrap();
        watch
            .pin(c"executable", executable, Kind::InstalledExecutable)
            .unwrap();
        let watch = watch.into_async().unwrap();
        child(&root.0, r#"mv "$1/app" "$1/old"; mv "$1/old" "$1/app""#);
        assert!(delivered(&watch).await.gap);
        assert!(watch.get_ref().confirm_names().unwrap());
    }

    #[test]
    fn running_image_identity_matches_the_loaded_executable() {
        let file = std::env::current_exe().unwrap().metadata().unwrap();
        assert!(unsafe { super::super::tcdesk_running_executable_matches(file.dev(), file.ino()) });
    }
}
