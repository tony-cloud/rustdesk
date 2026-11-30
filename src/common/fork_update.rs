use hbb_common::{anyhow::Context, bail, ResultType};
use serde::Deserialize;

const LATEST_RELEASE: &str = "https://api.github.com/repos/tony-cloud/rustdesk/releases/latest";
const RELEASE_PAGE: &str = "https://github.com/tony-cloud/rustdesk/releases/tag/";
const MAX_RESPONSE_BYTES: usize = 1024 * 1024;

#[derive(Deserialize)]
struct Release {
    tag_name: String,
    html_url: String,
    draft: bool,
    prerelease: bool,
}

fn stable_version(tag: &str) -> Option<[u16; 3]> {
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

fn download_page(body: &[u8], installed: &str) -> ResultType<String> {
    let release: Release = serde_json::from_slice(body)?;
    let installed = stable_version(installed).context("Invalid installed version")?;
    let Some(version) = stable_version(&release.tag_name) else {
        return Ok(String::new());
    };
    if release.draft || release.prerelease || version <= installed {
        return Ok(String::new());
    }
    let page = format!("{RELEASE_PAGE}{}", release.tag_name);
    if release.html_url != page {
        bail!("Unexpected GitHub release page for the update tag");
    }
    Ok(page)
}

pub(super) async fn latest_download_page(installed: &str) -> ResultType<String> {
    let mut response = crate::hbbs_http::create_release_check_client()?
        .get(LATEST_RELEASE)
        .header(reqwest::header::USER_AGENT, "tony-cloud-rustdesk")
        .header(reqwest::header::ACCEPT, "application/vnd.github+json")
        .send()
        .await?;
    let status = response.status();
    if status == reqwest::StatusCode::NOT_FOUND {
        return Ok(String::new());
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
    download_page(&body, installed)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn response(tag: &str, url: &str, draft: bool, prerelease: bool) -> Vec<u8> {
        serde_json::to_vec(&serde_json::json!({
            "tag_name": tag,
            "html_url": url,
            "draft": draft,
            "prerelease": prerelease,
        }))
        .unwrap()
    }

    #[test]
    fn offers_a_newer_stable_fork_release() {
        assert_eq!(crate::get_app_name(), "TcDesk");
        assert!(!crate::is_custom_client());
        for tag in ["v1.5.10", "1.5.10", "v2.0.0"] {
            let url = format!("{RELEASE_PAGE}{tag}");
            assert_eq!(
                download_page(&response(tag, &url, false, false), "1.5.9").unwrap(),
                url,
            );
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
            assert!(download_page(&response(tag, &url, draft, prerelease), "1.5.3")
                .unwrap()
                .is_empty());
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
            assert!(download_page(&response("v1.5.4", url, false, false), "1.5.3").is_err());
        }
    }
}
