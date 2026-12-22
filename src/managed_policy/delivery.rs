use super::{effective_sources, read_record, store, Pending, Record, State};
use base::managed_policy::{
    catalog_sha256, digest, Disposition, EffectiveSource, Proof, Signed, MAX_ENVELOPE_BYTES,
};
use hbb_common::{
    anyhow::{anyhow, bail, ensure, Context},
    base64::{
        engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD},
        Engine,
    },
    sodiumoxide::crypto::sign,
    ResultType,
};
use reqwest::{blocking::Client, redirect::Policy};
use serde::de::DeserializeOwned;
use serde_derive::Deserialize;
use serde_json::{json, Value};
use std::{
    collections::BTreeMap,
    io::Read,
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use url::Url;

pub(super) mod bootstrap;
pub(crate) use bootstrap::host::{bootstrap_host_reply, BOOTSTRAP_HOST_PREFIX};
pub(crate) mod branding;
pub(crate) mod device_password;
pub(super) mod recovery;
#[cfg(all(windows, target_arch = "aarch64"))]
mod windows_console;

pub(super) fn device_guid() -> ResultType<String> {
    if let Some(uuid) = super::image::instance_uuid() {
        return Ok(STANDARD.encode(uuid));
    }
    static MACHINE_GUID: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    if let Some(guid) = MACHINE_GUID.get() {
        return Ok(guid.clone());
    }
    let guid = machine_uid::get().map_err(|_| anyhow!("machine identity unavailable"))?;
    ensure!(
        !guid.is_empty() && guid.len() <= 256,
        "invalid machine identity"
    );
    Ok(MACHINE_GUID
        .get_or_init(|| STANDARD.encode(guid.as_bytes()))
        .clone())
}

fn origin(input: &str) -> ResultType<String> {
    let url = Url::parse(input)?;
    ensure!(
        url.scheme() == "https"
            && url.has_host()
            && url.username().is_empty()
            && url.password().is_none()
            && url.query().is_none()
            && url.fragment().is_none()
            && url.path() == "/",
        "enter an HTTPS origin without a path, credentials, query or fragment"
    );
    Ok(url.origin().ascii_serialization())
}

fn now() -> ResultType<u64> {
    Ok(SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs())
}

struct Authority {
    origin: String,
    client: Client,
}

#[derive(Debug)]
struct UnsupportedPasswordChallenge;

impl std::fmt::Display for UnsupportedPasswordChallenge {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("policy authority does not support managed password v2")
    }
}

// Rocket 0.5.0 rejects the unknown operation enum before the v1 handler runs.
// Policy denials have a different body, even when they also return HTTP 422.
fn legacy_challenge_error(bytes: &[u8]) -> bool {
    serde_json::from_slice::<Value>(bytes).is_ok_and(|body| {
        body == json!({"error":{
            "code":422,
            "reason":"Unprocessable Entity",
            "description":"The request was well-formed but was unable to be followed due to semantic errors."
        }})
    })
}

impl Authority {
    fn new(authority: &str) -> ResultType<Self> {
        Ok(Self {
            origin: origin(authority)?,
            client: Client::builder()
                .https_only(true)
                .redirect(Policy::none())
                .no_proxy()
                .connect_timeout(Duration::from_secs(8))
                .timeout(Duration::from_secs(20))
                .build()?,
        })
    }

    fn post<T: DeserializeOwned>(&self, route: &str, body: &Value) -> ResultType<T> {
        self.post_version("v1", route, body)
    }

