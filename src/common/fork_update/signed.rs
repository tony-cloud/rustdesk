use super::{latest_update, Asset, Release, RELEASE_DOWNLOAD};
use hbb_common::{
    anyhow::{anyhow, Context},
    bail,
    base64::{engine::general_purpose::STANDARD, Engine as _},
    sodiumoxide::{self, crypto::sign},
    tokio::{
        fs,
        io::{AsyncWrite, AsyncWriteExt},
        time::timeout,
    },
    ResultType,
};
use reqwest::{header, Client, Response, StatusCode, Url};
use sha2::{Digest, Sha256};
use std::{collections::HashMap, path::Path, sync::Mutex, time::Duration};

const DOMAIN: &[u8] = b"TcDesk release checksums v1\norg.tonycloud.tcdesk\ntony-cloud/rustdesk\n";
const PIN: &str = include_str!("../../../res/update/tcdesk-release.pub");
const IDLE_TIMEOUT: Duration = Duration::from_secs(30);
static OFFER_URL: Mutex<Option<String>> = Mutex::new(None);

fn public_key(pin: &str) -> Option<sign::PublicKey> {
    let text = pin
        .strip_suffix("\r\n")
        .or_else(|| pin.strip_suffix('\n'))
        .unwrap_or(pin);
    let bytes = STANDARD.decode(text).ok()?;
    sign::PublicKey::from_slice(&bytes)
}

pub(crate) fn signing_available() -> bool {
    public_key(PIN).is_some()
}

pub(super) fn remember_offer(offer: Option<&Offer>) {
    *OFFER_URL.lock().unwrap() = offer.map(|offer| offer.package.browser_download_url.clone());
}

pub(crate) fn signed_offer_available(expected_url: &str) -> bool {
    OFFER_URL.lock().unwrap().as_deref() == Some(expected_url)
}

pub(super) struct Offer {
    tag: String,
    package: Asset,
    sums: Asset,
    signature: Asset,
}

fn sha256(asset: &Asset) -> Option<&str> {
    let hash = asset.digest.as_ref()?.as_str()?.strip_prefix("sha256:")?;
    canonical_sha256(hash).then_some(hash)
}

fn canonical_sha256(hash: &str) -> bool {
    hash.len() == 64
        && hash
            .bytes()
            .all(|c| c.is_ascii_digit() || matches!(c, b'a'..=b'f'))
}

impl Offer {
    pub(super) fn select(release: &Release, package: &Asset) -> Option<Self> {
        if ![".exe", ".msi", ".dmg", ".deb", ".rpm", ".pkg.tar.zst"]
            .iter()
            .any(|suffix| package.name.ends_with(*suffix))
        {
            return None;
        }
        let tag = &release.tag_name;
        let unique = |name: &str, limit| {
            let mut assets = release.assets.iter().filter(|asset| asset.name == name);
            let asset = assets.next()?;
            if assets.next().is_some()
                || asset.browser_download_url != format!("{RELEASE_DOWNLOAD}{tag}/{name}")
                || asset.state != "uploaded"
                || asset.size == 0
                || asset.size > limit
                || sha256(asset).is_none()
            {
                return None;
            }
            Some(asset.clone())
        };
        let signature = unique("SHA256SUMS.sig", 89)?;
        if signature.size < 88 {
            return None;
        }
        Some(Self {
            tag: tag.clone(),
            package: unique(&package.name, 512 * 1024 * 1024)?,
            sums: unique("SHA256SUMS", 1024 * 1024)?,
            signature,
        })
    }

    fn verify(&self, key: &sign::PublicKey, sums: &[u8], signature: &[u8]) -> ResultType<()> {
        let raw = STANDARD.decode(signature.strip_suffix(b"\n").unwrap_or(signature))?;
        let signature = sign::Signature::from_bytes(&raw)
            .map_err(|_| anyhow!("Invalid release signature encoding"))?;
        let message = [DOMAIN, self.tag.as_bytes(), b"\n", sums].concat();
        sodiumoxide::init().map_err(|_| anyhow!("Could not initialize update verification"))?;
        if !sign::verify_detached(&signature, &message, key) {
            bail!("Invalid release signature");
        }
        let mut records = HashMap::new();
        let sums = std::str::from_utf8(sums)?
            .strip_suffix('\n')
            .context("Incomplete SHA256SUMS")?;
        for line in sums.split('\n') {
            let (hash, name) = line.split_once("  ").context("Malformed SHA256SUMS")?;
            if !canonical_sha256(hash)
                || !name.starts_with(|c: char| c.is_ascii_alphanumeric())
                || !name
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || b".-_".contains(&c))
                || records.insert(name, hash).is_some()
            {
                bail!("Invalid or duplicate SHA256SUMS record");
            }
        }
        let hash = records
            .get(self.package.name.as_str())
            .context("Package missing from SHA256SUMS")?;
        if Some(*hash) != sha256(&self.package) {
            bail!("Signed checksum does not match the release asset");
        }
        Ok(())
    }
}

