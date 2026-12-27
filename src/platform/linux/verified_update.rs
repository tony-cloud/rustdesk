use crate::common::fork_update;
use hbb_common::{
    anyhow::{ensure, Context},
    bail, config, libc, log,
    tokio::{runtime::Runtime, sync::Semaphore},
    users, ResultType,
};
use std::{
    env,
    fs::{self, File},
    io::{self, Read},
    os::unix::{
        fs::{DirBuilderExt, OpenOptionsExt},
        process::CommandExt,
    },
    path::Path,
    process::{self, Command, Stdio},
    sync::Mutex,
};

const EXE: &str = "/usr/share/tcdesk/tcdesk";
const SCRIPT: &str = include_str!("verified_update.sh");
static SUFFIX: Mutex<Option<String>> = Mutex::new(None);

fn command(mode: &str) -> Command {
    let mut cmd = if mode == "install" {
        let mut pkexec = Command::new("/usr/bin/pkexec");
        pkexec.args(["--disable-internal-agent", "/bin/sh"]);
        pkexec
    } else {
        Command::new("/bin/sh")
    };
    let arch = match env::consts::ARCH {
        "arm" => "armv7",
        other => other,
    };
    let ui = if cfg!(feature = "flutter") {
        "flutter"
    } else {
        "sciter"
    };
    cmd.env_clear().current_dir("/").args([
        "-c",
        SCRIPT,
        "tcdesk-update",
        mode,
        arch,
        ui,
        crate::VERSION,
    ]);
    cmd
}

fn probe() -> Option<String> {
    if cfg!(feature = "rkmpp")
        || users::get_effective_uid() == 0
        || env::args_os().nth(1).is_some()
        || env::current_exe().ok()? != Path::new(EXE)
        || env::var_os("APPIMAGE").is_some()
        || Path::new("/.flatpak-info").exists()
        // A GUI spawned from the service's tray can inherit its cgroup.
        || fs::read_to_string("/proc/self/cgroup")
            .ok()?
            .lines()
            .any(|line| line.split('/').any(|part| part == "tcdesk.service"))
    {
        return None;
    }
    let result = command("probe").output().ok()?;
    if !result.status.success() {
        return None;
    }
    let suffix = String::from_utf8(result.stdout).ok()?;
    Some(suffix.strip_suffix('\n')?.to_owned())
}

pub(crate) fn installed_fork_update_suffix() -> Option<String> {
    let suffix = probe();
    *SUFFIX.lock().unwrap() = suffix.clone();
    suffix
}

fn offer_version<'a>(url: &'a str, suffix: &str) -> Option<(&'a str, &'a str)> {
    let (page, name) = url.rsplit_once('/')?;
    let tag = page.rsplit_once('/')?.1;
    if fork_update::stable_version(tag)? <= fork_update::stable_version(crate::VERSION)? {
        return None;
    }
    let version = tag.strip_prefix('v').unwrap_or(tag);
    let build = name
        .strip_prefix(&format!("tcdesk-{version}-"))?
        .strip_suffix(suffix)?;
    if build.is_empty() != suffix.ends_with(".deb") || !build.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    Some((version, build))
}

pub(crate) fn can_install_fork_update(url: &str) -> bool {
    !crate::is_custom_client()
        && !config::is_disable_installation()
        && fork_update::signed_offer_available(url)
        && SUFFIX
            .lock()
            .unwrap()
            .as_deref()
            .is_some_and(|suffix| offer_version(url, suffix).is_some())
}

fn tcdesk_process(args: &[&str]) -> bool {
    super::any_process(None, "cmdline", |line| {
        let mut words = line.split_ascii_whitespace();
        words
            .next()
            .is_some_and(|exe| exe.rsplit('/').next() == Some("tcdesk"))
            && words.next().is_some_and(|arg| args.contains(&arg))
    })
}

pub(crate) fn fork_update_requires_host_ipc() -> bool {
    !command("host")
        .output()
        .is_ok_and(|out| out.status.success())
        || tcdesk_process(&["--service", "--server"])
}

fn outgoing_session() -> bool {
    #[cfg(feature = "flutter")]
    if !crate::flutter::sessions::get_sessions().is_empty() {
        return true;
    }
    // Sciter opens each outgoing connection in a separate process.
    tcdesk_process(&[
        "--connect",
        "--play",
        "--file-transfer",
        "--view-camera",
        "--port-forward",
        "--terminal",
        "--terminal-admin",
        "--rdp",
    ])
}

