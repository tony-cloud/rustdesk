use super::{deployment_config, REMOVE_FILES};
use hbb_common::{anyhow::Context, bail, config::Config, ResultType};
use std::{
    fs::{self, File, OpenOptions},
    io::{ErrorKind, Read, Seek, Write},
    os::windows::{fs::OpenOptionsExt, io::AsRawHandle},
    path::{Component, Path, PathBuf, Prefix},
};
use windows::{
    core::{Owned, PCWSTR, PWSTR},
    Win32::{
        Foundation::{HANDLE, HLOCAL},
        Security::{
            Authorization::{ConvertSidToStringSidW, GetSecurityInfo, SE_FILE_OBJECT},
            OWNER_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR, PSID,
        },
        Storage::FileSystem::{
            FileDispositionInfo, GetDriveTypeW, GetFileInformationByHandle,
            SetFileInformationByHandle, BY_HANDLE_FILE_INFORMATION, DELETE,
            FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_REPARSE_POINT, FILE_DISPOSITION_INFO,
            FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_GENERIC_READ,
            FILE_GENERIC_WRITE, FILE_READ_ATTRIBUTES, FILE_SHARE_READ, READ_CONTROL,
        },
        System::{SystemInformation::GetSystemWindowsDirectoryW, WindowsProgramming::DRIVE_FIXED},
    },
};
use winreg::{
    enums::{HKEY_LOCAL_MACHINE, KEY_READ, KEY_WOW64_64KEY},
    RegKey,
};

const CONFIG: &str = r"AppData\Roaming\TcDesk\config";
const SYSTEM: &str = "S-1-5-18";
const ADMINS: &str = "S-1-5-32-544";
const SERVICE_PROFILES: [(&str, &str); 2] = [
    (r"ServiceProfiles\LocalService", "S-1-5-19"),
    (r"System32\config\systemprofile", SYSTEM),
];

fn windows_directory() -> ResultType<String> {
    let mut buffer = [0; 260];
    let len = unsafe { GetSystemWindowsDirectoryW(Some(&mut buffer)) } as usize;
    if len == 0 || len >= buffer.len() {
        bail!("Cannot determine the Windows directory");
    }
    Ok(String::from_utf16(&buffer[..len])?)
}

fn profile_path(windows: &str, path: &str) -> ResultType<PathBuf> {
    // Never expand environment variables inherited from the invoking user.
    for (variable, base) in [
        (
            "%SystemDrive%",
            windows.get(..2).context("Invalid Windows drive")?,
        ),
        ("%SystemRoot%", windows),
    ] {
        if path
            .get(..variable.len())
            .is_some_and(|s| s.eq_ignore_ascii_case(variable))
        {
            return Ok(format!("{base}{}", &path[variable.len()..]).into());
        }
    }
    Ok(path.into())
}

pub(super) fn scrub_profiles() -> ResultType<()> {
    let windows = windows_directory()?;
    let profiles = RegKey::predef(HKEY_LOCAL_MACHINE).open_subkey_with_flags(
        r"SOFTWARE\Microsoft\Windows NT\CurrentVersion\ProfileList",
        KEY_READ | KEY_WOW64_64KEY,
    )?;
    let default: String = profiles.get_value("Default")?;
    profile(&profile_path(&windows, &default)?, SYSTEM, None)?;
    for name in profiles.enum_keys() {
        let name = name?;
        let key = profiles.open_subkey_with_flags(&name, KEY_READ | KEY_WOW64_64KEY)?;
        let path: String = key.get_value("ProfileImagePath")?;
        let sid = name.strip_suffix(".bak").unwrap_or(&name);
        profile(&profile_path(&windows, &path)?, sid, None)?;
    }
    // hbb_common redirects the SYSTEM profile to LocalService even if its
    // ProfileList entry is missing.
    for (suffix, sid) in SERVICE_PROFILES {
        profile(&Path::new(&windows).join(suffix), sid, None)?;
    }
    Ok(())
}

