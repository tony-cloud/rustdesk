use super::{
    device_guid,
    device_password::{self, FleetPassword, Host},
    digest, now, origin, recovery,
    store::{self, BootstrapWrite},
    Authority, Disposition, EnrollmentReply, Record, STANDARD,
};
use crate::managed_policy::fleet;
use hbb_common::{
    anyhow::{ensure, Context},
    base64::Engine,
    config,
    sodiumoxide::crypto::sign,
    ResultType,
};
use serde_derive::{Deserialize, Serialize};
use serde_json::{json, Value};

pub(super) mod host;

pub(in crate::managed_policy) fn authority() -> Option<String> {
    let configured = option_env!("TCDESK_POLICY_AUTHORITY")?;
    if config::is_outgoing_only() || config::Config::no_register_device() {
        return None;
    }
    origin(configured).ok()
}

#[derive(Deserialize, Serialize, PartialEq)]
#[serde(rename_all = "lowercase")]
enum Phase {
    Requesting,
    Pending,
    Retrying,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Attempt {
    id: String,
    authority: String,
    fingerprint: Option<String>,
    phase: Phase,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    fleet_password: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    recovery: Option<recovery::Ticket>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    authority_key: Option<String>,
}

impl Attempt {
    fn read(bytes: &[u8], authority: &str) -> ResultType<Option<Self>> {
        if bytes == store::DISABLED {
            return Ok(None);
        }
        let attempt: Self = serde_json::from_slice(bytes)?;
        uuid::Uuid::parse_str(&attempt.id)?;
        Ok((attempt.authority == authority).then_some(attempt))
    }

