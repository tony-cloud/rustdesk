pub(super) fn password_authorized(authority: &str) -> bool {
    url::Url::parse(authority)
        .is_ok_and(|url| url.scheme() == "https" && url.origin().ascii_serialization() == authority)
        && machine_policy_matches(authority)
}

#[cfg(windows)]
fn machine_policy_matches(authority: &str) -> bool {
    use winreg::{
        enums::{HKEY_LOCAL_MACHINE, KEY_READ, KEY_WOW64_64KEY, REG_SZ},
        types::ToRegValue,
        RegKey,
    };

    crate::platform::is_cur_exe_the_installed()
        && RegKey::predef(HKEY_LOCAL_MACHINE)
            .open_subkey_with_flags(
                r"Software\Policies\TonyCloud\TcDesk",
                KEY_READ | KEY_WOW64_64KEY,
            )
            .and_then(|key| key.get_raw_value("ManagedDevicePasswordAuthority"))
            .is_ok_and(|value| {
                value.vtype == REG_SZ && value.bytes == authority.to_reg_value().bytes
            })
}

#[cfg(target_os = "macos")]
fn machine_policy_matches(authority: &str) -> bool {
    use core_foundation::{
        base::TCFType,
        propertylist::{CFPropertyList, CFPropertyListRef},
        string::{CFString, CFStringRef},
    };

    extern "C" {
        fn CFPreferencesAppValueIsForced(key: CFStringRef, application: CFStringRef) -> u8;
        fn CFPreferencesCopyAppValue(
            key: CFStringRef,
            application: CFStringRef,
        ) -> CFPropertyListRef;
    }

    let Ok(exe) = std::env::current_exe() else {
        return false;
    };
    if exe.parent()
        != Some(std::path::Path::new(
            "/Applications/TcDesk.app/Contents/MacOS",
        ))
    {
        return false;
    }

    let key = CFString::new("ManagedDevicePasswordAuthority");
    let domain = CFString::new("org.tonycloud.tcdesk");
    let key = key.as_concrete_TypeRef();
    let domain = domain.as_concrete_TypeRef();
    unsafe {
        if CFPreferencesAppValueIsForced(key, domain) == 0 {
            return false;
        }
        let value = CFPreferencesCopyAppValue(key, domain);
        !value.is_null()
            && CFPropertyList::wrap_under_create_rule(value)
                .downcast::<CFString>()
                .is_some_and(|value| value == CFString::new(authority))
    }
}

#[cfg(target_os = "linux")]
fn machine_policy_matches(authority: &str) -> bool {
    use hbb_common::libc;
    use std::{
        fs::{self, OpenOptions},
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
    if !["/", "/etc", "/etc/tcdesk"]
        .into_iter()
        .all(|dir| fs::symlink_metadata(dir).is_ok_and(|m| m.is_dir() && trusted(&m)))
    {
        return false;
    }
    let Ok(file) = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open("/etc/tcdesk/managed-device-password-authority")
    else {
        return false;
    };
    if !file.metadata().is_ok_and(|m| m.is_file() && trusted(&m)) {
        return false;
    }
    file_matches(file, authority)
}

#[cfg(any(target_os = "linux", test))]
fn file_matches(file: impl std::io::Read, authority: &str) -> bool {
    use std::io::Read;

    let mut value = String::new();
    file.take(authority.len() as u64 + 2)
        .read_to_string(&mut value)
        .is_ok()
        && value.strip_suffix('\n').unwrap_or(&value) == authority
}

#[cfg(test)]
mod tests {
    #[test]
    fn password_requires_a_canonical_https_authority() {
        for authority in [
            "",
            "http://fleet.example",
            "https://fleet.example/path",
            "https://fleet.example/",
        ] {
            assert!(!super::password_authorized(authority));
        }
    }

    #[test]
    fn policy_file_must_match_the_whole_authority() {
        let authority = "https://fleet.example";
        assert!(super::file_matches(authority.as_bytes(), authority));
        assert!(super::file_matches(
            "https://fleet.example\n".as_bytes(),
            authority
        ));
        for value in ["", "https://other.example", "https://fleet.example\nextra"] {
            assert!(!super::file_matches(value.as_bytes(), authority));
        }
    }
}