pub(super) fn seed_host(contents: &[u8]) -> ResultType<()> {
    if crate::platform::current_process_user_sid_string()? != SYSTEM {
        bail!("Only the SYSTEM service can initialize the prepared image");
    }
    let windows = windows_directory()?;
    let path = Config::file();
    for (suffix, sid) in SERVICE_PROFILES {
        let root = Path::new(&windows).join(suffix);
        let file = root.join(CONFIG).join("TcDesk.toml");
        if file.as_os_str().eq_ignore_ascii_case(path.as_os_str()) {
            return profile(&root, sid, Some(contents));
        }
    }
    bail!("Unexpected TcDesk service configuration path");
}

fn profile(root: &Path, sid: &str, seed: Option<&[u8]>) -> ResultType<()> {
    let mut components = root.components();
    let Some(Component::Prefix(prefix)) = components.next() else {
        bail!("Expected an absolute Windows profile path");
    };
    let Prefix::Disk(letter) = prefix.kind() else {
        bail!("Expected a local Windows profile");
    };
    let drive = [letter as u16, b':' as u16, b'\\' as u16, 0];
    if components.next() != Some(Component::RootDir)
        || root.parent().is_none()
        || !components.all(|c| matches!(c, Component::Normal(_)))
        || unsafe { GetDriveTypeW(PCWSTR(drive.as_ptr())) } != DRIVE_FIXED
    {
        bail!("Invalid local profile path {}", root.display());
    }
    let config = root.join(CONFIG);
    // Pin each directory against renames until every file operation finishes.
    let mut guards = Vec::new();
    let ancestors = config.ancestors().collect::<Vec<_>>();
    for dir in ancestors.into_iter().rev().skip(1) {
        let owner = dir.starts_with(root).then_some(sid);
        if seed.is_some() && owner.is_some() && dir != root {
            match fs::create_dir(dir) {
                Ok(()) => {}
                Err(error) if error.kind() == ErrorKind::AlreadyExists => {}
                Err(error) => return Err(error.into()),
            }
        }
        let Some(guard) = checked_open(dir, owner, Entry::Directory)? else {
            if seed.is_some() {
                bail!("Missing service directory {}", dir.display());
            }
            return Ok(());
        };
        guards.push(guard);
    }
    if let Some(bytes) = seed {
        let file = checked_open(&config.join("TcDesk.toml"), Some(sid), Entry::Seed)?
            .context("Failed to create the TcDesk service configuration")?;
        return replace(file, bytes);
    }
    if let Some(mut file) = checked_open(&config.join("TcDesk2.toml"), Some(sid), Entry::Update)? {
        let mut bytes = Vec::new();
        (&mut file).take(1024 * 1024 + 1).read_to_end(&mut bytes)?;
        if bytes.len() > 1024 * 1024 {
            bail!("TcDesk2.toml is too large to prepare");
        }
        let deployment = deployment_config(&bytes)?;
        if deployment.as_bytes() != bytes {
            replace(file, deployment.as_bytes())?;
        }
    }
    for name in REMOVE_FILES {
        remove(&config.join(name), sid)?;
    }
    let peers = config.join("peers");
    if let Some(_guard) = checked_open(&peers, Some(sid), Entry::Directory)? {
        for entry in fs::read_dir(&peers)? {
            let path = entry?.path();
            if path
                .extension()
                .is_some_and(|ext| ext.eq_ignore_ascii_case("toml"))
            {
                remove(&path, sid)?;
            }
        }
    }
    Ok(())
}

fn replace(mut file: File, bytes: &[u8]) -> ResultType<()> {
    file.rewind()?;
    file.write_all(bytes)?;
    file.set_len(bytes.len() as u64)?;
    file.sync_all()?;
    Ok(())
}

fn remove(path: &Path, sid: &str) -> ResultType<()> {
    if let Some(file) = checked_open(path, Some(sid), Entry::Remove)? {
        let disposition = FILE_DISPOSITION_INFO {
            DeleteFile: true.into(),
        };
        unsafe {
            SetFileInformationByHandle(
                HANDLE(file.as_raw_handle()),
                FileDispositionInfo,
                &disposition as *const _ as *const _,
                std::mem::size_of_val(&disposition) as u32,
            )?;
        }
    }
    Ok(())
}

