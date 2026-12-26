use super::{
    bootstrap, catalog_sha256, now, read_record, store, Authority, Disposition, Proof, Record,
    Signed, State, STANDARD,
};
use hbb_common::{
    anyhow::{anyhow, ensure, Context},
    base64::Engine,
    config::Config,
    sodiumoxide::{
        crypto::{sealedbox, sign},
        utils::memzero,
    },
    ResultType,
};
use serde_derive::{Deserialize, Serialize};
use serde_json::json;
use uuid::Uuid;

mod v2;
pub(crate) use v2::{current_v2, ManagedHost};

const MAX_LIFETIME: u64 = 7 * 24 * 60 * 60;
const HOST_UNAVAILABLE: &str =
    "Start the installed TcDesk host in the active desktop session and try again";

#[derive(Serialize, Deserialize, PartialEq)]
pub(super) struct Host {
    pub(super) peer_id: String,
    pub(super) peer_public_key: String,
}

impl Host {
    pub(super) fn local() -> Option<(Self, sign::SecretKey)> {
        let peer_id = Config::get_id_or(String::new());
        let (mut secret, public) = Config::get_existing_key_pair()?;
        let key = sign::SecretKey::from_slice(&secret);
        memzero(&mut secret);
        let key = key?;
        if peer_id.is_empty() || peer_id.len() > 256 || key.public_key().0.as_slice() != public {
            return None;
        }
        Some((
            Self {
                peer_id,
                peer_public_key: STANDARD.encode(public),
            },
            key,
        ))
    }

    fn active() -> ResultType<Self> {
        // The elevated CLI and service can have a different profile from the desktop host.
        #[cfg(unix)]
        let _scope = crate::ipc::UserMainIpcScope::new();
        let raw = crate::ipc::get_config("managed-policy-host")
            .context(HOST_UNAVAILABLE)?
            .context(HOST_UNAVAILABLE)?;
        Self::parse(&raw)
    }

    fn parse(raw: &str) -> ResultType<Self> {
        ensure!(raw.len() <= 2048, HOST_UNAVAILABLE);
        let host: Self = serde_json::from_str(raw).context(HOST_UNAVAILABLE)?;
        let public = sign::PublicKey::from_slice(&STANDARD.decode(&host.peer_public_key)?)
            .context(HOST_UNAVAILABLE)?;
        ensure!(
            !host.peer_id.is_empty()
                && host.peer_id.len() <= 256
                && sign::to_curve25519_pk(&public).is_ok(),
            HOST_UNAVAILABLE
        );
        Ok(host)
    }
}

pub(crate) fn host_info() -> Option<String> {
    serde_json::to_string(&Host::local()?.0).ok()
}

pub(crate) fn signing_key() -> Option<sign::SecretKey> {
    Some(Host::local()?.1)
}

#[derive(Serialize, Deserialize, PartialEq)]
pub(in crate::managed_policy) struct Consent {
    peer_id: String,
    peer_public_key: String,
    consent_id: String,
    tenant_guid: Option<String>,
}

impl Consent {
    fn matches(&self, host: &Host) -> bool {
        self.peer_id == host.peer_id && self.peer_public_key == host.peer_public_key
    }
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(in crate::managed_policy) enum FleetPassword {
    Pending(Consent),
    Active,
}

impl FleetPassword {
    pub(super) fn pending(host: Host) -> Self {
        Self::Pending(Consent {
            peer_id: host.peer_id,
            peer_public_key: host.peer_public_key,
            consent_id: Uuid::new_v4().to_string(),
            tenant_guid: None,
        })
    }
}

fn authorized_lease(record: &Record) -> Option<&Signed> {
    if record.device_password_disabled || record.password_v2_pinned {
        return None;
    }
    let signed = record.device_password.as_ref()?;
    match record.fleet_password {
        None => Some(signed),
        Some(FleetPassword::Active) if bootstrap::fleet_authorized(&record.authority) => {
            Some(signed)
        }
        _ => None,
    }
}

pub(in crate::managed_policy) fn status(record: &Record, disposition: Disposition) -> &'static str {
    if disposition == Disposition::Revoked || record.device_password_disabled {
        return "disabled";
    }
    if record.password_v2_pinned {
        let Ok(Some(delivery)) = v2::Delivery::stored(record) else {
            return "disabled";
        };
        return if delivery.enabled {
            "active"
        } else {
            "disabled"
        };
    }
    if let Some(signed) = authorized_lease(record) {
        if let (Ok(lease), Ok(time)) = (Lease::verify(record, signed), now()) {
            if lease.sealed_password.is_some() {
                return if lease.valid_at(time) {
                    "active"
                } else {
                    "expired"
                };
            }
        }
    }
    "pending"
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Lease {
    schema_version: u32,
    authority: String,
    device_guid: String,
    enrollment_id: String,
    nonce: String,
    #[serde(flatten)]
    consent: Consent,
    expires_at: u64,
    sealed_password: Option<String>,
}

impl Lease {
    fn verify(record: &Record, signed: &Signed) -> ResultType<Self> {
        let bytes = signed.verify_device_password(&record.public_key)?;
        let lease: Self =
            serde_json::from_slice(&bytes).context("invalid device password reply")?;
        ensure!(
            lease.schema_version == 1
                && lease.authority == record.authority
                && lease.device_guid == record.device_guid
                && lease.enrollment_id == record.enrollment_id,
            "device password belongs to a different enrollment"
        );
        Ok(lease)
    }

