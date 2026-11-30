use hbb_common::config;
use std::sync::OnceLock;

static MANAGED: OnceLock<bool> = OnceLock::new();

pub(crate) fn initialize() {
    MANAGED.get_or_init(|| {
        if crate::get_app_name() != config::DEFAULT_APP_NAME || !machine_policy_enabled() {
            return false;
        }
        config::OVERWRITE_SETTINGS
            .write()
            .unwrap()
            .insert("stop-service".to_owned(), String::new());
        true
    });
}

pub(crate) fn is_enabled() -> bool {
    MANAGED.get().copied().unwrap_or(false)
}

#[cfg(windows)]
fn machine_policy_enabled() -> bool {
    use winreg::{
        enums::{HKEY_LOCAL_MACHINE, KEY_READ, KEY_WOW64_64KEY},
        RegKey,
    };

    crate::platform::is_cur_exe_the_installed()
        && RegKey::predef(HKEY_LOCAL_MACHINE)
            .open_subkey_with_flags(r"Software\Policies\TonyCloud\TcDesk", KEY_READ | KEY_WOW64_64KEY)
            .and_then(|key| key.get_value::<u32, _>("ManagedService"))
            .is_ok_and(|value| value == 1)
}

#[cfg(target_os = "macos")]
fn machine_policy_enabled() -> bool {
    use core_foundation::{
        base::TCFType,
        string::{CFString, CFStringRef},
    };

    extern "C" {
        fn CFPreferencesAppValueIsForced(key: CFStringRef, application: CFStringRef) -> u8;
        fn CFPreferencesGetAppBooleanValue(
            key: CFStringRef,
            application: CFStringRef,
            valid: *mut u8,
        ) -> u8;
    }

    let Ok(exe) = std::env::current_exe() else {
        return false;
    };
    let Some(directory) = exe.parent() else {
        return false;
    };
    if directory != std::path::Path::new("/Applications/TcDesk.app/Contents/MacOS") {
        return false;
    }

    let key = CFString::new("ManagedService");
    let domain = CFString::new("org.tonycloud.tcdesk");
    let key = key.as_concrete_TypeRef();
    let domain = domain.as_concrete_TypeRef();
    let mut valid = 0;
    unsafe {
        CFPreferencesAppValueIsForced(key, domain) != 0
            && CFPreferencesGetAppBooleanValue(key, domain, &mut valid) != 0
            && valid != 0
    }
}

#[cfg(target_os = "linux")]
fn machine_policy_enabled() -> bool {
    use hbb_common::libc;
    use std::{
        fs::{self, OpenOptions},
        io::Read,
        os::unix::fs::{MetadataExt, OpenOptionsExt},
        path::Path,
    };

    let Ok(exe) = std::env::current_exe() else {
        return false;
    };
    if exe != Path::new("/usr/share/tcdesk/tcdesk") && exe != Path::new("/usr/bin/tcdesk") {
        return false;
    }

    let trusted = |m: &fs::Metadata| m.uid() == 0 && m.mode() & 0o022 == 0;
    if !["/etc", "/etc/tcdesk"]
        .into_iter()
        .all(|dir| fs::symlink_metadata(dir).is_ok_and(|m| m.is_dir() && trusted(&m)))
    {
        return false;
    }
    let Ok(file) = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open("/etc/tcdesk/managed-service")
    else {
        return false;
    };
    if !file.metadata().is_ok_and(|m| m.is_file() && trusted(&m)) {
        return false;
    }
    let mut value = Vec::new();
    file.take(3).read_to_end(&mut value).is_ok() && matches!(value.as_slice(), b"1" | b"1\n")
}

pub(crate) fn is_running() -> bool {
    #[cfg(windows)]
    return crate::platform::is_self_service_running();
    #[cfg(target_os = "macos")]
    return std::process::Command::new("/bin/launchctl")
        .args(["print", "system/org.tonycloud.TcDesk_service"])
        .output()
        .is_ok_and(|output| {
            output.status.success()
                && String::from_utf8_lossy(&output.stdout)
                    .lines()
                    .any(|line| line.trim() == "state = running")
        });
    #[cfg(target_os = "linux")]
    return std::process::Command::new("systemctl")
        .args(["is-active", "--quiet", "tcdesk.service"])
        .status()
        .is_ok_and(|status| status.success());
}