fn redirect_url(location: &str) -> ResultType<Url> {
    let url = Url::parse(location)?;
    if !(location.starts_with("https://release-assets.githubusercontent.com/")
        || location.starts_with("https://objects.githubusercontent.com/"))
        || !url.path().starts_with("/github-production-release-asset/")
        || url.fragment().is_some()
    {
        bail!("Invalid update redirect");
    }
    Ok(url)
}

async fn request(client: &Client, url: Url) -> ResultType<Response> {
    let request = client
        .get(url)
        .header(header::USER_AGENT, "tony-cloud-rustdesk")
        .header(header::ACCEPT_ENCODING, "identity")
        .timeout(Duration::from_secs(600));
    Ok(timeout(IDLE_TIMEOUT, request.send())
        .await?
        .map_err(reqwest::Error::without_url)?)
}

async fn transfer(
    client: &Client,
    asset: &Asset,
    output: &mut (impl AsyncWrite + Unpin),
) -> ResultType<String> {
    let mut response = request(client, Url::parse(&asset.browser_download_url)?).await?;
    if matches!(response.status().as_u16(), 301 | 302 | 303 | 307 | 308) {
        let location = response
            .headers()
            .get(header::LOCATION)
            .context("Missing update redirect")?;
        response = request(client, redirect_url(location.to_str()?)?).await?;
    }
    if response.status() != StatusCode::OK
        || response.content_length() != Some(asset.size)
        || response
            .headers()
            .get(header::CONTENT_TYPE)
            .is_some_and(|value| {
                value
                    .to_str()
                    .map_or(true, |s| s.to_ascii_lowercase().contains("html"))
            })
    {
        bail!("Unexpected release asset response");
    }
    let mut magic: &[u8] = if asset.name.ends_with(".exe") {
        b"MZ"
    } else if asset.name.ends_with(".msi") {
        b"\xd0\xcf\x11\xe0\xa1\xb1\x1a\xe1"
    } else if asset.name.ends_with(".deb") {
        b"!<arch>\n"
    } else if asset.name.ends_with(".rpm") {
        b"\xed\xab\xee\xdb"
    } else if asset.name.ends_with(".pkg.tar.zst") {
        b"\x28\xb5\x2f\xfd"
    } else {
        b""
    };
    let mut remaining = asset.size;
    let mut hash = Sha256::new();
    while let Some(chunk) = timeout(IDLE_TIMEOUT, response.chunk())
        .await?
        .map_err(reqwest::Error::without_url)?
    {
        remaining = remaining
            .checked_sub(chunk.len() as u64)
            .context("Oversized release asset")?;
        let prefix = chunk.len().min(magic.len());
        if chunk[..prefix] != magic[..prefix] {
            bail!("Unexpected update package format");
        }
        magic = &magic[prefix..];
        hash.update(&chunk);
        output.write_all(&chunk).await?;
    }
    output.flush().await?;
    let hash = format!("{:x}", hash.finalize());
    if !magic.is_empty() || remaining != 0 || Some(hash.as_str()) != sha256(asset) {
        bail!("Release asset size or checksum mismatch");
    }
    Ok(hash)
}