    fn valid_at(&self, time: u64) -> bool {
        self.expires_at > time && self.expires_at - time <= MAX_LIFETIME
    }

    fn delivered(
        &self,
        nonce: &str,
        consent: &Consent,
        status: &str,
        time: u64,
    ) -> ResultType<bool> {
        ensure!(
            self.nonce == nonce && &self.consent == consent,
            "device password reply does not match the request"
        );
        let Some(sealed) = self.sealed_password.as_ref() else {
            ensure!(
                status != "enable",
                "authority did not enable a device password"
            );
            return Ok(false);
        };
        ensure!(
            status != "disable"
                && self.valid_at(time)
                && STANDARD.decode(sealed)?.len() == sealedbox::SEALBYTES + 24,
            "invalid device password lease"
        );
        Ok(true)
    }

    fn matches(
        &self,
        host: &Host,
        key: &sign::SecretKey,
        time: u64,
        check: impl FnOnce(&str) -> bool,
    ) -> bool {
        if !self.valid_at(time) || !self.consent.matches(host) {
            return false;
        }
        check_password(self.sealed_password.as_deref(), key, check)
    }
}

fn check_password(
    sealed: Option<&str>,
    key: &sign::SecretKey,
    check: impl FnOnce(&str) -> bool,
) -> bool {
    let Some(sealed) = sealed.and_then(|s| STANDARD.decode(s).ok()) else {
        return false;
    };
    let (Ok(pk), Ok(sk)) = (
        sign::to_curve25519_pk(&key.public_key()),
        sign::to_curve25519_sk(key),
    ) else {
        return false;
    };
    let Ok(mut bytes) = sealedbox::open(&sealed, &pk, &sk) else {
        return false;
    };
    let valid = bytes.len() == 24
        && bytes
            .iter()
            .all(|&b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
        && std::str::from_utf8(&bytes).is_ok_and(check);
    memzero(&mut bytes);
    valid
}

pub(crate) fn matches(check: impl FnOnce(&str) -> bool) -> bool {
    // Boolean-only callers cannot revalidate the v2 password at admission.
    matched_password(check).is_some_and(|p| p.epoch == 0)
}

#[derive(Clone, Copy)]
pub(crate) struct PasswordVersion {
    pub(crate) epoch: i64,
    pub(crate) access_generation: i64,
}

// Epoch zero denotes an independently authorized legacy lease.
pub(crate) fn matched_password(check: impl FnOnce(&str) -> bool) -> Option<PasswordVersion> {
    let State::Applied(_, record, snapshot) = read_record().ok()? else {
        return None;
    };
    if snapshot.disposition != Disposition::Active || record.device_password_disabled {
        return None;
    }
    let (host, key) = Host::local()?;
    if let Some(delivery) = v2::Delivery::stored(&record).ok()? {
        if !delivery.bound_to(&host) {
            return None;
        }
        if delivery.activated {
            return delivery.matched_password(&key, check);
        }
    }
    let lease = Lease::verify(&record, authorized_lease(&record)?).ok()?;
    lease
        .matches(&host, &key, now().ok()?, check)
        .then_some(PasswordVersion {
            epoch: 0,
            access_generation: 0,
        })
}

fn request(
    record: &Record,
    revision: &str,
    status: &str,
    consent: &Consent,
) -> ResultType<Option<Signed>> {
    let key = store::identity(false)?;
    ensure!(
        record.device_public_key == STANDARD.encode(key.public_key().0),
        "device policy key changed; re-enroll locally"
    );
    let authority = Authority::new(&record.authority)?;
    let (nonce, challenge) =
        authority.challenge(&record.device_guid, "password", Some(&record.enrollment_id))?;
    if status == "provision" {
        // A local disable or a desktop switch can finish while HTTPS is in flight.
        let State::Applied(old, mut current, snapshot) = read_record()? else {
            return Err(anyhow!("enrollment no longer active"));
        };
        ensure!(
            snapshot.disposition == Disposition::Active
                && current.local_enrollment == record.local_enrollment
                && matches!(&current.fleet_password, Some(FleetPassword::Pending(saved)) if saved == consent),
            "fleet password authorization changed"
        );
        if !bootstrap::fleet_authorized(&record.authority) || !consent.matches(&Host::active()?) {
            withdraw(&old, &mut current, &snapshot.revision)?;
            return Err(anyhow!("fleet password authorization withdrawn"));
        }
    }
    let proof = Proof {
        schema_version: 1,
        operation: "password",
        platform: std::env::consts::OS,
        authority: &record.authority,
        device_guid: &record.device_guid,
        enrollment_id: Some(&record.enrollment_id),
        applied_revision: Some(revision),
        nonce: &nonce,
        public_key: &record.device_public_key,
        catalog_sha256: catalog_sha256(),
        status,
        ticket_sha256: None,
        effective_sources: None,
    }
    .sign_device_password(&key, serde_json::to_value(consent)?)?;
    let signed: Signed = authority.post(
        "device-password",
        &json!({
            "payload":proof.payload,"signature":proof.signature,"challenge":challenge
        }),
    )?;
    let lease = Lease::verify(record, &signed)?;
    Ok(lease
        .delivered(&nonce, consent, status, now()?)?
        .then_some(signed))
}

pub(super) fn enable(tenant: Option<&String>) -> ResultType<()> {
    if let Some(guid) = tenant {
        ensure!(
            Uuid::parse_str(guid).is_ok_and(|id| id.to_string() == *guid),
            "enter a canonical tenant UUID"
        );
    }
    let State::Applied(old, mut record, snapshot) = read_record()? else {
        return Err(anyhow!("device is not enrolled"));
    };
    ensure!(
        snapshot.disposition == Disposition::Active,
        "enrollment was revoked"
    );
    let host = Host::active()?;
    let Some(old) = v2::sync(&old, &mut record, &snapshot.revision, &host, true)? else {
        println!("Local block cleared. Managed password access follows server policy.");
        return Ok(());
    };
    let consent = Consent {
        peer_id: host.peer_id,
        peer_public_key: host.peer_public_key,
        consent_id: Uuid::new_v4().to_string(),
        tenant_guid: tenant.cloned(),
    };
    record.device_password = request(&record, &snapshot.revision, "enable", &consent)?;
    record.fleet_password = None;
    record.device_password_disabled = false;
    store::replace(Some(&old), Some(&serde_json::to_vec(&record)?))?;
    println!("Device password enabled for host {}.", consent.peer_id);
    Ok(())
}

pub(super) fn disable() -> ResultType<()> {
    let State::Applied(old, mut record, snapshot) = read_record()? else {
        return Err(anyhow!("device is not enrolled"));
    };
    let had_consent = record.device_password.is_some() || record.fleet_password.is_some();
    let consent = had_consent.then(|| clear(&mut record));
    record.device_password_disabled = true;
    record.password_v2_pinned = true;
    let applied = serde_json::to_vec(&record)?;
    store::replace(Some(&old), Some(&applied))?;
    if let Some(consent) = consent {
        if consent
            .and_then(|consent| request(&record, &snapshot.revision, "disable", &consent))
            .is_err()
        {
            eprintln!("The legacy server copy may remain available until expiry.");
        }
    }
    if refresh(&applied, record, &snapshot.revision).is_err() {
        eprintln!("The server has not confirmed the local block. The service will retry on sync.");
    }
    println!("Device password disabled locally.");
    Ok(())
}

fn clear(record: &mut Record) -> ResultType<Consent> {
    let fleet = record.fleet_password.take();
    if let Some(signed) = record.device_password.take() {
        return Ok(Lease::verify(record, &signed)?.consent);
    }
    let Some(FleetPassword::Pending(consent)) = fleet else {
        return Err(anyhow!("missing device password consent"));
    };
    Ok(consent)
}

pub(super) fn withdraw(old: &[u8], record: &mut Record, revision: &str) -> ResultType<Vec<u8>> {
    let consent = clear(record);
    let next = serde_json::to_vec(record)?;
    store::replace(Some(old), Some(&next))?;
    if consent
        .and_then(|consent| request(record, revision, "disable", &consent))
        .is_err()
    {
        hbb_common::log::trace!("Local password removed without confirmation from the authority");
    }
    Ok(next)
}

pub(super) fn refresh(applied: &[u8], mut record: Record, revision: &str) -> ResultType<()> {
    let host = match Host::active() {
        Ok(host) => host,
        Err(error) if record.device_password_disabled => {
            v2::Delivery::stored(&record)?.ok_or(error)?.into_host()
        }
        Err(error) => return Err(error),
    };
    let Some(applied) = v2::sync(applied, &mut record, revision, &host, false)? else {
        return Ok(());
    };
    let applied = applied.as_slice();
    let fleet = record.fleet_password.is_some();
    if fleet && !bootstrap::fleet_authorized(&record.authority) {
        withdraw(applied, &mut record, revision)?;
        return Ok(());
    }
    let (operation, consent) = match (&record.device_password, &record.fleet_password) {
        (Some(signed), _) => ("sync", Lease::verify(&record, signed)?.consent),
        (None, Some(FleetPassword::Pending(_))) => ("provision", clear(&mut record)?),
        _ => return Ok(()),
    };
    if !consent.matches(&Host::active()?) {
        record.device_password = None;
        record.fleet_password = None;
        store::replace(Some(applied), Some(&serde_json::to_vec(&record)?))?;
        request(&record, revision, "disable", &consent)
            .context("Host identity changed. The password was removed locally but the authority did not confirm removal.")?;
        return Ok(());
    }
    record.device_password = request(&record, revision, operation, &consent)?;
    if fleet {
        record.fleet_password = record
            .device_password
            .as_ref()
            .map(|_| FleetPassword::Active);
        if record.device_password.is_some()
            && (!bootstrap::fleet_authorized(&record.authority)
                || (operation == "provision" && !consent.matches(&Host::active()?)))
        {
            withdraw(applied, &mut record, revision)?;
            return Ok(());
        }
    }
    store::replace(Some(applied), Some(&serde_json::to_vec(&record)?))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn enrolled_devices_start_pending_and_respect_local_disable() {
        let previous = json!({
            "local_enrollment":"local", "authority":"https://policy.example",
            "device_guid":"device", "enrollment_id":"enrolled", "last_sync":1,
            "public_key":"pin", "device_public_key":"policy-key",
            "snapshot":{"payload":"", "signature":""}
        });
        let mut record: Record = serde_json::from_value(previous).unwrap();
        assert_eq!(status(&record, Disposition::Active), "pending");
        assert_eq!(status(&record, Disposition::Revoked), "disabled");
        assert!(serde_json::to_value(&record)
            .unwrap()
            .get("device_password_disabled")
            .is_none());
        let host = Host {
            peer_id: "7654321".into(),
            peer_public_key: "host-key".into(),
        };
        record.fleet_password = Some(FleetPassword::pending(host));
        let pending = serde_json::to_vec(&record).unwrap();
        let mut retry: Record = serde_json::from_slice(&pending).unwrap();
        assert_eq!(status(&retry, Disposition::Active), "pending");
        assert_eq!(status(&retry, Disposition::Revoked), "disabled");
        let consent = clear(&mut retry).unwrap();
        assert!(consent == clear(&mut record).unwrap());
        assert_eq!(consent.peer_id, "7654321");
        assert_eq!(consent.peer_public_key, "host-key");
        assert!(consent.tenant_guid.is_none());
        assert_eq!(
            Uuid::parse_str(&consent.consent_id)
                .unwrap()
                .get_version_num(),
            4
        );
        retry.device_password_disabled = true;
        let disabled = serde_json::to_value(&retry).unwrap();
        assert!(disabled.get("fleet_password").is_none());
        assert_eq!(disabled["device_password_disabled"], true);
        let after_restart: Record = serde_json::from_value(disabled).unwrap();
        assert_eq!(status(&after_restart, Disposition::Active), "disabled");
    }

    #[test]
    fn only_the_approved_host_can_use_the_signed_lease_before_expiry() {
        hbb_common::sodiumoxide::init().unwrap();
        let (pin, authority) = sign::gen_keypair();
        let (public, key) = sign::gen_keypair();
        let password = b"0123456789abcdefABCDEFGH";
        let sealed = sealedbox::seal(password, &sign::to_curve25519_pk(&public).unwrap());
        let mut host = Host::parse(
            &json!({
                "peer_id":"7654321", "peer_public_key":STANDARD.encode(public.0)
            })
            .to_string(),
        )
        .unwrap();
        let mut record: Record = serde_json::from_value(json!({
            "local_enrollment":"local", "authority":"https://policy.example",
            "device_guid":"device", "enrollment_id":"enrolled", "last_sync":1,
            "public_key": STANDARD.encode(pin.0), "device_public_key":"policy-key",
            "snapshot":{"payload":"", "signature":""}
        }))
        .unwrap();
        assert!(serde_json::to_value(&record)
            .unwrap()
            .get("device_password")
            .is_none());
        let mut claims = json!({
            "schema_version":1, "authority":record.authority, "device_guid":"device",
            "enrollment_id":"enrolled", "nonce":"fresh", "expires_at":100 + MAX_LIFETIME,
            "peer_id":host.peer_id, "peer_public_key":host.peer_public_key,
            "consent_id":Uuid::new_v4().to_string(),"tenant_guid":null,
            "sealed_password": STANDARD.encode(sealed)
        });
        let sign_lease = |claims: &serde_json::Value| {
            let payload = serde_json::to_vec(claims).unwrap();
            let message = [b"TcDesk/policy/v1/device-password\0".as_slice(), &payload].concat();
            Signed {
                payload: STANDARD.encode(payload),
                signature: STANDARD.encode(sign::sign_detached(&message, &authority).to_bytes()),
            }
        };
        let signed = sign_lease(&claims);
        let lease = Lease::verify(&record, &signed).unwrap();
        assert!(lease
            .delivered("fresh", &lease.consent, "sync", 100)
            .unwrap());
        assert!(lease
            .delivered("stale", &lease.consent, "sync", 100)
            .is_err());
        assert!(lease.matches(&host, &key, 100, |p| p.as_bytes() == password));
        assert!(!lease.matches(&host, &key, 99, |_| true));
        assert!(!lease.matches(&host, &key, 100 + MAX_LIFETIME, |_| true));
        assert!(!lease.matches(&host, &sign::gen_keypair().1, 100, |_| true));
        host.peer_id.push('0');
        assert!(!lease.matches(&host, &key, 100, |_| true));

        claims["expires_at"] = json!(now().unwrap() + 3600);
        record.device_password = Some(sign_lease(&claims));
        assert_eq!(status(&record, Disposition::Active), "active");
        record.fleet_password = Some(FleetPassword::Active);
        assert!(authorized_lease(&record).is_none());
        record.device_password_disabled = true;
        assert_eq!(status(&record, Disposition::Active), "disabled");
        assert!(authorized_lease(&record).is_none());
        record.device_password_disabled = false;

        claims["sealed_password"] = json!(null);
        claims["expires_at"] = json!(0);
        let disabled = Lease::verify(&record, &sign_lease(&claims)).unwrap();
        assert!(disabled
            .delivered("fresh", &lease.consent, "enable", 100)
            .is_err());
        assert!(!disabled
            .delivered("fresh", &lease.consent, "sync", 100)
            .unwrap());
        assert!(!disabled
            .delivered("fresh", &lease.consent, "provision", 100)
            .unwrap());
        claims["consent_id"] = json!(Uuid::new_v4().to_string());
        let rotated = Lease::verify(&record, &sign_lease(&claims)).unwrap();
        assert!(rotated
            .delivered("fresh", &lease.consent, "sync", 100)
            .is_err());
        record.enrollment_id.push('0');
        assert!(Lease::verify(&record, &signed).is_err());
        record.enrollment_id.pop();
        record.public_key = STANDARD.encode(public.0);
        assert!(Lease::verify(&record, &signed).is_err());
    }

    #[test]
    fn enrollment_needs_an_existing_host_id_and_usable_public_key() {
        hbb_common::sodiumoxide::init().unwrap();
        assert!(Host::parse("{}").is_err());
        assert!(Host::parse(
            &json!({
                "peer_id":"", "peer_public_key":STANDARD.encode(sign::gen_keypair().0.0)
            })
            .to_string()
        )
        .is_err());
        assert!(Host::parse(
            &json!({
                "peer_id":"1234", "peer_public_key":STANDARD.encode([0; 32])
            })
            .to_string()
        )
        .is_err());
    }
}