#[derive(PartialEq)]
enum Entry {
    Directory,
    Remove,
    Update,
    Seed,
}

fn checked_open(path: &Path, sid: Option<&str>, kind: Entry) -> ResultType<Option<File>> {
    let mut options = OpenOptions::new();
    let access = match kind {
        Entry::Directory => FILE_GENERIC_READ,
        Entry::Remove => FILE_READ_ATTRIBUTES | READ_CONTROL | DELETE,
        Entry::Update | Entry::Seed => FILE_GENERIC_READ | FILE_GENERIC_WRITE,
    };
    options
        .access_mode(access.0)
        .custom_flags((FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT).0)
        .share_mode(if kind == Entry::Directory {
            FILE_SHARE_READ.0
        } else {
            0
        });
    if kind == Entry::Seed {
        options.write(true).create(true);
    }
    let file = match options.open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error).with_context(|| format!("Cannot open {}", path.display())),
    };
    let handle = HANDLE(file.as_raw_handle());
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    unsafe { GetFileInformationByHandle(handle, &mut info)? };
    let directory = info.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY.0 != 0;
    if info.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT.0 != 0
        || directory != (kind == Entry::Directory)
        || (!directory && info.nNumberOfLinks != 1)
    {
        bail!("Unsafe TcDesk profile entry {}", path.display());
    }
    if let Some(sid) = sid {
        let owner = owner_sid(handle)?;
        if owner != sid && owner != SYSTEM && owner != ADMINS {
            bail!("Unexpected owner of {}", path.display());
        }
    }
    Ok(Some(file))
}

fn owner_sid(handle: HANDLE) -> ResultType<String> {
    let mut descriptor = PSECURITY_DESCRIPTOR::default();
    let mut owner = PSID::default();
    unsafe {
        GetSecurityInfo(
            handle,
            SE_FILE_OBJECT,
            OWNER_SECURITY_INFORMATION,
            Some(&mut owner),
            None,
            None,
            None,
            Some(&mut descriptor),
        )
        .ok()?;
        let _descriptor = Owned::new(HLOCAL(descriptor.0));
        if owner.0.is_null() {
            bail!("TcDesk profile entry has no owner");
        }
        let mut text = PWSTR::null();
        ConvertSidToStringSidW(owner, &mut text)?;
        let _text = Owned::new(HLOCAL(text.0.cast()));
        Ok(text.to_string()?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn image_preparation_rejects_linked_config_and_cleans_only_tcdesk() {
        let root = std::env::temp_dir().join(format!("tcdesk-image-{}", uuid::Uuid::new_v4()));
        let sid = crate::platform::current_process_user_sid_string().unwrap();
        let config = root.join(CONFIG);
        let peer = config.join(r"peers\123.toml");
        let host = config.join("TcDesk.toml");
        let settings = config.join("TcDesk2.toml");
        let other = root.join("other.toml");
        fs::create_dir_all(config.join("peers")).unwrap();
        fs::write(&other, "password = 'keep'").unwrap();
        fs::hard_link(&other, &settings).unwrap();
        assert!(profile(&root, &sid, None).is_err());
        assert_eq!(fs::read_to_string(&other).unwrap(), "password = 'keep'");
        fs::remove_file(&settings).unwrap();
        fs::write(&settings, "[options]\nkey = 'public'\ntotp = 'secret'").unwrap();
        fs::write(&host, "id = 'old'").unwrap();
        fs::write(&peer, "password = 'old'").unwrap();
        profile(&root, &sid, None).unwrap();
        assert!(!host.exists() && !peer.exists());
        let cleaned = fs::read_to_string(&settings).unwrap();
        assert!(cleaned.contains("public") && !cleaned.contains("secret"));
        profile(&root, &sid, Some(b"new")).unwrap();
        assert_eq!(fs::read(&host).unwrap(), b"new");
        assert_eq!(fs::read_to_string(&other).unwrap(), "password = 'keep'");
        fs::remove_dir_all(root).unwrap();
    }
}
