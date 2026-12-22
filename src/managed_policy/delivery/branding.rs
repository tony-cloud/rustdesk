use super::{
    catalog_sha256, digest, read_record, store, Authority, Disposition, Proof, Record, Signed,
    State, STANDARD, URL_SAFE_NO_PAD,
};
use hbb_common::{
    anyhow::{ensure, Context},
    base64::Engine,
    log, ResultType,
};
use serde_derive::{Deserialize, Serialize};
use serde_json::json;
use std::{
    io::{Cursor, Read},
    sync::Mutex,
};

const MAX_RESPONSE: usize = 512 * 1024;
const MAX_PNG: usize = 300 * 1024;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Metadata {
    schema_version: u32,
    authority: String,
    device_guid: String,
    enrollment_id: String,
    nonce: String,
    #[serde(deserialize_with = "serde::Deserialize::deserialize")]
    tenant_guid: Option<String>,
    client_title: String,
    accent_color: String,
    #[serde(deserialize_with = "serde::Deserialize::deserialize")]
    logo_sha256: Option<String>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Reply {
    branding: Signed,
    #[serde(deserialize_with = "serde::Deserialize::deserialize")]
    logo_png: Option<String>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Cache {
    local_enrollment: String,
    reply: Reply,
}

#[derive(PartialEq, Serialize)]
struct Branding {
    tenant_guid: Option<String>,
    client_title: String,
    accent_color: String,
    logo_png: Option<String>,
    #[serde(skip)]
    logo_sha256: Option<String>,
}

impl Reply {
    fn verify(
        &mut self,
        record: &Record,
        nonce: Option<&str>,
        previous: Option<&Branding>,
    ) -> ResultType<Branding> {
        let metadata: Metadata =
            serde_json::from_slice(&self.branding.verify_branding(&record.public_key)?)?;
        ensure!(
            metadata.schema_version == 1
                && metadata.authority == record.authority
                && metadata.device_guid == record.device_guid
                && metadata.enrollment_id == record.enrollment_id
                && URL_SAFE_NO_PAD.decode(&metadata.nonce)?.len() == 32
                && nonce.map_or(true, |expected| metadata.nonce == expected),
            "branding does not match enrollment or challenge"
        );
        let title = &metadata.client_title;
        let color = &metadata.accent_color;
        ensure!(
            !title.is_empty()
                && title.trim() == title
                && title.chars().count() <= 64
                && !title.chars().any(|c| c.is_control()
                    || matches!(c, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}'))
                && color.len() == 7
                && color.starts_with('#')
                && color[1..].bytes().all(|b| b.is_ascii_hexdigit()),
            "invalid branding title or accent color"
        );
        if let Some(tenant) = &metadata.tenant_guid {
            uuid::Uuid::parse_str(tenant)?;
        } else {
            ensure!(
                title == "TcDesk" && color == "#007ACC" && metadata.logo_sha256.is_none(),
                "missing branding tenant"
            );
        }
        if let Some(expected) = &metadata.logo_sha256 {
            if self.logo_png.is_none() {
                self.logo_png = previous.and_then(|value| value.logo_png.clone());
            }
            let encoded = self.logo_png.as_deref().context("missing branding logo")?;
            ensure!(encoded.len() <= MAX_PNG * 4 / 3, "branding logo too large");
            let png = STANDARD.decode(encoded)?;
            ensure!(digest(&png) == *expected, "branding logo digest mismatch");
            let mut reader =
                image::io::Reader::with_format(Cursor::new(png), image::ImageFormat::Png);
            let mut limits = image::io::Limits::default();
            limits.max_image_width = Some(512);
            limits.max_image_height = Some(128);
            limits.max_alloc = Some(8 * 1024 * 1024);
            reader.limits(limits);
            let image = reader.decode()?;
            ensure!(
                image.width() == 512 && image.height() == 128,
                "invalid branding logo dimensions"
            );
        } else {
            ensure!(self.logo_png.is_none(), "unexpected branding logo");
        }
        Ok(Branding {
            tenant_guid: metadata.tenant_guid,
            client_title: metadata.client_title,
            accent_color: metadata.accent_color,
            logo_png: self.logo_png.clone(),
            logo_sha256: metadata.logo_sha256,
        })
    }
}

impl Cache {
    fn read(bytes: &[u8], record: &Record) -> ResultType<Branding> {
        let mut cache: Self = serde_json::from_slice(bytes)?;
        ensure!(
            cache.local_enrollment == record.local_enrollment,
            "branding belongs to another local enrollment"
        );
        cache.reply.verify(record, None, None)
    }
}

fn cached(record: &Record) -> Option<Branding> {
    match store::branding()
        .and_then(|bytes| bytes.map(|data| Cache::read(&data, record)).transpose())
    {
        Ok(value) => value,
        Err(_) => {
            log::trace!("Ignoring unavailable or invalid managed branding cache");
            None
        }
    }
}

#[cfg(feature = "flutter")]
pub(crate) fn current() -> String {
    if let Ok(State::Applied(_, record, snapshot)) = read_record() {
        if snapshot.disposition == Disposition::Active {
            if let Some(value) = cached(&record) {
                return json!(value).to_string();
            }
        }
    }
    "{}".to_owned()
}

#[cfg(feature = "flutter")]
pub(crate) fn watcher() -> impl FnMut() {
    let fingerprint = || store::branding().ok().flatten().map(|bytes| digest(&bytes));
    let mut last = fingerprint();
    move || {
        let next = fingerprint();
        if next != last {
            last = next;
            let _ = crate::flutter::push_global_event(
                crate::flutter::APP_TYPE_MAIN,
                r#"{"name":"managed-branding-changed"}"#.to_owned(),
            );
        }
    }
}

pub(super) fn schedule() {
    // Network timeouts on this optional endpoint must not delay the next policy poll.
    static IN_FLIGHT: Mutex<()> = Mutex::new(());
    if let Err(error) = std::thread::Builder::new()
        .name("managed-branding".into())
        .spawn(|| {
            let Ok(_guard) = IN_FLIGHT.try_lock() else {
                return;
            };
            if refresh(false).is_err() {
                log::trace!("Managed branding unavailable");
            }
        })
    {
        log::trace!("Could not start managed branding refresh: {error}");
    }
}

pub(super) fn refresh_after_manual_sync() {
    // A detached refresh would exit with the command before saving the logo.
    if refresh(true).is_err() {
        log::trace!("Managed branding unavailable after manual sync");
    }
}

fn refresh(manual: bool) -> ResultType<()> {
    let State::Applied(state, record, snapshot) = read_record()? else {
        return Ok(());
    };
    if snapshot.disposition != Disposition::Active {
        return Ok(());
    }
    let key = store::identity(false)?;
    ensure!(
        STANDARD.encode(key.public_key().0) == record.device_public_key,
        "managed branding identity mismatch"
    );
    let authority = if manual {
        Authority {
            origin: super::origin(&record.authority)?,
            client: reqwest::blocking::Client::builder()
                .https_only(true)
                .redirect(reqwest::redirect::Policy::none())
                .no_proxy()
                .timeout(std::time::Duration::from_secs(3))
                .build()?,
        }
    } else {
        Authority::new(&record.authority)?
    };
    let (nonce, challenge) =
        authority.challenge(&record.device_guid, "branding", Some(&record.enrollment_id))?;
    let proof = Proof {
        schema_version: 1,
        operation: "branding",
        platform: std::env::consts::OS,
        authority: &authority.origin,
        device_guid: &record.device_guid,
        enrollment_id: Some(&record.enrollment_id),
        applied_revision: Some(&snapshot.revision),
        nonce: &nonce,
        public_key: &record.device_public_key,
        catalog_sha256: catalog_sha256(),
        status: "applied",
        ticket_sha256: None,
        effective_sources: None,
    }
    .sign(&key)?;
    let previous = cached(&record);
    let mut request = authority
        .client
        .post(format!("{}/api/policy/v1/branding", authority.origin));
    if let Some(hash) = previous
        .as_ref()
        .and_then(|value| value.logo_sha256.as_ref())
    {
        request = request.query(&[("logo_sha256", hash)]);
    }
    let response = request
        .json(&json!({
            "payload":proof.payload, "signature":proof.signature, "challenge":challenge
        }))
        .send()?;
    ensure!(
        response.status() == reqwest::StatusCode::OK,
        "branding request failed"
    );
    let mut bytes = Vec::new();
    response
        .take((MAX_RESPONSE + 1) as u64)
        .read_to_end(&mut bytes)?;
    ensure!(bytes.len() <= MAX_RESPONSE, "branding response too large");
    let mut reply: Reply = serde_json::from_slice(&bytes)?;
    let next = reply.verify(&record, Some(&nonce), previous.as_ref())?;
    if previous.as_ref() == Some(&next) {
        return Ok(());
    }
    let cache = Cache {
        local_enrollment: record.local_enrollment,
        reply,
    };
    store::write_branding(&state, &serde_json::to_vec(&cache)?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use hbb_common::sodiumoxide::{self, crypto::sign};
    use serde_json::Value;

    fn fixture() -> (Record, sign::SecretKey, Value) {
        sodiumoxide::init().unwrap();
        let (public, secret) = sign::gen_keypair();
        let record = serde_json::from_value(json!({
            "local_enrollment":"approval", "authority":"https://policy.example",
            "enrollment_id":"enrolled", "device_guid":"device",
            "public_key":STANDARD.encode(public.0), "device_public_key":"device-key",
            "snapshot":{"payload":"","signature":""}, "last_sync":0
        }))
        .unwrap();
        let metadata = json!({
            "schema_version":1, "authority":"https://policy.example",
            "enrollment_id":"enrolled", "device_guid":"device",
            "nonce":URL_SAFE_NO_PAD.encode([3; 32]),
            "tenant_guid":"a4799733-83f1-4f87-a63d-c6fe369ca42f",
            "client_title":"Example", "accent_color":"#007ACC", "logo_sha256":null
        });
        (record, secret, metadata)
    }

    fn signed(secret: &sign::SecretKey, metadata: &Value) -> Reply {
        let payload = serde_json::to_vec(metadata).unwrap();
        let message = [b"TcDesk/policy/v1/branding\0".as_slice(), &payload].concat();
        Reply {
            branding: Signed {
                payload: STANDARD.encode(payload),
                signature: STANDARD.encode(sign::sign_detached(&message, secret).to_bytes()),
            },
            logo_png: None,
        }
    }

    #[test]
    fn branding_requires_pinned_signature_enrollment_and_fresh_nonce() {
        let (record, secret, mut metadata) = fixture();
        let nonce = URL_SAFE_NO_PAD.encode([3; 32]);
        let verify =
            |metadata: &Value| signed(&secret, metadata).verify(&record, Some(&nonce), None);
        assert!(verify(&metadata).is_ok());
        assert!(signed(&sign::gen_keypair().1, &metadata)
            .verify(&record, Some(&nonce), None)
            .is_err());
        for (field, value) in [
            ("authority", "https://other.example"),
            ("device_guid", "other"),
            ("enrollment_id", "old"),
            ("nonce", &URL_SAFE_NO_PAD.encode([9; 32])),
            ("accent_color", "blue"),
            ("client_title", "Invalid\nTitle"),
        ] {
            let old = metadata[field].take();
            metadata[field] = json!(value);
            assert!(verify(&metadata).is_err());
            metadata[field] = old;
        }
    }

    #[test]
    fn offline_branding_reuses_only_the_verified_logo_until_signed_reset() {
        let (mut record, secret, mut metadata) = fixture();
        let mut png = Cursor::new(Vec::new());
        image::DynamicImage::new_rgba8(512, 128)
            .write_to(&mut png, image::ImageFormat::Png)
            .unwrap();
        metadata["logo_sha256"] = json!(digest(png.get_ref()));
        let mut reply = signed(&secret, &metadata);
        reply.logo_png = Some(STANDARD.encode(png.get_ref()));
        let cache = Cache {
            local_enrollment: record.local_enrollment.clone(),
            reply,
        };
        let bytes = serde_json::to_vec(&cache).unwrap();
        let previous = Cache::read(&bytes, &record).unwrap();
        let nonce = URL_SAFE_NO_PAD.encode([4; 32]);
        metadata["nonce"] = json!(nonce);
        let verify = |metadata: &Value| {
            signed(&secret, metadata).verify(&record, Some(&nonce), Some(&previous))
        };
        let reused = verify(&metadata).unwrap();
        assert_eq!(
            json!(reused),
            json!({
                "tenant_guid":metadata["tenant_guid"], "client_title":"Example",
                "accent_color":"#007ACC", "logo_png":STANDARD.encode(png.get_ref())
            })
        );
        metadata["logo_sha256"] = json!(digest(b"unrelated"));
        assert!(verify(&metadata).is_err());
        metadata["logo_sha256"] = Value::Null;
        metadata["tenant_guid"] = Value::Null;
        metadata["client_title"] = json!("TcDesk");
        let reset = verify(&metadata).unwrap();
        assert!(reset.tenant_guid.is_none() && reset.logo_png.is_none());
        record.local_enrollment = "re-enrolled".into();
        assert!(Cache::read(&bytes, &record).is_err());
    }
}
