use base::message_proto::{FileDirectory, FileEntry, FileType};
use hbb_common::{anyhow::anyhow, bail, ResultType};
use std::{
    fs::{self, DirBuilder, File, Metadata, OpenOptions},
    io::ErrorKind,
    os::unix::{
        fs::{DirBuilderExt, MetadataExt, OpenOptionsExt},
        io::AsRawFd,
    },
    path::{Component, Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
    time::{Duration, UNIX_EPOCH},
};

const STAGING: &str = ".tcdesk-upload-";
const MAX_DEPTH: usize = 32;
pub(super) const MAX_ENTRIES: usize = 2048;
pub(super) const MAX_NAMES: usize = 256 * 1024;

pub(super) fn validate(path: &str) -> ResultType<()> {
    if path.len() > 4096 || path.split('/').count() > MAX_DEPTH {
        bail!("File path too long");
    }
    for part in path.split('/') {
        if matches!(part, "" | "." | "..")
            || part.contains(['\0', '\\', ':'])
            || part.starts_with(STAGING)
        {
            bail!("Invalid file path");
        }
    }
    Ok(())
}

fn relative(path: &str) -> ResultType<&str> {
    let path = path.trim_matches('/');
    if !path.is_empty() {
        validate(path)?;
    }
    Ok(path)
}

fn join(base: &str, name: &str) -> String {
    if base.is_empty() {
        name.to_owned()
    } else if name.is_empty() {
        base.to_owned()
    } else {
        format!("{base}/{name}")
    }
}

fn open(path: &Path, flags: i32) -> std::io::Result<File> {
    OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | flags)
        .open(path)
}

fn regular(meta: &Metadata) -> bool {
    meta.is_file() && meta.nlink() == 1
}

fn entry(name: String, meta: &Metadata) -> FileEntry {
    FileEntry {
        is_hidden: name.starts_with('.'),
        name,
        size: if meta.is_dir() { 0 } else { meta.len() },
        modified_time: meta.mtime().max(0) as u64,
        entry_type: if meta.is_dir() {
            FileType::Dir
        } else {
            FileType::File
        }
        .into(),
        ..Default::default()
    }
}

// Resolve one component at a time from a pinned directory. Even if a directory
// is swapped for a symlink, no later lookup follows its replacement.
pub(super) struct Root(File);

impl Root {
    pub(super) fn open(path: &Path) -> ResultType<Self> {
        if !path.is_absolute() || path == Path::new("/") {
            bail!("File transfers require a dedicated directory");
        }
        let mut dir = Self(open(Path::new("/"), libc::O_DIRECTORY)?);
        for part in path.components().skip(1) {
            let Component::Normal(name) = part else {
                bail!("Invalid file root");
            };
            dir = Self(open(&dir.path().join(name), libc::O_DIRECTORY)?);
        }
        let meta = dir.0.metadata()?;
        if meta.uid() != unsafe { libc::geteuid() } || meta.mode() & 0o077 != 0 {
            bail!("File transfers require a private directory owned by the host user");
        }
        Ok(dir)
    }

    fn path(&self) -> PathBuf {
        PathBuf::from(format!("/proc/self/fd/{}", self.0.as_raw_fd()))
    }

    fn directory(&self, path: &str, create: bool) -> ResultType<Self> {
        let mut dir = Self(self.0.try_clone()?);
        if !path.is_empty() {
            validate(path)?;
            for name in path.split('/') {
                let child = dir.path().join(name);
                if create {
                    if let Err(err) = DirBuilder::new().mode(0o700).create(&child) {
                        if err.kind() != ErrorKind::AlreadyExists {
                            return Err(err.into());
                        }
                    }
                }
                dir = Self(open(&child, libc::O_DIRECTORY)?);
            }
        }
        Ok(dir)
    }

    pub(super) fn mkdir(&self, path: &str) -> ResultType<()> {
        self.directory(relative(path)?, true)?;
        Ok(())
    }

