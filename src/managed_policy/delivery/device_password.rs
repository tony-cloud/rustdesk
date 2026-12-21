use super::{
    catalog_sha256, now, read_record, store, Authority, Disposition, Proof, Record, Signed, State,
    STANDARD,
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

const MAX_LIFETIME: u64 = 7 * 24 * 60 * 60;
const HOST_UNAVAILABLE: &str =
    "Start the installed TcDesk host in the active desktop session and try again";

#[derive(Serialize, Deserialize, PartialEq)]
pub(super) struct Host {
    pub(super) peer_id: String,
    peer_public_key: String,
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

#[derive(Serialize, Deserialize, PartialEq)]
struct Consent {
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
        let Some(sealed) = self
            .sealed_password
            .as_ref()
            .and_then(|s| STANDARD.decode(s).ok())
        else {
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
}

pub(crate) fn matches(check: impl FnOnce(&str) -> bool) -> bool {
    let Ok(State::Applied(_, record, snapshot)) = read_record() else {
        return false;
    };
    let Some(signed) = record
        .device_password
        .as_ref()
        .filter(|_| snapshot.disposition == Disposition::Active)
    else {
        return false;
    };
    let (Ok(lease), Some((host, key)), Ok(time)) =
        (Lease::verify(&record, signed), Host::local(), now())
    else {
        return false;
    };
    lease.matches(&host, &key, time, check)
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
    let consent = Consent {
        peer_id: host.peer_id,
        peer_public_key: host.peer_public_key,
        consent_id: Uuid::new_v4().to_string(),
        tenant_guid: tenant.cloned(),
    };
    record.device_password = request(&record, &snapshot.revision, "enable", &consent)?;
    store::replace(Some(&old), Some(&serde_json::to_vec(&record)?))?;
    println!("Device password enabled for host {}.", consent.peer_id);
    Ok(())
}

pub(super) fn disable() -> ResultType<()> {
    let State::Applied(old, mut record, snapshot) = read_record()? else {
        return Err(anyhow!("device is not enrolled"));
    };
    if let Some(signed) = record.device_password.take() {
        store::replace(Some(&old), Some(&serde_json::to_vec(&record)?))?;
        if Lease::verify(&record, &signed)
            .and_then(|lease| request(&record, &snapshot.revision, "disable", &lease.consent))
            .is_err()
        {
            eprintln!("The server copy may remain available until expiry. To end machine management too, revoke the enrollment in the admin console.");
        }
    }
    println!("Device password disabled locally.");
    Ok(())
}

pub(super) fn refresh(applied: &[u8], mut record: Record, revision: &str) -> ResultType<()> {
    let Some(signed) = &record.device_password else {
        return Ok(());
    };
    let consent = Lease::verify(&record, signed)?.consent;
    if !consent.matches(&Host::active()?) {
        record.device_password = None;
        store::replace(Some(applied), Some(&serde_json::to_vec(&record)?))?;
        request(&record, revision, "disable", &consent)
            .context("Host identity changed. The password was removed locally but the authority did not confirm removal.")?;
        return Ok(());
    }
    record.device_password = request(&record, revision, "sync", &consent)?;
    store::replace(Some(applied), Some(&serde_json::to_vec(&record)?))
}

#[cfg(test)]
mod tests {
    use super::*;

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

        claims["sealed_password"] = json!(null);
        claims["expires_at"] = json!(0);
        let disabled = Lease::verify(&record, &sign_lease(&claims)).unwrap();
        assert!(disabled
            .delivered("fresh", &lease.consent, "enable", 100)
            .is_err());
        assert!(!disabled
            .delivered("fresh", &lease.consent, "sync", 100)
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
