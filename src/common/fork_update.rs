use hbb_common::{anyhow::Context, bail, ResultType};
use serde::Deserialize;

#[cfg(any(windows, target_os = "macos", target_os = "linux", test))]
mod signed;
#[cfg(any(windows, target_os = "macos", target_os = "linux"))]
pub(crate) use signed::{download_verified_update, signed_offer_available, signing_available};

const LATEST_RELEASE: &str = "https://api.github.com/repos/tony-cloud/rustdesk/releases/latest";
const RELEASE_PAGE: &str = "https://github.com/tony-cloud/rustdesk/releases/tag/";
const RELEASE_DOWNLOAD: &str = "https://github.com/tony-cloud/rustdesk/releases/download/";
const MAX_RESPONSE_BYTES: usize = 1024 * 1024;

#[derive(Deserialize)]
struct Release {
    tag_name: String,
    html_url: String,
    draft: bool,
    prerelease: bool,
    #[serde(default)]
    assets: Vec<Asset>,
}

#[derive(Deserialize)]
#[cfg_attr(
    any(windows, target_os = "macos", target_os = "linux", test),
    derive(Clone)
)]
struct Asset {
    name: String,
    browser_download_url: String,
    state: String,
    size: u64,
    #[cfg(any(windows, target_os = "macos", target_os = "linux", test))]
    digest: Option<serde_json::Value>,
}

#[derive(Default)]
pub(super) struct Update {
    pub page: String,
    pub download: String,
    #[cfg(any(windows, target_os = "macos", target_os = "linux", test))]
    signed: Option<signed::Offer>,
}

#[cfg(any(target_os = "windows", test))]
fn windows_suffix(arch: &str, current_exe_installed: bool, msi_installed: bool) -> String {
    let ext = if current_exe_installed && msi_installed {
        "msi"
    } else {
        "exe"
    };
    format!("{arch}.{ext}")
}

fn package_suffix() -> Option<String> {
    use std::env::consts::{ARCH, OS};

    match (OS, ARCH) {
        ("macos", "x86_64" | "aarch64") => Some(format!("{ARCH}.dmg")),
        ("windows", "x86") => Some("x86-sciter.exe".into()),
        #[cfg(target_os = "windows")]
        ("windows", "x86_64" | "aarch64") => Some(windows_suffix(
            ARCH,
            crate::platform::is_cur_exe_the_installed(),
            crate::platform::is_msi_installed().unwrap_or(false),
        )),
        // Flutter adds ABI offsets to split APK version codes, so a universal APK can be older.
        ("android", "x86_64" | "aarch64") => Some(format!("{ARCH}-signed.apk")),
        ("android", "arm") => Some("armv7-signed.apk".into()),
        #[cfg(target_os = "linux")]
        ("linux", "x86_64" | "aarch64" | "arm") => {
            use std::path::Path;

            let arch = if ARCH == "arm" { "armv7" } else { ARCH };
            let sciter = if cfg!(feature = "flutter") {
                ""
            } else {
                "-sciter"
            };
            if Path::new("/.flatpak-info").exists() {
                return Some(format!("{arch}{sciter}.flatpak"));
            }
            if std::env::var_os("APPIMAGE").is_none() && crate::platform::is_installed() {
                if let Some(suffix) = crate::platform::installed_fork_update_suffix() {
                    return Some(suffix);
                }
                let deb_arch = match ARCH {
                    "x86_64" => "amd64",
                    "aarch64" => "arm64",
                    _ => "armhf",
                };
                let dpkg = Path::new("/var/lib/dpkg/info");
                if dpkg.join("tcdesk.list").exists()
                    || dpkg.join(format!("tcdesk:{deb_arch}.list")).exists()
                {
                    return Some(format!("{arch}{sciter}.deb"));
                }
                if arch == "x86_64" && Path::new("/etc/arch-release").exists() {
                    return Some("-x86_64.pkg.tar.zst".into());
                }
                if Path::new("/usr/bin/rpm").exists() {
                    let suse = if Path::new("/etc/zypp").exists() {
                        "-suse"
                    } else {
                        ""
                    };
                    return Some(format!(".{arch}{suse}.rpm"));
                }
            }
            Some(format!("{arch}.AppImage"))
        }
        _ => None,
    }
}