    fn parent(&self, path: &str, name: &str, create: bool) -> ResultType<(Self, String)> {
        if !name.is_empty() {
            validate(name)?;
        }
        let path = join(relative(path)?, name);
        validate(&path)?;
        let (parent, leaf) = path.rsplit_once('/').unwrap_or(("", &path));
        Ok((self.directory(parent, create)?, leaf.to_owned()))
    }

    pub(super) fn read(&self, path: &str, name: &str) -> ResultType<File> {
        let (dir, leaf) = self.parent(path, name, false)?;
        let target = dir.path().join(leaf);
        if !regular(&fs::symlink_metadata(&target)?) {
            bail!("Expected a regular file");
        }
        let file = open(&target, 0)?;
        if !regular(&file.metadata()?) {
            bail!("Expected a regular file");
        }
        Ok(file)
    }

    pub(super) fn stage(&self, path: &str, name: &str) -> ResultType<Staging> {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let (dir, leaf) = self.parent(path, name, true)?;
        match fs::symlink_metadata(dir.path().join(&leaf)) {
            Ok(_) => bail!("File already exists. Choose a different name."),
            Err(err) if err.kind() == ErrorKind::NotFound => {}
            Err(err) => return Err(err.into()),
        }
        let temp = dir.path().join(format!(
            "{STAGING}{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let file = OpenOptions::new()
            .create_new(true)
            .write(true)
            .mode(0o600)
            .open(&temp)?;
        Ok(Staging {
            file,
            dir,
            temp,
            leaf,
        })
    }

    pub(super) fn scan(&self, path: &str, hidden: bool, recursive: bool) -> ResultType<Scan> {
        let base = relative(path)?;
        let mut scan = Scan::default();
        if recursive && !base.is_empty() {
            let (dir, leaf) = self.parent(base, "", false)?;
            let meta = fs::symlink_metadata(dir.path().join(leaf))?;
            if regular(&meta) {
                scan.files.push(entry(String::new(), &meta));
                return Ok(scan);
            }
        }
        let mut pending = vec![String::new()];
        let mut names = 0;
        let mut count = 0;
        while let Some(prefix) = pending.pop() {
            let current = join(base, &prefix);
            let dir = self.directory(&current, false)?;
            let mut empty = true;
            for item in fs::read_dir(dir.path())? {
                let item = item?;
                let Ok(name) = item.file_name().into_string() else {
                    continue;
                };
                if (!hidden && name.starts_with('.')) || validate(&name).is_err() {
                    continue;
                }
                let meta = item.metadata()?;
                if !regular(&meta) && !meta.is_dir() {
                    continue;
                }
                let name = join(&prefix, &name);
                names += name.len() + base.len() + 1;
                count += 1;
                if count > MAX_ENTRIES || names > MAX_NAMES {
                    bail!("Directory too large. Select a smaller folder.");
                }
                empty = false;
                if recursive && meta.is_dir() {
                    pending.push(name);
                } else {
                    scan.files.push(entry(name, &meta));
                }
            }
            if recursive && empty {
                scan.empty.push(FileDirectory {
                    path: format!("/{current}"),
                    ..Default::default()
                });
            }
        }
        Ok(scan)
    }
}

#[derive(Default)]
pub(super) struct Scan {
    pub files: Vec<FileEntry>,
    pub empty: Vec<FileDirectory>,
}

pub(super) struct Staging {
    pub file: File,
    dir: Root,
    temp: PathBuf,
    leaf: String,
}

impl Staging {
    pub(super) fn publish(self, modified: u64) -> ResultType<()> {
        if modified != 0 {
            let time = UNIX_EPOCH
                .checked_add(Duration::from_secs(modified))
                .ok_or_else(|| anyhow!("Invalid modification time"))?;
            self.file.set_modified(time)?;
        }
        self.file.sync_all()?;
        // hard_link creates the final name atomically and never replaces it.
        fs::hard_link(&self.temp, self.dir.path().join(&self.leaf))?;
        Ok(())
    }
}

impl Drop for Staging {
    fn drop(&mut self) {
        if let Err(err) = fs::remove_file(&self.temp) {
            hbb_common::log::trace!("Failed to clean up partial upload: {err}");
        }
    }
}
