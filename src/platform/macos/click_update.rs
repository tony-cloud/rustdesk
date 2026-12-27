use super::{
    copy_and_verify_dmg_file, get_logged_in_uids, get_server_start_time,
    read_bundle_plist_value, try_remove_temp_update_dir, update_me_from_source,
    verified_dmg::create_dmg_mount_point, verified_dmg_path, ResultType, UpdateSource,
};
use crate::common::fork_update;
use hbb_common::{
    anyhow::Context,
    bail, config, libc,
    sysinfo::System,
    tokio::{runtime::Runtime, sync::Semaphore},
};
use std::{env, ffi::CString, fs, path::Path};

const APP: &str = "/Applications/TcDesk.app";
const EXECUTABLE: &str = "/Applications/TcDesk.app/Contents/MacOS/TcDesk";
const BUNDLE_ID: &str = "org.tonycloud.tcdesk";

extern "C" {
    fn IsTcDeskUpdateBundle(version: *const libc::c_char) -> bool;
    fn QuitAfterForkUpdate();
}

pub(super) fn process_arch() -> ResultType<&'static str> {
    match env::consts::ARCH {
        "x86_64" => Ok("x86_64"),
        "aarch64" => Ok("arm64"),
        _ => bail!("Unsupported Mac architecture"),
    }
}

fn target_version<'a>(url: &'a str, installed: &str, arch: &str) -> Option<&'a str> {
    let (release, filename) = url.rsplit_once('/')?;
    let tag = release.rsplit_once('/')?.1;
    let version = tag.strip_prefix('v').unwrap_or(tag);
    (fork_update::stable_version(tag)? > fork_update::stable_version(installed)?
        && filename == format!("tcdesk-{version}-{arch}.dmg"))
    .then_some(version)
}

pub(crate) fn can_install_fork_update(url: &str) -> bool {
    if !cfg!(feature = "flutter")
        || !crate::is_main()
        || crate::is_custom_client()
        || config::is_disable_installation()
        || crate::get_full_name() != "org.tonycloud.TcDesk"
        || !fork_update::signed_offer_available(url)
        || process_arch().is_err()
        || target_version(url, crate::VERSION, env::consts::ARCH).is_none()
    {
        return false;
    }
    let exe = Path::new(EXECUTABLE);
    env::current_exe().is_ok_and(|path| path == exe)
        && exe.canonicalize().is_ok_and(|path| path == exe)
        && CString::new(crate::VERSION)
            .is_ok_and(|version| unsafe { IsTcDeskUpdateBundle(version.as_ptr()) })
}

pub(crate) fn fork_update_requires_host_ipc() -> bool {
    crate::platform::managed_service::is_running()
        || crate::common::is_server_running()
        || get_server_start_time(&mut System::new(), Path::new(EXECUTABLE)).is_some()
}

fn check_installation(runtime: &Runtime, url: &str) -> ResultType<()> {
    let uid = unsafe { libc::geteuid() };
    if uid == 0 || !crate::ipc::is_current_user_active() || get_logged_in_uids() != [uid] {
        bail!("Sign in as the only active Mac user before updating");
    }
    let app = Path::new(APP);
    if read_bundle_plist_value(app, "CFBundleIdentifier")? != BUNDLE_ID
        || read_bundle_plist_value(app, "CFBundleExecutable")? != "TcDesk"
        || read_bundle_plist_value(app, "CFBundleShortVersionString")? != crate::VERSION
    {
        bail!("The installed TcDesk app has changed. Reopen it before updating");
    }
    fork_update::check_installation(runtime, url)
}

pub(crate) fn install_fork_update(runtime: &Runtime, url: &str) -> ResultType<()> {
    static UPDATE: Semaphore = Semaphore::const_new(1);
    let permit = UPDATE
        .try_acquire()
        .context("An update is already running")?;
    check_installation(runtime, url)?;
    let version = target_version(url, crate::VERSION, env::consts::ARCH)
        .context("This update is no longer available")?;
    let directory = create_dmg_mount_point()?;
    let download = format!("{directory}/download.dmg");
    let result = (|| -> ResultType<()> {
        let hash = runtime.block_on(fork_update::download_verified_update(
            crate::VERSION,
            url,
            Path::new(&download),
        ))?;
        let verified = copy_and_verify_dmg_file(&download, &hash, None)?;
        fs::remove_file(&download)?;
        check_installation(runtime, url)?;
        // Stopping the launch agent kills its process group, which the GUI can inherit.
        unsafe {
            if libc::getpgrp() != libc::getpid() && libc::setpgid(0, 0) == -1 {
                return Err(std::io::Error::last_os_error())
                    .context("Could not separate the updater from the TcDesk service");
            }
        }
        update_me_from_source(UpdateSource::ForkDmg {
            path: verified_dmg_path(&verified)?.to_owned(),
            expected_sha256: hash,
            version: version.to_owned(),
        })
    })();
    try_remove_temp_update_dir(Some(&directory));
    result?;
    // Keep the handoff single-flight until the main queue processes termination.
    permit.forget();
    unsafe { QuitAfterForkUpdate() };
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_newer_matching_gui_disk_images_can_replace_the_installed_app() {
        let select = |name: &str| {
            let url = format!("https://github.com/tony-cloud/rustdesk/releases/download/v1.5.13/{name}");
            target_version(&url, "1.5.12", "x86_64").map(str::to_owned)
        };
        assert_eq!(select("tcdesk-1.5.13-x86_64.dmg").as_deref(), Some("1.5.13"));
        assert_eq!(select("tcdesk-1.5.13-aarch64.dmg"), None);
        assert_eq!(select("tcdesk-1.5.14-x86_64.dmg"), None);
        assert_eq!(select("tcdesk-cli-1.5.13-macos-x86_64.zip"), None);
        assert_eq!(
            target_version("/v1.5.12/tcdesk-1.5.12-x86_64.dmg", "1.5.12", "x86_64"),
            None
        );
    }
}