pub(crate) async fn download_verified_update(
    installed: &str,
    expected_url: &str,
    destination: &Path,
) -> ResultType<String> {
    let key = public_key(PIN).context("Missing update signing key")?;
    let update = latest_update(installed).await?;
    let offer = update
        .signed
        .filter(|_| update.download == expected_url)
        .context("Signed update no longer available")?;
    let client = crate::hbbs_http::create_release_check_client()?;
    let mut sums = Vec::new();
    let mut signature = Vec::new();
    transfer(&client, &offer.sums, &mut sums).await?;
    transfer(&client, &offer.signature, &mut signature).await?;
    offer.verify(&key, &sums, &signature)?;

    let mut file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(destination)
        .await?;
    let result = transfer(&client, &offer.package, &mut file).await;
    drop(file);
    if result.is_err() {
        fs::remove_file(destination)
            .await
            .context("Could not remove partial update")?;
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::common::fork_update::{select_update, RELEASE_PAGE};
    use serde_json::{json, Value};

    const TAG: &str = "v1.5.11";
    const PACKAGE: &str = "tcdesk-1.5.11-x86_64.exe";

    fn release() -> Value {
        let assets = [PACKAGE, "SHA256SUMS", "SHA256SUMS.sig"].map(|name| {
            json!({
                "name": name,
                "browser_download_url": format!("{RELEASE_DOWNLOAD}{TAG}/{name}"),
                "state": "uploaded",
                "size": 89,
                "digest": format!("sha256:{:x}", Sha256::digest(b"MZ fixture")),
            })
        });
        json!({
            "tag_name": TAG, "html_url": format!("{RELEASE_PAGE}{TAG}"),
            "draft": false, "prerelease": false, "assets": assets,
        })
    }

    fn offer(release: &Value) -> Option<Offer> {
        select_update(
            &serde_json::to_vec(release).unwrap(),
            "1.5.10",
            "x86_64.exe",
        )
        .unwrap()
        .signed
    }

    #[test]
    fn requires_the_signed_checksum_for_this_tag_and_package() {
        sodiumoxide::init().unwrap();
        let (key, secret) = sign::gen_keypair();
        assert!(public_key("").is_none());
        assert_eq!(
            public_key(&format!("{}\r\n", STANDARD.encode(key.0))),
            Some(key)
        );
        let sign = |sums: &str| {
            let message = format!(
                "TcDesk release checksums v1\norg.tonycloud.tcdesk\ntony-cloud/rustdesk\nv1.5.11\n{sums}"
            );
            let signature = sign::sign_detached(message.as_bytes(), &secret);
            STANDARD.encode(signature.to_bytes())
        };
        let mut offer = offer(&release()).unwrap();
        let sums = format!("{:x}  {PACKAGE}\n", Sha256::digest(b"MZ fixture"));
        let signature = sign(&sums) + "\n";
        offer
            .verify(&key, sums.as_bytes(), signature.as_bytes())
            .unwrap();
        for bad in [
            sums.repeat(2),
            format!("{}  {PACKAGE}\n", "0".repeat(64)),
            format!("{sums}bad line\n"),
            format!("{sums}{}  ../other.exe\n", "1".repeat(64)),
        ] {
            assert!(offer
                .verify(&key, bad.as_bytes(), sign(&bad).as_bytes())
                .is_err());
        }
        assert!(offer
            .verify(&key, sums.trim_end().as_bytes(), signature.as_bytes())
            .is_err());
        offer.tag = "1.5.11".into();
        assert!(offer
            .verify(&key, sums.as_bytes(), signature.as_bytes())
            .is_err());
    }

    #[test]
    fn selects_signed_offers_only_for_matching_desktop_installers() {
        let release = release().to_string();
        for (suffix, package) in [
            ("aarch64.dmg", "aarch64.dmg"),
            ("x86_64.deb", "x86_64.deb"),
            ("armv7-sciter.deb", "armv7-sciter.deb"),
            (".aarch64.rpm", "0.aarch64.rpm"),
            (".x86_64-suse.rpm", "0.x86_64-suse.rpm"),
            ("-x86_64.pkg.tar.zst", "0-x86_64.pkg.tar.zst"),
        ] {
            let name = format!("tcdesk-1.5.11-{package}");
            let select = |name: &str| {
                select_update(release.replace(PACKAGE, name).as_bytes(), "1.5.10", suffix)
                    .unwrap()
                    .signed
            };
            assert_eq!(select(&name).unwrap().package.name, name);
            assert!(select(&name.replace("1.5.11", "1.5.12")).is_none());
            for variant in ["tcdesk-cli-", "tcdesk-host-"] {
                assert!(select(&name.replace("tcdesk-", variant)).is_none());
            }
        }
        for suffix in ["x86_64.AppImage", "x86_64.flatpak", "aarch64-signed.apk"] {
            let body = release.replace("x86_64.exe", suffix);
            let update = select_update(body.as_bytes(), "1.5.10", suffix).unwrap();
            assert!(!update.download.is_empty() && update.signed.is_none());
        }
    }

    #[test]
    fn unsigned_or_ambiguous_offers_allow_only_manual_downloads() {
        let mut bad = release();
        bad["assets"][0]["digest"] = Value::Null;
        let update =
            select_update(&serde_json::to_vec(&bad).unwrap(), "1.5.10", "x86_64.exe").unwrap();
        assert!(update.signed.is_none());
        assert_eq!(
            update.download,
            format!("{RELEASE_DOWNLOAD}{TAG}/{PACKAGE}")
        );
        let mut bad = release();
        bad["assets"][1]["browser_download_url"] = json!("https://example.com/SHA256SUMS");
        assert!(offer(&bad).is_none());
        let mut bad = release();
        let duplicate = bad["assets"][0].clone();
        bad["assets"].as_array_mut().unwrap().push(duplicate);
        assert!(offer(&bad).is_none());
    }

    #[test]
    fn redirects_only_to_github_release_assets() {
        let url = "https://release-assets.githubusercontent.com/github-production-release-asset/123/pkg?query";
        assert!(redirect_url(url).is_ok());
        for invalid in [
            url.replace("https:", "http:"),
            url.replace(".com/", ".com:443/"),
            url.replace(".com/", ".com@other.example/"),
            url.replace("asset/123", "asset/../123"),
            format!("{url}#fragment"),
        ] {
            assert!(redirect_url(&invalid).is_err());
        }
    }
}