pub(crate) fn stable_version(tag: &str) -> Option<[u16; 3]> {
    let version = tag.strip_prefix('v').unwrap_or(tag);
    let mut parts = version.split('.');
    let mut numbers = [0; 3];
    for number in &mut numbers {
        let part = parts.next()?;
        if !part.bytes().all(|byte| byte.is_ascii_digit())
            || (part.len() > 1 && part.starts_with('0'))
        {
            return None;
        }
        *number = part.parse().ok()?;
    }
    (parts.next().is_none() && numbers != [0; 3]).then_some(numbers)
}

fn select_update(body: &[u8], installed: &str, suffix: &str) -> ResultType<Update> {
    let release: Release = serde_json::from_slice(body)?;
    let installed = stable_version(installed).context("Invalid installed version")?;
    let Some(version) = stable_version(&release.tag_name) else {
        return Ok(Update::default());
    };
    if release.draft || release.prerelease || version <= installed {
        return Ok(Update::default());
    }
    let page = format!("{RELEASE_PAGE}{}", release.tag_name);
    if release.html_url != page {
        bail!("Unexpected GitHub release page for the update tag");
    }
    let version = release.tag_name.trim_start_matches('v');
    let prefix = format!("tcdesk-{version}-");
    for asset in &release.assets {
        let Some(build) = asset
            .name
            .strip_prefix(&prefix)
            .and_then(|s| s.strip_suffix(suffix))
        else {
            continue;
        };
        // RPM and Arch filenames include a numeric package release before the architecture.
        if suffix.ends_with(".rpm") || suffix.ends_with(".pkg.tar.zst") {
            if build.is_empty() || !build.bytes().all(|b| b.is_ascii_digit()) {
                continue;
            }
        } else if !build.is_empty() {
            continue;
        }
        let download = format!("{RELEASE_DOWNLOAD}{}/{}", release.tag_name, asset.name);
        if asset.browser_download_url == download && asset.state == "uploaded" && asset.size > 0 {
            return Ok(Update {
                page,
                download,
                #[cfg(any(windows, target_os = "macos", target_os = "linux", test))]
                signed: signed::Offer::select(&release, asset),
            });
        }
    }
    Ok(Update::default())
}