fn check(runtime: &Runtime, url: &str, suffix: &str) -> ResultType<()> {
    ensure!(
        probe().as_deref() == Some(suffix),
        "The installed package changed"
    );
    fork_update::check_installation(runtime, url)?;
    if outgoing_session() {
        bail!("Close active sessions before updating");
    }
    Ok(())
}

fn stage(runtime: &Runtime, url: &str) -> ResultType<(File, String)> {
    let dir = Path::new("/tmp").join(format!("tcdesk-update-{}", uuid::Uuid::new_v4()));
    fs::DirBuilder::new().mode(0o700).create(&dir)?;
    let path = dir.join("download");
    let result = (|| {
        let hash = runtime.block_on(fork_update::download_verified_update(
            crate::VERSION,
            url,
            &path,
        ))?;
        let file = File::options()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(&path)?;
        ensure!(file.metadata()?.is_file(), "Invalid update file");
        Ok((file, hash))
    })();
    fs::remove_dir_all(&dir)?;
    result
}

pub(crate) fn install_fork_update(runtime: &Runtime, url: &str) -> ResultType<()> {
    static UPDATE: Semaphore = Semaphore::const_new(1);
    let _permit = UPDATE
        .try_acquire()
        .context("An update is already running")?;
    let suffix = SUFFIX
        .lock()
        .unwrap()
        .clone()
        .context("No installed package")?;
    let (version, build) = offer_version(url, &suffix).context("Unexpected update package")?;
    check(runtime, url, &suffix)?;
    let (mut file, hash) = stage(runtime, url)?;
    check(runtime, url, &suffix)?;
    let mut child = command("install")
        .args([&suffix, version, &hash, build])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()?;
    // Authorization may take a while. Recheck sessions before sending any
    // bytes. The elevated process never opens a path supplied by the user.
    let transfer = (|| -> ResultType<()> {
        let mut ready = [0; 6];
        child
            .stdout
            .take()
            .context("Missing installer output")?
            .read_exact(&mut ready)?;
        ensure!(&ready == b"ready\n", "Unexpected installer response");
        check(runtime, url, &suffix)?;
        let mut input = child.stdin.take().context("Missing installer input")?;
        io::copy(&mut file, &mut input)?;
        Ok(())
    })();
    let status = child.wait()?;
    if matches!(status.code(), Some(126 | 127)) {
        bail!("Update authorization was cancelled or denied");
    }
    transfer?;
    ensure!(
        status.success(),
        "Package upgrade or service restoration failed ({status})"
    );
    drop(file);
    if !fork_update::idle_for_installation() || outgoing_session() {
        bail!("Update installed. Reopen TcDesk after closing active sessions");
    }

    // Keep the desktop session environment and wait until this instance has
    // released its IPC listener. The system service has its own lifecycle.
    Command::new("/bin/sh")
        .args([
            "-c",
            r#"while kill -0 "$1" 2>/dev/null; do /usr/bin/sleep 0.2; done; exec "$2""#,
            "tcdesk-reopen",
        ])
        .arg(process::id().to_string())
        .arg(EXE)
        .process_group(0)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .context("Update installed. Reopen TcDesk manually")?;
    log::info!("Updated TcDesk to {version}");
    crate::server::input_service::fix_key_down_timeout_at_exit();
    process::exit(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn update_must_match_the_installed_linux_build() {
        let base =
            "https://github.com/tony-cloud/rustdesk/releases/download/v99.1.0/tcdesk-99.1.0-";
        for (name, suffix, build) in [
            ("x86_64.deb", "x86_64.deb", ""),
            ("armv7-sciter.deb", "armv7-sciter.deb", ""),
            ("0.aarch64.rpm", ".aarch64.rpm", "0"),
            ("1.aarch64-suse.rpm", ".aarch64-suse.rpm", "1"),
            ("13-x86_64.pkg.tar.zst", "-x86_64.pkg.tar.zst", "13"),
        ] {
            assert_eq!(
                offer_version(&format!("{base}{name}"), suffix),
                Some(("99.1.0", build))
            );
        }
        for (name, suffix) in [
            ("arm64-rkmpp.deb", "aarch64.deb"),
            ("x86_64-sciter.deb", "x86_64.deb"),
            ("1.x86_64-suse.rpm", ".x86_64.rpm"),
            ("0.aarch64.rpm", ".aarch64-suse.rpm"),
            ("x86_64.deb", "armv7-sciter.deb"),
            ("-x86_64.pkg.tar.zst", "-x86_64.pkg.tar.zst"),
        ] {
            assert_eq!(offer_version(&format!("{base}{name}"), suffix), None);
        }
    }
}