    fn post_version<T: DeserializeOwned>(
        &self,
        version: &str,
        route: &str,
        body: &Value,
    ) -> ResultType<T> {
        let url = format!("{}/api/policy/{version}/{route}", self.origin);
        let probe = version == "v1" && route == "challenge" && body["operation"] == "password_v2";
        let mut request = self.client.post(url).json(body);
        if probe {
            request = request.header(reqwest::header::ACCEPT, "application/json");
        }
        let response = request
            .send()
            .map_err(|_| anyhow!("policy HTTPS request failed"))?;
        let status = response.status();
        let rejected_probe = probe && status == reqwest::StatusCode::UNPROCESSABLE_ENTITY;
        ensure!(
            status.is_success() || status == reqwest::StatusCode::CONFLICT || rejected_probe,
            "policy authority returned HTTP {status}"
        );
        let mut bytes = Vec::new();
        response
            .take((MAX_ENVELOPE_BYTES + 1) as u64)
            .read_to_end(&mut bytes)?;
        ensure!(
            bytes.len() <= MAX_ENVELOPE_BYTES,
            "policy response too large"
        );
        if !status.is_success() {
            if rejected_probe && legacy_challenge_error(&bytes) {
                return Err(anyhow!(UnsupportedPasswordChallenge));
            }
            if let Ok(conflict) = serde_json::from_slice::<recovery::Conflict>(&bytes) {
                return Err(anyhow!(conflict));
            }
            bail!("policy authority returned HTTP {status}");
        }
        serde_json::from_slice(&bytes).context("invalid policy response")
    }

    fn challenge(
        &self,
        guid: &str,
        operation: &str,
        enrollment_id: Option<&str>,
    ) -> ResultType<(String, Signed)> {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Challenge {
            nonce: String,
            challenge: Signed,
        }
        let challenge: Challenge = self.post("challenge", &json!({
            "authority":self.origin,"device_guid":guid,"operation":operation,"enrollment_id":enrollment_id
        }))?;
        ensure!(
            URL_SAFE_NO_PAD.decode(&challenge.nonce)?.len() == 32,
            "invalid device challenge"
        );
        Ok((challenge.nonce, challenge.challenge))
    }

