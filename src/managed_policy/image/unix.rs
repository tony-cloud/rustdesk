use super::{deployment_config, REMOVE_FILES};
use hbb_common::{
    anyhow::{ensure, Context},
    config::Config,
    libc, ResultType,
};
use std::{
    collections::BTreeSet,
    ffi::{CStr, CString, OsStr},
    fs::{self, File},
    io::{self, Read, Write},
    os::{
        fd::{AsRawFd, FromRawFd, IntoRawFd},
        unix::{ffi::OsStrExt, fs::MetadataExt},
    },
    path::{Component, Path, PathBuf},
};

#[cfg(target_os = "linux")]
const ROOT: &str = "/root";
#[cfg(target_os = "linux")]
const HOMES: &str = "/home";
#[cfg(target_os = "linux")]
const CONFIG: &str = ".config/tcdesk";
#[cfg(target_os = "macos")]
const ROOT: &str = "/private/var/root";
#[cfg(target_os = "macos")]
const HOMES: &str = "/Users";
#[cfg(target_os = "macos")]
const CONFIG: &str = "Library/Preferences/org.tonycloud.TcDesk";

// Pin each component. A user can replace a directory between a path check and
// an operation even when the service is stopped.
fn open_at(parent: &File, name: &CStr, flags: i32) -> io::Result<File> {
    let fd = unsafe {
        libc::openat(
            parent.as_raw_fd(),
            name.as_ptr(),
            flags | libc::O_CLOEXEC | libc::O_NOFOLLOW | libc::O_NONBLOCK,
            0o600 as libc::c_uint,
        )
    };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(unsafe { File::from_raw_fd(fd) })
}

fn directory(path: &Path, create: bool) -> ResultType<Option<File>> {
    ensure!(path.is_absolute(), "Invalid TcDesk profile path");
    let mut dir = File::open("/")?;
    for part in path.components().skip(1) {
        let Component::Normal(part) = part else {
            hbb_common::bail!("Invalid TcDesk profile path");
        };
        let name = CString::new(part.as_bytes())?;
        let flags = libc::O_DIRECTORY | libc::O_RDONLY;
        dir = match open_at(&dir, &name, flags) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                if !create {
                    return Ok(None);
                }
                if unsafe { libc::mkdirat(dir.as_raw_fd(), name.as_ptr(), 0o700) } != 0 {
                    return Err(io::Error::last_os_error().into());
                }
                dir.sync_all()?;
                open_at(&dir, &name, flags)?
            }
            result => result?,
        };
        if create {
            let metadata = dir.metadata()?;
            ensure!(
                metadata.uid() == 0 && metadata.mode() & 0o022 == 0,
                "Unsafe TcDesk service profile"
            );
        }
    }
    Ok(Some(dir))
}

fn for_each_entry(dir: &File, mut visit: impl FnMut(&CStr) -> ResultType<()>) -> ResultType<()> {
    let copy = dir.try_clone()?;
    let stream = unsafe { libc::fdopendir(copy.as_raw_fd()) };
    if stream.is_null() {
        return Err(io::Error::last_os_error().into());
    }
    let _ = copy.into_raw_fd();
    let result = (|| loop {
        let mut entry = std::mem::MaybeUninit::<libc::dirent>::uninit();
        let mut next = std::ptr::null_mut();
        let error = unsafe { libc::readdir_r(stream, entry.as_mut_ptr(), &mut next) };
        if error != 0 {
            return Err(io::Error::from_raw_os_error(error).into());
        }
        if next.is_null() {
            return Ok(());
        }
        let name = unsafe { CStr::from_ptr((*next).d_name.as_ptr()) };
        if !matches!(name.to_bytes(), b"." | b"..") {
            visit(name)?;
        }
    })();
    if unsafe { libc::closedir(stream) } != 0 {
        return Err(io::Error::last_os_error().into());
    }
    result
}

fn profiles() -> ResultType<BTreeSet<PathBuf>> {
    let mut homes = BTreeSet::from([PathBuf::from(ROOT)]);
    if let Some(dir) = directory(Path::new(HOMES), false)? {
        for_each_entry(&dir, |name| {
            let path = Path::new(HOMES).join(OsStr::from_bytes(name.to_bytes()));
            let metadata = fs::symlink_metadata(&path)?;
            ensure!(
                !metadata.is_symlink(),
                "Cannot prepare linked home {}",
                path.display()
            );
            if metadata.is_dir() {
                homes.insert(path);
            }
            Ok(())
        })?;
    }
    #[cfg(target_os = "linux")]
    {
        homes.insert(PathBuf::from("/etc/skel"));
        for entry in fs::read_to_string("/etc/passwd")?.lines() {
            let Some(path) = entry.split(':').nth(5) else {
                continue;
            };
            // Greeters use system UIDs and distro-specific account names.
            let home = Path::new(path);
            if home.is_absolute()
                && !matches!(path, "/" | "/bin" | "/sbin" | "/var/lock")
                && !["/dev", "/proc", "/sys", "/run", "/var/run"]
                    .iter()
                    .any(|base| home.starts_with(base))
            {
                homes.insert(home.to_owned());
            }
        }
    }
    Ok(homes)
}