    fn save(&self, expected: &[u8]) -> ResultType<Vec<u8>> {
        let next = serde_json::to_vec(self)?;
        if next != expected {
            store::write_bootstrap(BootstrapWrite::Progress {
                expected,
                next: &next,
            })?;
        }
        Ok(next)
    }
}

pub(in crate::managed_policy) fn fingerprint(public_key: &str) -> Option<String> {
    let key = sign::PublicKey::from_slice(&STANDARD.decode(public_key).ok()?)?;
    Some(digest(&key.0))
}

pub(in crate::managed_policy) fn status() -> Value {
    let mut status = json!({"state":"unenrolled","scope":"machine"});
    let Some(authority) = authority() else {
        return status;
    };
    status["authority"] = json!(authority);
    match store::bootstrap().and_then(|bytes| {
        bytes
            .map(|bytes| Attempt::read(&bytes, &authority))
            .transpose()
    }) {
        Ok(None) => status["auto_enrollment"] = json!("ready"),
        Ok(Some(None)) => status["auto_enrollment"] = json!("disabled"),
        Ok(Some(Some(attempt))) => {
            if attempt.phase == Phase::Pending {
                status["state"] = json!("pending");
            }
            status["auto_enrollment"] = json!(attempt.phase);
            status["fingerprint"] = json!(attempt.fingerprint);
            if let Some(ticket) = attempt.recovery {
                ticket.status(&mut status);
            } else if attempt.authority_key.is_some() {
                status["recovery"] = json!("requesting");
            }
        }
        Err(_) => {
            status["auto_enrollment"] = json!("disabled");
            status["error"] = json!("Cannot read automatic enrollment state");
        }
    }
    status
}

#[derive(Deserialize)]
#[serde(rename_all = "lowercase")]
enum Waiting {
    Pending,
}

#[derive(Deserialize)]
#[serde(untagged, deny_unknown_fields)]
enum Response {
    Waiting { state: Waiting },
    Approved(EnrollmentReply),
}

pub(super) fn fleet_authorized(origin: &str) -> bool {
    authority().as_deref() == Some(origin) && fleet::password_authorized(origin)
}

fn request(attempt: &Attempt, key: &sign::SecretKey) -> ResultType<Option<(Record, String)>> {
    let authority = Authority::new(&attempt.authority)?;
    let guid = device_guid()?;
    let (nonce, challenge) = authority.challenge(&guid, "bootstrap", None)?;
    let (proof, host) = host::proof(
        &authority.origin,
        &guid,
        &nonce,
        key,
        attempt.fleet_password,
    )?;
    let response: Response = authority.post(
        "bootstrap",
        &json!({"payload":proof.payload,"signature":proof.signature,"challenge":challenge}),
    )?;
    match response {
        Response::Waiting {
            state: Waiting::Pending,
        } => Ok(None),
        Response::Approved(reply) => Ok(Some(approved(
            attempt,
            &key.public_key(),
            guid,
            reply,
            host,
        )?)),
    }
}

fn approved(
    attempt: &Attempt,
    key: &sign::PublicKey,
    guid: String,
    reply: EnrollmentReply,
    host: Host,
) -> ResultType<(Record, String)> {
    ensure!(
        !reply.enrollment_id.is_empty() && reply.enrollment_id.len() <= 128,
        "invalid enrollment ID"
    );
    if let Some(pin) = &attempt.authority_key {
        ensure!(pin == &reply.public_key, "recovery authority key changed");
    }
    let snapshot = reply.snapshot.verify_snapshot(
        &reply.public_key,
        &attempt.authority,
        &guid,
        &reply.enrollment_id,
        std::env::consts::OS,
    )?;
    ensure!(
        snapshot.disposition == Disposition::Active,
        "enrollment was revoked"
    );
    let record = Record {
        local_enrollment: attempt.id.clone(),
        authority: attempt.authority.clone(),
        device_guid: guid,
        enrollment_id: reply.enrollment_id,
        public_key: reply.public_key,
        device_public_key: STANDARD.encode(key.0),
        snapshot: reply.snapshot,
        device_password: None,
        password_v2: None,
        password_v2_pinned: false,
        fleet_password: (attempt.fleet_password && fleet_authorized(&attempt.authority))
            .then(|| FleetPassword::pending(host)),
        device_password_disabled: false,
        last_sync: now()?,
        last_restarted_nonce: None,
        error: None,
        recovery: None,
    };
    Ok((record, snapshot.revision))
}

pub(super) fn queue_recovery(authority: String, expected: Option<&[u8]>) -> ResultType<()> {
    let authority_key = expected
        .map(|bytes| Attempt::read(bytes, &authority))
        .transpose()?
        .flatten()
        .and_then(|attempt| attempt.authority_key);
    let key = store::identity(true)?;
    let attempt = Attempt {
        id: uuid::Uuid::new_v4().to_string(),
        authority,
        fingerprint: Some(digest(&key.public_key().0)),
        phase: Phase::Pending,
        fleet_password: false,
        recovery: Some(recovery::Ticket::new(&key)),
        authority_key,
    };
    store::write_bootstrap(BootstrapWrite::Recover {
        expected,
        next: &serde_json::to_vec(&attempt)?,
    })
}

pub(super) fn poll() -> ResultType<bool> {
    let Some(authority) = authority() else {
        return Ok(false);
    };
    let mut bytes = store::bootstrap()?;
    if bytes.is_none() {
        let attempt = Attempt {
            id: uuid::Uuid::new_v4().to_string(),
            authority: authority.clone(),
            fingerprint: None,
            phase: Phase::Requesting,
            fleet_password: fleet_authorized(&authority),
            recovery: None,
            authority_key: None,
        };
        store::write_bootstrap(BootstrapWrite::Begin(&serde_json::to_vec(&attempt)?))?;
        bytes = store::bootstrap()?;
    }
    let bytes = bytes.context("Missing automatic enrollment state")?;
    let Some(mut attempt) = Attempt::read(&bytes, &authority)? else {
        return Ok(false);
    };
    if attempt.fleet_password && !fleet_authorized(&authority) {
        attempt.fleet_password = false;
    }
    let key = store::identity(true)?;
    let fingerprint = digest(&key.public_key().0);
    if (attempt.authority_key.is_some() && attempt.recovery.is_none())
        || attempt
            .fingerprint
            .as_ref()
            .is_some_and(|previous| previous != &fingerprint)
    {
        attempt.recovery = Some(recovery::Ticket::new(&key));
    }
    attempt.fingerprint = Some(fingerprint);
    if let Some(ticket) = &mut attempt.recovery {
        ticket.refresh(&key);
        attempt.fleet_password = false;
    }
    let expected = attempt.save(&bytes)?;
    let response = if let Some(ticket) = &mut attempt.recovery {
        match recovery::request(&authority, &key, ticket, None)? {
            Some((reply, host)) => Ok(Some(approved(
                &attempt,
                &key.public_key(),
                device_guid()?,
                reply,
                host,
            )?)),
            None => Ok(None),
        }
    } else {
        request(&attempt, &key)
    };
    match response {
        Ok(Some((record, revision))) => {
            let applied = serde_json::to_vec(&record)?;
            // Preserve the authority pin if the signed policy file is lost.
            attempt.authority_key = Some(record.public_key.clone());
            attempt.fleet_password = false;
            attempt.phase = Phase::Pending;
            attempt.recovery = None;
            store::write_bootstrap(BootstrapWrite::Enroll {
                expected: &expected,
                record: &applied,
                marker: &serde_json::to_vec(&attempt)?,
            })?;
            crate::managed_policy::overlay::apply_current();
            if !record.device_password_disabled {
                if let Err(error) = device_password::refresh(&applied, record, &revision) {
                    hbb_common::throttled_log!(
                        std::time::Duration::from_secs(300),
                        warn,
                        "Policy applied, but managed device password setup failed: {error}"
                    );
                }
            }
            Ok(true)
        }
        Ok(None) => {
            attempt.phase = Phase::Pending;
            attempt.save(&expected)?;
            Ok(false)
        }
        Err(error) => {
            if error.is::<recovery::Conflict>() {
                queue_recovery(authority, Some(&expected))?;
                return Ok(false);
            }
            attempt.phase = Phase::Retrying;
            attempt.save(&expected)?;
            Err(error)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn old_or_ordinary_attempts_have_no_fleet_authorization() {
        let origin = "https://policy.example";
        let previous = json!({
            "id": uuid::Uuid::new_v4().to_string(), "authority": origin,
            "fingerprint": null, "phase": "pending"
        });
        let attempt = Attempt::read(&serde_json::to_vec(&previous).unwrap(), origin)
            .unwrap()
            .unwrap();
        assert!(!attempt.fleet_password);
        assert_eq!(serde_json::to_value(attempt).unwrap(), previous);
    }

    #[test]
    fn bootstrap_accepts_only_pending_or_a_bound_active_policy() {
        hbb_common::sodiumoxide::init().unwrap();
        let (pin, signer) = sign::gen_keypair();
        let (device, _) = sign::gen_keypair();
        let attempt = Attempt {
            id: uuid::Uuid::new_v4().to_string(),
            authority: "https://policy.example".into(),
            fingerprint: Some(digest(&device.0)),
            phase: Phase::Pending,
            fleet_password: false,
            recovery: None,
            authority_key: None,
        };
        assert!(matches!(
            serde_json::from_value::<Response>(json!({"state":"pending"})).unwrap(),
            Response::Waiting { .. }
        ));
        assert!(
            serde_json::from_value::<Response>(json!({"state":"pending","ticket":"x"})).is_err()
        );
        let enroll = |guid: &str, disposition: &str| {
            let payload = serde_json::to_vec(&json!({
                "schema_version":1, "authority":attempt.authority, "device_guid":"this-machine",
                "enrollment_id":"enrolled", "revision":"1", "disposition":disposition,
                "catalog_sha256":base::managed_policy::catalog_sha256(), "defaults":{}, "enforced":{}
            })).unwrap();
            let message = [b"TcDesk/policy/v1/snapshot\0".as_slice(), &payload].concat();
            let Response::Approved(reply) = serde_json::from_value(json!({
                "public_key":STANDARD.encode(pin.0), "enrollment_id":"enrolled",
                "snapshot":{"payload":STANDARD.encode(payload),
                    "signature":STANDARD.encode(sign::sign_detached(&message, &signer).to_bytes())}
            }))
            .unwrap() else {
                panic!("expected an enrollment reply");
            };
            let host = Host {
                peer_id: "7654321".into(),
                peer_public_key: STANDARD.encode(sign::gen_keypair().0 .0),
            };
            approved(&attempt, &device, guid.into(), reply, host)
        };
        let (record, _) = enroll("this-machine", "active").unwrap();
        assert_eq!(fingerprint(&record.device_public_key), attempt.fingerprint);
        assert_eq!(record.public_key, STANDARD.encode(pin.0));
        assert!(record.device_password.is_none());
        assert!(record.fleet_password.is_none());
        assert!(enroll("another-machine", "active").is_err());
        assert!(enroll("this-machine", "revoked").is_err());
    }
}
