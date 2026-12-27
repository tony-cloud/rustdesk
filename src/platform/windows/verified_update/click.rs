use super::{
    super::{
        get_install_info,
        installer_files::staging::StagingDirectory,
        installer_handoff::{directory, run_update},
        installer_shell::get_system_executable,
        is_cur_exe_the_installed, is_elevated, is_self_service_running, registered_install_version,
        HKLM_PREFIX,
    },
    path_for_cmd_environment, verified_msi_install_commands, InstallCommands, ProtectedInstallFile,
    ResultType, VERIFIED_EXE_FILENAME, VERIFIED_EXE_LAUNCH_FAILURE_EXIT_CODE,
    VERIFIED_UPDATE_COPY_FAILURE_EXIT_CODE,
};
use crate::{common::fork_update, ipc};
use hbb_common::{
    anyhow::Context,
    bail, config,
    tokio::{runtime::Runtime, sync::Semaphore},
};
use std::{
    fs,
    os::windows::process::CommandExt,
    process::{Command, Stdio},
};
use windows::Win32::System::Threading::CREATE_NO_WINDOW;

const POWERSHELL: &str = r"WindowsPowerShell\v1.0\powershell.exe";
const RESTART: &str = concat!(include_str!("restart.ps1"), "\nInvoke-Update");

pub(crate) fn can_install_fork_update(url: &str) -> bool {
    if crate::is_custom_client()
        || config::is_disable_installation()
        || !fork_update::signed_offer_available(url)
        || !is_cur_exe_the_installed()
        || !matches!(is_elevated(None), Ok(false))
        || !get_system_executable(POWERSHELL).is_ok_and(|path| path.is_file())
    {
        return false;
    }
    let Some(running) = fork_update::stable_version(crate::VERSION) else {
        return false;
    };
    matches!(registered_install_version(url.ends_with(".msi")), Ok(Some(v)) if v == running)
}

async fn confirm_host_idle() -> ResultType<()> {
    const TIMEOUT_MS: u64 = 1500;
    // Older hosts do not answer this query. Require an explicit idle reply.
    let mut host = ipc::connect(TIMEOUT_MS, "").await?;
    host.send(&ipc::Data::HasNoActiveConns(None)).await?;
    match host.next_timeout(TIMEOUT_MS).await? {
        Some(ipc::Data::HasNoActiveConns(Some(true))) => Ok(()),
        Some(ipc::Data::HasNoActiveConns(Some(false))) => {
            bail!("Close active sessions before updating")
        }
        _ => bail!("The host could not confirm that all sessions are closed"),
    }
}

fn check_installation(runtime: &Runtime, url: &str) -> ResultType<()> {
    if crate::managed_policy::installation_disabled() {
        bail!("Installation is disabled by policy");
    }
    if !can_install_fork_update(url) {
        bail!("This update is no longer available");
    }
    #[cfg(feature = "flutter")]
    if !crate::flutter::sessions::get_sessions().is_empty() {
        bail!("Close active sessions before updating");
    }
    if !crate::updater::has_no_active_conns() {
        bail!("Close active sessions before updating");
    }
    runtime
        .block_on(confirm_host_idle())
        .context("Could not confirm that the host is idle")
}

pub(crate) fn install_fork_update(runtime: &Runtime, url: &str) -> ResultType<()> {
    static UPDATE: Semaphore = Semaphore::const_new(1);
    let _permit = UPDATE
        .try_acquire()
        .context("An update is already running")?;
    check_installation(runtime, url)?;
    let directory = StagingDirectory::new(&directory::path()?)?;
    let download = directory.path().join("download.tmp");
    let hash = runtime.block_on(fork_update::download_verified_update(
        crate::VERSION,
        url,
        &download,
    ))?;
    let staged = ProtectedInstallFile::copy_verified(&download, &hash);
    fs::remove_file(&download)?;
    drop(directory);
    let staged = staged?;
    let script = if url.ends_with(".msi") {
        verified_msi_install_commands(staged.path(), true, true)?
    } else {
        let source = path_for_cmd_environment(staged.path())?;
        let origin = mark_internet_origin("RUSTDESK_VERIFIED_EXE");
        format!(
            "set \"RUSTDESK_VERIFIED_EXE=%RUSTDESK_OUTPUT_DIR%\\{VERIFIED_EXE_FILENAME}\"\r\n\
             copy /B /Y \"{source}\" \"%RUSTDESK_VERIFIED_EXE%\" > nul || exit /b {VERIFIED_UPDATE_COPY_FAILURE_EXIT_CODE}\r\n\
             {origin}start \"\" /wait \"%RUSTDESK_VERIFIED_EXE%\" --update --silent || exit /b {VERIFIED_EXE_LAUNCH_FAILURE_EXIT_CODE}"
        )
    };
    let waiter = restart_waiter(url)?;
    check_installation(runtime, url)?;
    run_update(
        InstallCommands {
            script,
            files: vec![staged],
        },
        waiter,
    )
}