pub(super) fn scrub_profiles() -> ResultType<()> {
    for home in profiles()? {
        let path = home.join(CONFIG);
        if let Some(profile) =
            directory(&path, false).with_context(|| format!("Cannot open {}", path.display()))?
        {
            scrub(&profile).with_context(|| format!("Cannot prepare {}", path.display()))?;
        }
    }
    Ok(())
}

fn regular_file(dir: &File, name: &CStr) -> ResultType<Option<File>> {
    let file = match open_at(dir, name, libc::O_RDONLY) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        result => result?,
    };
    let meta = file.metadata()?;
    ensure!(
        meta.is_file() && meta.nlink() == 1,
        "TcDesk files must be regular files without extra hard links"
    );
    Ok(Some(file))
}

fn remove_file(dir: &File, name: &CStr) -> ResultType<()> {
    if regular_file(dir, name)?.is_some()
        && unsafe { libc::unlinkat(dir.as_raw_fd(), name.as_ptr(), 0) } != 0
    {
        return Err(io::Error::last_os_error().into());
    }
    Ok(())
}

fn replace(dir: &File, name: &CStr, data: &[u8], owner: u32) -> ResultType<()> {
    let tmp = CString::new(format!(".tcdesk-{}", uuid::Uuid::new_v4().simple()))?;
    let mut file = open_at(dir, &tmp, libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL)?;
    let result = (|| -> ResultType<()> {
        file.write_all(data)?;
        if owner != file.metadata()?.uid()
            && unsafe { libc::fchown(file.as_raw_fd(), owner, !0) } != 0
        {
            return Err(io::Error::last_os_error().into());
        }
        file.sync_all()?;
        let fd = dir.as_raw_fd();
        if unsafe { libc::renameat(fd, tmp.as_ptr(), fd, name.as_ptr()) } != 0 {
            return Err(io::Error::last_os_error().into());
        }
        Ok(())
    })();
    if result.is_err() {
        remove_file(dir, &tmp)?;
    }
    result
}

fn scrub(dir: &File) -> ResultType<()> {
    let deployment = CString::new("TcDesk2.toml")?;
    if let Some(file) = regular_file(dir, &deployment)? {
        let owner = file.metadata()?.uid();
        let mut bytes = Vec::new();
        file.take(1024 * 1024 + 1).read_to_end(&mut bytes)?;
        ensure!(bytes.len() <= 1024 * 1024, "TcDesk2.toml is too large");
        replace(
            dir,
            &deployment,
            deployment_config(&bytes)?.as_bytes(),
            owner,
        )?;
    }
    for name in REMOVE_FILES {
        remove_file(dir, &CString::new(*name)?)?;
    }
    match open_at(
        dir,
        &CString::new("peers")?,
        libc::O_DIRECTORY | libc::O_RDONLY,
    ) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => (),
        result => {
            let peers = result?;
            for_each_entry(&peers, |file| {
                if file.to_bytes().ends_with(b".toml") {
                    remove_file(&peers, file)?;
                }
                Ok(())
            })?;
            peers.sync_all()?;
        }
    }
    dir.sync_all()?;
    Ok(())
}

pub(super) fn seed_host(contents: &[u8]) -> ResultType<()> {
    let profile = Path::new(ROOT).join(CONFIG);
    let file = Config::file();
    #[cfg(target_os = "macos")]
    let file = if file.starts_with("/var/root") {
        Path::new("/private").join(file.strip_prefix("/")?)
    } else {
        file
    };
    ensure!(
        file == profile.join("TcDesk.toml"),
        "Start TcDesk with the standard root service profile"
    );
    let dir = directory(&profile, true)?.context("Missing TcDesk service profile")?;
    replace(&dir, &CString::new("TcDesk.toml")?, contents, 0)?;
    dir.sync_all()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    #[test]
    fn prepare_strips_copied_credentials_without_following_links() {
        let temp = std::env::temp_dir()
            .canonicalize()
            .unwrap()
            .join(uuid::Uuid::new_v4().to_string());
        fs::create_dir(&temp).unwrap();
        let dir = File::open(&temp).unwrap();
        let victim = temp.join("unrelated");
        fs::write(&victim, b"keep").unwrap();
        fs::write(temp.join("TcDesk.toml"), b"copied identity").unwrap();
        fs::write(temp.join("TcDesk_local.toml"), b"account token").unwrap();
        fs::create_dir(temp.join("peers")).unwrap();
        fs::write(temp.join("peers/123.toml"), b"peer password").unwrap();
        symlink(&victim, temp.join("TcDesk2.toml")).unwrap();
        assert!(scrub(&dir).is_err());
        assert_eq!(fs::read(&victim).unwrap(), b"keep");
        fs::remove_file(temp.join("TcDesk2.toml")).unwrap();
        scrub(&dir).unwrap();
        assert!(!temp.join("TcDesk.toml").exists());
        assert!(!temp.join("TcDesk_local.toml").exists());
        assert!(!temp.join("peers/123.toml").exists());
        assert_eq!(fs::read(&victim).unwrap(), b"keep");
        fs::remove_dir_all(temp).unwrap();
    }
}