    fn proof(
        &self,
        key: &sign::SecretKey,
        guid: &str,
        operation: &str,
        enrollment_id: Option<&str>,
        applied_revision: Option<&str>,
        status: &str,
        ticket_sha256: Option<&str>,
        sources: Option<&BTreeMap<String, EffectiveSource>>,
        sync_authority_key: Option<&str>,
    ) -> ResultType<(Signed, Signed)> {
        let (nonce, challenge) = self.challenge(guid, operation, enrollment_id)?;
        let proof = Proof {
            schema_version: 1,
            operation,
            platform: std::env::consts::OS,
            authority: &self.origin,
            device_guid: guid,
            enrollment_id,
            applied_revision,
            nonce: &nonce,
            public_key: &STANDARD.encode(key.public_key().0),
            catalog_sha256: catalog_sha256(),
            status,
            ticket_sha256,
            effective_sources: sources,
        };
        let proof = match sync_authority_key {
            Some(pin) => proof.sign_service_sync(key, &challenge, pin, recovery::instance_id())?,
            None => proof.sign(key)?,
        };
        Ok((proof, challenge))
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct EnrollmentReply {
    public_key: String,
    enrollment_id: String,
    snapshot: Signed,
}

fn enroll(input: &str) -> ResultType<()> {
    let authority = Authority::new(input)?;
    ensure!(
        store::read()?.is_none(),
        "clear the existing enrollment locally before replacing it"
    );
    let key = store::identity(false)?;
    let guid = device_guid()?;
    let public_key = key.public_key();
    println!(
        "Policy authority: {}\nDevice GUID: {}\nDevice policy key fingerprint: {}",
        authority.origin,
        guid,
        digest(&public_key.0)
    );
    #[cfg(not(all(windows, target_arch = "aarch64")))]
    let ticket = rpassword::read_password_from_tty(Some("Enrollment ticket: "))?;
    #[cfg(all(windows, target_arch = "aarch64"))]
    let ticket = windows_console::prompt_password("Enrollment ticket: ")?;
    ensure!(
        URL_SAFE_NO_PAD.decode(&ticket).is_ok_and(|b| b.len() == 32),
        "invalid ticket format"
    );
    let local_enrollment = uuid::Uuid::new_v4().to_string();
    let pending = serde_json::to_vec(&Pending {
        attempt: local_enrollment.clone(),
        authority: authority.origin.clone(),
    })?;
    store::replace(None, Some(&pending))?;
    let result: ResultType<()> = (|| {
        let (proof, challenge) = authority.proof(
            &key,
            &guid,
            "enroll",
            None,
            None,
            "enrolling",
            Some(&digest(ticket.as_bytes())),
            None,
            None,
        )?;
        let reply: EnrollmentReply = authority.post(
            "enroll",
            &json!({
                "payload":proof.payload,"signature":proof.signature,"ticket":ticket,"challenge":challenge
            }),
        )?;
        ensure!(
            !reply.enrollment_id.is_empty() && reply.enrollment_id.len() <= 128,
            "invalid enrollment ID"
        );
        let record = Record {
            local_enrollment,
            authority: authority.origin,
            device_guid: guid,
            enrollment_id: reply.enrollment_id,
            public_key: reply.public_key,
            device_public_key: STANDARD.encode(public_key.0),
            snapshot: reply.snapshot,
            device_password: None,
            password_v2: None,
            password_v2_pinned: false,
            fleet_password: None,
            device_password_disabled: false,
            last_sync: now()?,
            last_restarted_nonce: None,
            error: None,
            recovery: None,
        };
        let verified = record.snapshot.verify_snapshot(
            &record.public_key,
            &record.authority,
            &record.device_guid,
            &record.enrollment_id,
            std::env::consts::OS,
        )?;
        ensure!(
            verified.disposition == Disposition::Active,
            "enrollment was revoked"
        );
        let applied = serde_json::to_vec(&record)?;
        store::replace(Some(&pending), Some(&applied))?;
        super::overlay::apply_current();
        if let Err(error) = device_password::refresh(&applied, record, &verified.revision) {
            hbb_common::log::debug!(
                "Enrolled device, but managed password setup will retry on sync: {error}"
            );
        }
        println!("Enrolled at revision {}.", verified.revision);
        Ok(())
    })();
    if result.is_err() && store::read()?.as_deref() == Some(pending.as_slice()) {
        store::replace(Some(&pending), None)?;
    }
    result
}

fn sync(allow_restart: bool) -> ResultType<bool> {
    let (mut old, mut record, current) = match read_record()? {
        State::Applied(old, record, current) => (old, record, current),
        State::None if allow_restart => return bootstrap::poll(),
        _ => return Ok(false),
    };
    if record.fleet_password.is_some() && !bootstrap::fleet_authorized(&record.authority) {
        // End fleet access locally even when the next policy download fails.
        old = device_password::withdraw(&old, &mut record, &current.revision)?;
    }
    let automatic = allow_restart
        && current.disposition == Disposition::Active
        && bootstrap::authority().as_deref() == Some(&record.authority);
    let result: ResultType<_> = (|| {
        let key = match store::identity(false) {
            Err(_) if automatic => store::identity(true)?,
            result => result?,
        };
        if automatic && record.device_public_key != STANDARD.encode(key.public_key().0) {
            return Err(anyhow!(recovery::Conflict::RecoveryNeeded));
        }
        ensure!(
            record.device_public_key == STANDARD.encode(key.public_key().0),
            "device policy key changed; re-enroll locally"
        );
        let authority = Authority::new(&record.authority)?;
        let status = if current.disposition == Disposition::Revoked {
            "revoked"
        } else {
            "applied"
        };
        let (proof, challenge) = authority.proof(
            &key,
            &record.device_guid,
            "sync",
            Some(&record.enrollment_id),
            Some(&current.revision),
            status,
            None,
            effective_sources(&current).as_ref(),
            automatic.then_some(record.public_key.as_str()),
        )?;
        let signed: Signed = authority.post(
            "sync",
            &json!({
                "payload":proof.payload,"signature":proof.signature,"challenge":challenge
            }),
        )?;
        let next =
            signed.verify_sync_snapshot(&record.public_key, &current, std::env::consts::OS)?;
        signed.accept_after(&next, &record.snapshot, &current)?;
        Ok((signed, next))
    })();
    let (restart_requested, revision, active) = match result {
        Ok((snapshot, next)) => {
            let active = next.disposition == Disposition::Active;
            if !active {
                record.device_password = None;
                record.fleet_password = None;
                record.recovery = None;
            } else if automatic && record.recovery.as_ref().is_some_and(|ticket| ticket.overlap) {
                // A restarted service can sync normally once its previous lease expires.
                record.recovery = None;
            }
            let restart_nonce = next.restart_nonce;
            record.snapshot = snapshot;
            record.last_sync = now()?;
            record.error = None;
            let is_new = restart_nonce
                .as_deref()
                .filter(|nonce| !nonce.is_empty())
                .is_some_and(|nonce| record.last_restarted_nonce.as_deref() != Some(nonce));
            if is_new && allow_restart {
                record.last_restarted_nonce = restart_nonce;
            }
            (is_new, next.revision, active)
        }
        Err(error) => {
            if let Some(conflict) = error
                .downcast_ref::<recovery::Conflict>()
                .filter(|_| automatic)
            {
                let overlap = matches!(conflict, recovery::Conflict::InstanceConflict);
                return recovery::resume(&old, record, &current, overlap);
            }
            let message = error.to_string();
            if record.error.as_deref() != Some(message.as_str()) {
                record.error = Some(message);
                store::replace(Some(&old), Some(&serde_json::to_vec(&record)?))?;
            }
            return Err(error);
        }
    };
    let applied = serde_json::to_vec(&record)?;
    store::replace(Some(&old), Some(&applied))?;
    super::overlay::apply_current();
    if restart_requested && allow_restart {
        trigger_service_restart();
    }
    if automatic && record.recovery.is_some() {
        let current = record.verify()?;
        return recovery::resume(&applied, record, &current, false);
    }
    if active {
        let had_password = record.device_password.is_some() || record.password_v2_pinned;
        if let Err(error) = device_password::refresh(&applied, record, &revision) {
            if !allow_restart && had_password {
                return Err(error);
            }
            // A missing desktop session or unregistered peer must not delay policy polling.
            hbb_common::throttled_log!(
                Duration::from_secs(300),
                warn,
                "Policy applied, but the managed device password could not be refreshed: {error}"
            );
        }
    }
    Ok(true)
}

fn trigger_service_restart() {
    hbb_common::log::info!("Managed policy requested a client restart; restarting service.");
    #[cfg(target_os = "linux")]
    let _ = std::process::Command::new("systemctl")
        .args(["restart", "--no-block", "tcdesk.service"])
        .spawn();
    #[cfg(target_os = "macos")]
    let _ = std::process::Command::new("/bin/launchctl")
        .args(["kickstart", "-k", "system/org.tonycloud.TcDesk_service"])
        .spawn();
    #[cfg(windows)]
    let _ = std::process::Command::new("cmd")
        .args(["/C", "net stop TcDesk && net start TcDesk"])
        .spawn();
}

fn admin() -> bool {
    #[cfg(unix)]
    return unsafe { hbb_common::libc::geteuid() == 0 };
    #[cfg(windows)]
    return crate::platform::is_root() || crate::platform::is_elevated(None).unwrap_or(false);
}

pub(crate) fn command(args: &[String]) -> ResultType<()> {
    #[cfg(windows)]
    {
        use windows::Win32::System::Console::{AttachConsole, ATTACH_PARENT_PROCESS};
        // The GUI runner dispatches command-only operations before it attaches the parent console.
        // Already-attached or redirected processes can still use their standard handles.
        if let Err(error) = unsafe { AttachConsole(ATTACH_PARENT_PROCESS) } {
            hbb_common::log::trace!("Policy CLI using existing standard handles: {error}");
        }
    }
    ensure!(
        args.first().map(String::as_str) == Some("--policy"),
        "invalid policy command"
    );
    let action = args.get(1).map(String::as_str);
    if action == Some("status") && args.len() == 2 {
        println!("{}", serde_json::to_string_pretty(&super::status())?);
        return Ok(());
    }
    ensure!(
        store::installed(),
        "machine enrollment requires the installed TcDesk desktop application"
    );
    ensure!(admin(), "run this command as an OS administrator");
    match (action, args.len()) {
        (Some("identity"), 2) => {
            let guid = device_guid()?;
            let key = store::identity(store::read()?.is_none())?.public_key();
            println!(
                "Device GUID: {guid}\nDevice policy public key: {}\nSHA-256 fingerprint: {}",
                STANDARD.encode(key.0),
                digest(&key.0)
            );
        }
        (Some("enroll"), 3) => enroll(&args[2])?,
        (Some("recover"), 2) => recovery::queue()?,
        (Some("enable-device-password"), 2 | 3) => device_password::enable(args.get(2))?,
        (Some("disable-device-password"), 2) => device_password::disable()?,
        (Some("sync"), 2) => {
            ensure!(sync(false)?, "device is not enrolled");
            branding::refresh_after_manual_sync();
        }
        (Some("unenroll"), 2) => {
            store::clear(bootstrap::authority().is_some())?;
            super::overlay::apply_current();
            println!("Machine policy cleared.");
        }
        _ => bail!("use --policy identity | enroll https://authority | status | sync | recover | enable-device-password [tenant-guid] | disable-device-password | unenroll"),
    }
    Ok(())
}

pub(crate) fn start_polling() {
    if !admin() || !store::installed() {
        return;
    }
    std::thread::spawn(|| {
        let mut delay = Duration::from_secs(30);
        loop {
            match sync(true) {
                Ok(applied) => {
                    delay = Duration::from_secs(30);
                    if applied {
                        branding::schedule();
                    }
                }
                Err(_) => delay = (delay * 2).min(Duration::from_secs(600)),
            }
            std::thread::sleep(delay);
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn policy_denials_do_not_signal_a_legacy_challenge_parser() {
        assert!(legacy_challenge_error(br#"{"error":{
            "code":422,"reason":"Unprocessable Entity",
            "description":"The request was well-formed but was unable to be followed due to semantic errors."
        }}"#));
        assert!(!legacy_challenge_error(br#"{"error":"access denied"}"#));
        assert!(!legacy_challenge_error(br#"{"error":{"code":422}}"#));
    }

    #[test]
    fn service_sync_uses_only_the_pinned_challenge_to_enable_instance_tracking() {
        hbb_common::sodiumoxide::init().unwrap();
        let (pin, signer) = sign::gen_keypair();
        let (public, key) = sign::gen_keypair();
        let proof = Proof {
            schema_version: 1,
            operation: "sync",
            authority: "https://policy.example",
            platform: "linux",
            device_guid: "device",
            enrollment_id: Some("enrolled"),
            nonce: "nonce",
            public_key: &STANDARD.encode(public.0),
            catalog_sha256: catalog_sha256(),
            applied_revision: Some("42"),
            status: "applied",
            ticket_sha256: None,
            effective_sources: None,
        };
        let sign = |challenge: &Value| {
            let payload = serde_json::to_vec(challenge).unwrap();
            let message = [b"TcDesk/policy/v1/challenge\0".as_slice(), &payload].concat();
            Signed {
                payload: STANDARD.encode(payload),
                signature: STANDARD.encode(sign::sign_detached(&message, &signer).to_bytes()),
            }
        };
        let sync = |challenge: &Signed| {
            proof.sign_service_sync(
                &key,
                challenge,
                &STANDARD.encode(pin.0),
                recovery::instance_id(),
            )
        };
        let mut challenge = json!({
            "schema_version":1, "operation":"sync", "authority":proof.authority,
            "device_guid":"device", "enrollment_id":"enrolled", "nonce":"nonce",
            "expires_at":now().unwrap()+60
        });
        let legacy = sign(&challenge);
        assert_eq!(
            sync(&legacy).unwrap().payload,
            proof.sign(&key).unwrap().payload
        );
        challenge["instance_tracking"] = json!(true);
        let mut upgraded = sign(&challenge);
        let payload = STANDARD.decode(sync(&upgraded).unwrap().payload).unwrap();
        let tracked: Value = serde_json::from_slice(&payload).unwrap();
        assert_eq!(tracked["instance_id"], recovery::instance_id());
        upgraded.payload = legacy.payload;
        assert!(sync(&upgraded).is_err());
        challenge["nonce"] = json!("another nonce");
        assert!(sync(&sign(&challenge)).is_err());
    }

    #[test]
    fn managed_policy_enrollment_requires_an_https_origin() {
        assert_eq!(
            origin("https://Policy.Example:443/").unwrap(),
            "https://policy.example"
        );
        for invalid in [
            "http://policy.example",
            "https://name:secret@policy.example",
            "https://policy.example/path",
            "https://policy.example/?ticket=secret",
            "https://policy.example/#secret",
        ] {
            assert!(origin(invalid).is_err());
        }
    }
}