fn restart_waiter(url: &str) -> ResultType<Command> {
    // The verified asset URL contains the exact tag covered by the release signature.
    let [major, minor, patch] = url
        .rsplit('/')
        .nth(1)
        .and_then(fork_update::stable_version)
        .context("Invalid update version")?;
    let (key, _, _, exe) = get_install_info();
    let service = is_self_service_running();
    // A normal GUI launch already starts the tray when the service is running.
    let tray = !service && crate::check_process("--tray", true);
    let mut waiter = Command::new(get_system_executable(POWERSHELL)?);
    waiter
        .args(["-NoProfile", "-NonInteractive", "-Command", RESTART])
        .env("TCDESK_GUI_PID", std::process::id().to_string())
        .env("TCDESK_EXE", exe)
        .env("TCDESK_KEY", key.trim_start_matches(HKLM_PREFIX))
        .env("TCDESK_VERSION", format!("{major}.{minor}.{patch}"))
        .env("TCDESK_MSI", if url.ends_with(".msi") { "1" } else { "0" })
        .env("TCDESK_SERVICE", if service { "1" } else { "0" })
        .env("TCDESK_TRAY", if tray { "1" } else { "0" })
        .creation_flags(CREATE_NO_WINDOW.0)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    Ok(waiter)
}

// The protected runner makes a binary copy, so mark the actual launch target.
pub(super) fn mark_internet_origin(variable: &str) -> String {
    format!(
        "(echo [ZoneTransfer]&echo ZoneId=3)>\"%{variable}%:Zone.Identifier\" || exit /b {VERIFIED_UPDATE_COPY_FAILURE_EXIT_CODE}\r\n"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_click_updates_propagate_msi_reboot_requests_to_the_waiter() {
        let cmd = get_system_executable("cmd.exe").unwrap();
        let path = std::env::temp_dir().join(format!("{}.bat", uuid::Uuid::new_v4()));
        for click in [true, false] {
            let script = verified_msi_install_commands(&path, true, click).unwrap();
            let (_, result) = script
                .split_once(" REBOOT=ReallySuppress /norestart\r\n")
                .unwrap();
            assert!(script.contains(" /qn LAUNCH_TRAY_APP=N"));
            for code in [1641, 3010] {
                fs::write(&path, format!("@cmd.exe /D /C exit {code}\r\n{result}")).unwrap();
                let status = Command::new(&cmd)
                    .env("BAT", &path)
                    .raw_arg(r#"/D /V:OFF /C ""%BAT%"""#)
                    .status()
                    .unwrap();
                fs::remove_file(&path).unwrap();
                assert_eq!(status.code(), Some(if click { code } else { 0 }));
            }
        }
    }

    #[test]
    fn restart_requires_the_signed_release_allowing_only_msi_package_revisions() {
        let cases = r#"
            if (!(Test-InstalledRelease '1.2.3' '1.2.3' 0)) { exit 1 }
            if (!(Test-InstalledRelease '1.2.3.45' '1.2.3' 1)) { exit 2 }
            if (Test-InstalledRelease '1.2.3.45' '1.2.3' 0) { exit 3 }
            if (Test-InstalledRelease '1.2.30.45' '1.2.3' 1) { exit 4 }
            if (Test-InstalledRelease '1.2.2' '1.2.3' 0) { exit 5 }
        "#;
        let output = Command::new(get_system_executable(POWERSHELL).unwrap())
            .args(["-NoProfile", "-NonInteractive", "-Command"])
            .arg(format!("{}\n{cases}", include_str!("restart.ps1")))
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
    }

    #[test]
    fn marks_the_runners_final_copy_as_an_internet_download() {
        let path = std::env::temp_dir().join(format!("{}.tmp", uuid::Uuid::new_v4()));
        fs::write(&path, b"fixture").unwrap();
        let status = std::process::Command::new(get_system_executable("cmd.exe").unwrap())
            .env("FILE", &path)
            .raw_arg(format!("/D /V:OFF /C {}", mark_internet_origin("FILE")))
            .status()
            .unwrap();
        let marker = fs::read_to_string(format!("{}:Zone.Identifier", path.display()));
        fs::remove_file(path).unwrap();
        assert!(status.success());
        assert_eq!(marker.unwrap(), "[ZoneTransfer]\r\nZoneId=3\r\n");
    }
}