pub(super) async fn latest_update(installed: &str) -> ResultType<Update> {
    #[cfg(any(windows, target_os = "macos", target_os = "linux"))]
    signed::remember_offer(None);
    #[cfg(target_os = "linux")]
    let suffix = hbb_common::tokio::task::spawn_blocking(package_suffix).await?;
    #[cfg(not(target_os = "linux"))]
    let suffix = package_suffix();
    let Some(suffix) = suffix else {
        return Ok(Update::default());
    };
    let mut response = crate::hbbs_http::create_release_check_client()?
        .get(LATEST_RELEASE)
        .header(reqwest::header::USER_AGENT, "tony-cloud-rustdesk")
        .header(reqwest::header::ACCEPT, "application/vnd.github+json")
        .send()
        .await?;
    let status = response.status();
    if status == reqwest::StatusCode::NOT_FOUND {
        return Ok(Update::default());
    }
    if !status.is_success() {
        bail!("Software update check failed with HTTP status: {status}");
    }
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await? {
        if chunk.len() > MAX_RESPONSE_BYTES - body.len() {
            bail!("Software update response exceeds {MAX_RESPONSE_BYTES} bytes");
        }
        body.extend_from_slice(&chunk);
    }
    let update = select_update(&body, installed, &suffix)?;
    #[cfg(any(windows, target_os = "macos", target_os = "linux"))]
    if signing_available() {
        signed::remember_offer(update.signed.as_ref());
    }
    Ok(update)
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
pub(crate) fn idle_for_installation() -> bool {
    // A disconnected terminal can still have a running shell that the user can resume.
    crate::updater::has_no_active_conns()
        && crate::terminal_service::list_services()
            .iter()
            .all(|service| service.terminal_count == 0)
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
pub(crate) fn check_installation(
    runtime: &hbb_common::tokio::runtime::Runtime,
    url: &str,
) -> ResultType<()> {
    use crate::ipc;
    use std::io::{Error, ErrorKind};

    if hbb_common::config::is_disable_installation() {
        bail!("Installation is disabled by policy");
    }
    if crate::is_custom_client() || !crate::platform::can_install_fork_update(url) {
        bail!("This update is no longer available");
    }
    #[cfg(feature = "flutter")]
    if !crate::flutter::sessions::get_sessions().is_empty() {
        bail!("Close active sessions before updating");
    }
    if !idle_for_installation() {
        bail!("Close active sessions before updating");
    }
    const TIMEOUT_MS: u64 = 1500;
    let mut host = match runtime.block_on(ipc::connect(TIMEOUT_MS, "")) {
        Ok(host) => host,
        Err(err) => {
            // A GUI without a host can update even when there is no IPC listener.
            let no_listener = matches!(
                err.downcast_ref::<Error>().map(Error::kind),
                Some(ErrorKind::NotFound | ErrorKind::ConnectionRefused)
            );
            if no_listener && !crate::platform::fork_update_requires_host_ipc() {
                return Ok(());
            }
            return Err(err).context("Could not connect to the host to check for active sessions");
        }
    };
    let reply = runtime
        .block_on(async {
            host.send(&ipc::Data::HasNoActiveConns(None)).await?;
            host.next_timeout(TIMEOUT_MS).await
        })
        .context("Could not confirm that the host is idle")?;
    match reply {
        Some(ipc::Data::HasNoActiveConns(Some(true))) => Ok(()),
        Some(ipc::Data::HasNoActiveConns(Some(false))) => {
            bail!("Close active sessions before updating")
        }
        _ => bail!("The host could not confirm that all sessions are closed"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn response(tag: &str, url: &str, draft: bool, prerelease: bool) -> Vec<u8> {
        let name = format!("tcdesk-{}-aarch64.dmg", tag.trim_start_matches('v'));
        serde_json::to_vec(&serde_json::json!({
            "tag_name": tag,
            "html_url": url,
            "draft": draft,
            "prerelease": prerelease,
            "assets": [{
                "name": name,
                "browser_download_url": format!("{RELEASE_DOWNLOAD}{tag}/{name}"),
                "state": "uploaded",
                "size": 1024,
            }],
        }))
        .unwrap()
    }

    #[test]
    fn offers_a_newer_stable_fork_release() {
        for tag in ["v1.5.10", "1.5.10", "v2.0.0"] {
            let url = format!("{RELEASE_PAGE}{tag}");
            let body = response(tag, &url, false, false);
            let update = select_update(&body, "1.5.9", "aarch64.dmg").unwrap();
            assert_eq!(update.page, url);
            assert_eq!(
                update.download,
                format!(
                    "{RELEASE_DOWNLOAD}{tag}/tcdesk-{}-aarch64.dmg",
                    tag.trim_start_matches('v')
                ),
            );
            assert!(select_update(&body, "1.5.9", "x86_64.dmg")
                .unwrap()
                .download
                .is_empty());
        }
    }

    #[test]
    fn offers_msi_only_to_the_installed_windows_executable() {
        let page = format!("{RELEASE_PAGE}v1.5.4");
        let body = response("v1.5.4", &page, false, false);
        let mut release: serde_json::Value = serde_json::from_slice(&body).unwrap();
        let asset = |ext: &str| {
            let name = format!("tcdesk-1.5.4-x86_64.{ext}");
            serde_json::json!({
                "name": name,
                "browser_download_url": format!("{RELEASE_DOWNLOAD}v1.5.4/{name}"),
                "state": "uploaded",
                "size": 1024,
            })
        };
        release["assets"] = serde_json::json!([asset("msi"), asset("exe")]);
        let body = serde_json::to_vec(&release).unwrap();
        for (installed, msi, ext) in [
            (false, true, "exe"),
            (true, true, "msi"),
            (true, false, "exe"),
        ] {
            let suffix = windows_suffix("x86_64", installed, msi);
            let update = select_update(&body, "1.5.3", &suffix).unwrap();
            assert_eq!(
                update.download,
                format!("{RELEASE_DOWNLOAD}v1.5.4/tcdesk-1.5.4-x86_64.{ext}")
            );
        }
    }

    #[test]
    fn matches_platform_packages_and_numeric_linux_release_numbers() {
        for (suffix, package) in [
            ("aarch64-signed.apk", "aarch64-signed.apk"),
            ("x86_64.deb", "x86_64.deb"),
            ("armv7-sciter.deb", "armv7-sciter.deb"),
            (".aarch64.rpm", "0.aarch64.rpm"),
            (".x86_64-suse.rpm", "12.x86_64-suse.rpm"),
            ("-x86_64.pkg.tar.zst", "1-x86_64.pkg.tar.zst"),
        ] {
            let page = format!("{RELEASE_PAGE}v1.5.4");
            let body = response("v1.5.4", &page, false, false);
            let body = String::from_utf8(body)
                .unwrap()
                .replace("aarch64.dmg", package);
            let update = select_update(body.as_bytes(), "1.5.3", suffix).unwrap();
            assert_eq!(
                update.download,
                format!("{RELEASE_DOWNLOAD}v1.5.4/tcdesk-1.5.4-{package}")
            );
            let bad = body.replace("tcdesk-1.5.4-", "tcdesk-1.5.4-other-");
            assert!(select_update(bad.as_bytes(), "1.5.3", suffix)
                .unwrap()
                .download
                .is_empty());
        }
    }

    #[test]
    fn skips_old_and_unstable_releases() {
        for (tag, draft, prerelease) in [
            ("1.3.7-20250201", false, false),
            ("v1.5.3", false, false),
            ("v1.5.4", true, false),
            ("v1.5.4", false, true),
            ("v1.5.4-rc1", false, false),
            ("v1.5.%34", false, false),
            ("v1.5.+4", false, false),
            ("v1.5.04", false, false),
        ] {
            let url = format!("{RELEASE_PAGE}{tag}");
            assert!(select_update(
                &response(tag, &url, draft, prerelease),
                "1.5.3",
                "aarch64.dmg"
            )
            .unwrap()
            .download
            .is_empty());
        }
    }

    #[test]
    fn skips_missing_incomplete_or_untrusted_downloads() {
        let page = format!("{RELEASE_PAGE}v1.5.4");
        let body = response("v1.5.4", &page, false, false);
        for (key, value) in [
            ("browser_download_url", serde_json::json!(page)),
            (
                "browser_download_url",
                serde_json::json!("https://example.com/tcdesk-1.5.4-aarch64.dmg"),
            ),
            ("state", serde_json::json!("starter")),
            ("size", serde_json::json!(0)),
            ("name", serde_json::json!("tcdesk-1.5.4-x86_64.dmg")),
        ] {
            let mut release: serde_json::Value = serde_json::from_slice(&body).unwrap();
            release["assets"][0][key] = value;
            let update = select_update(
                &serde_json::to_vec(&release).unwrap(),
                "1.5.3",
                "aarch64.dmg",
            )
            .unwrap();
            assert!(update.download.is_empty() && update.page.is_empty());
        }
    }

    #[test]
    fn rejects_mismatched_and_untrusted_pages() {
        for url in [
            "https://github.com/rustdesk/rustdesk/releases/tag/v1.5.4",
            "http://github.com/tony-cloud/rustdesk/releases/tag/v1.5.4",
            "https://github.com:443/tony-cloud/rustdesk/releases/tag/v1.5.4",
            "https://github.com/tony-cloud/rustdesk/releases/tag/v1.5.5",
            "https://github.com/tony-cloud/rustdesk/releases/tag/v1.5.%34",
            "https://github.com/tony-cloud/rustdesk/releases/tag/v1.5.4?foo=bar",
        ] {
            assert!(select_update(
                &response("v1.5.4", url, false, false),
                "1.5.3",
                "aarch64.dmg"
            )
            .is_err());
        }
    }
}
