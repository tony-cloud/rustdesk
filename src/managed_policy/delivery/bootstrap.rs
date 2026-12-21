use super::{
    device_guid, digest, now, origin,
    store::{self, BootstrapWrite},
    Authority, Disposition, EnrollmentReply, Record, STANDARD,
};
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

fn request(attempt: &Attempt, key: &sign::SecretKey) -> ResultType<Option<Record>> {
    let authority = Authority::new(&attempt.authority)?;
    let guid = device_guid()?;
    let (nonce, challenge) = authority.challenge(&guid, "bootstrap", None)?;
    let proof = host::proof(&authority.origin, &guid, &nonce, key)?;
    let response: Response = authority.post(
        "bootstrap",
        &json!({"payload":proof.payload,"signature":proof.signature,"challenge":challenge}),
    )?;
    match response {
        Response::Waiting {
            state: Waiting::Pending,
        } => Ok(None),
        Response::Approved(reply) => Ok(Some(approved(attempt, &key.public_key(), guid, reply)?)),
    }
}

fn approved(
    attempt: &Attempt,
    key: &sign::PublicKey,
    guid: String,
    reply: EnrollmentReply,
) -> ResultType<Record> {
    ensure!(
        !reply.enrollment_id.is_empty() && reply.enrollment_id.len() <= 128,
        "invalid enrollment ID"
    );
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
    Ok(Record {
        local_enrollment: attempt.id.clone(),
        authority: attempt.authority.clone(),
        device_guid: guid,
        enrollment_id: reply.enrollment_id,
        public_key: reply.public_key,
        device_public_key: STANDARD.encode(key.0),
        snapshot: reply.snapshot,
        device_password: None,
        last_sync: now()?,
        last_restarted_nonce: None,
        error: None,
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
        };
        store::write_bootstrap(BootstrapWrite::Begin(&serde_json::to_vec(&attempt)?))?;
        bytes = store::bootstrap()?;
    }
    let bytes = bytes.context("Missing automatic enrollment state")?;
    let Some(mut attempt) = Attempt::read(&bytes, &authority)? else {
        return Ok(false);
    };
    let key = store::identity(attempt.fingerprint.is_none())?;
    let fingerprint = digest(&key.public_key().0);
    if let Some(previous) = &attempt.fingerprint {
        ensure!(previous == &fingerprint, "device policy key changed");
    }
    attempt.fingerprint = Some(fingerprint);
    let expected = attempt.save(&bytes)?;
    match request(&attempt, &key) {
        Ok(Some(record)) => {
            store::write_bootstrap(BootstrapWrite::Enroll {
                expected: &expected,
                record: &serde_json::to_vec(&record)?,
            })?;
            crate::managed_policy::overlay::apply_current();
            Ok(true)
        }
        Ok(None) => {
            attempt.phase = Phase::Pending;
            attempt.save(&expected)?;
            Ok(false)
        }
        Err(error) => {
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
    fn bootstrap_accepts_only_pending_or_a_bound_active_policy() {
        hbb_common::sodiumoxide::init().unwrap();
        let (pin, signer) = sign::gen_keypair();
        let (device, _) = sign::gen_keypair();
        let attempt = Attempt {
            id: uuid::Uuid::new_v4().to_string(),
            authority: "https://policy.example".into(),
            fingerprint: Some(digest(&device.0)),
            phase: Phase::Pending,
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
            approved(&attempt, &device, guid.into(), reply)
        };
        let record = enroll("this-machine", "active").unwrap();
        assert_eq!(fingerprint(&record.device_public_key), attempt.fingerprint);
        assert_eq!(record.public_key, STANDARD.encode(pin.0));
        assert!(record.device_password.is_none());
        assert!(enroll("another-machine", "active").is_err());
        assert!(enroll("this-machine", "revoked").is_err());
    }
}
