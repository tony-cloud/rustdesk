use super::{
    bootstrap, device_guid,
    device_password::{self, Host},
    digest, now, read_record, store, Authority, Disposition, EnrollmentReply, Record, State,
    STANDARD,
};
use base::managed_policy::{revision, Signed, Snapshot};
use hbb_common::{
    anyhow::{bail, ensure, Context},
    base64::Engine,
    sodiumoxide::crypto::sign,
    ResultType,
};
use serde_derive::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{fmt, sync::OnceLock};
use uuid::Uuid;

pub(super) fn instance_id() -> &'static str {
    static INSTANCE: OnceLock<String> = OnceLock::new();
    INSTANCE.get_or_init(|| Uuid::new_v4().to_string())
}

#[derive(Debug, Deserialize)]
#[serde(tag = "code", rename_all = "snake_case")]
pub(super) enum Conflict {
    RecoveryNeeded,
    InstanceConflict,
}

impl fmt::Display for Conflict {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::RecoveryNeeded => "Device enrollment requires recovery",
            Self::InstanceConflict => "Another service is using this enrollment",
        })
    }
}

impl std::error::Error for Conflict {}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
enum Decision {
    Pending,
    Conflict,
    Rejected,
    Independent,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Waiting {
    state: Decision,
    request_id: String,
}

#[derive(Deserialize)]
#[serde(untagged, deny_unknown_fields)]
enum Response {
    Waiting(Waiting),
    Approved {
        public_key: String,
        enrollment_id: String,
        snapshot: Signed,
        confirmation: Signed,
    },
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(in crate::managed_policy) struct Ticket {
    pub(super) fingerprint: String,
    instance_id: String,
    waiting: Option<Waiting>,
    pub(super) overlap: bool,
}

#[derive(Clone, Copy)]
pub(super) struct Binding<'a> {
    pub(super) enrollment_id: Option<&'a str>,
    pub(super) revision: Option<&'a str>,
    pub(super) instance_id: &'a str,
}

impl Ticket {
    pub(super) fn new(key: &sign::SecretKey) -> Self {
        Self {
            fingerprint: digest(&key.public_key().0),
            instance_id: instance_id().to_owned(),
            waiting: None,
            overlap: false,
        }
    }

    pub(super) fn refresh(&mut self, key: &sign::SecretKey) {
        if self.fingerprint != digest(&key.public_key().0) || self.instance_id != instance_id() {
            *self = Self::new(key);
        }
    }

    pub(super) fn binding<'a>(&'a self, current: Option<&'a Snapshot>) -> Binding<'a> {
        Binding {
            enrollment_id: current.map(|s| s.enrollment_id.as_str()),
            revision: current.map(|s| s.revision.as_str()),
            instance_id: &self.instance_id,
        }
    }

    pub(in crate::managed_policy) fn status(&self, status: &mut Value) {
        status["fingerprint"] = json!(self.fingerprint);
        match &self.waiting {
            None => status["recovery"] = json!("requesting"),
            Some(waiting) => {
                status["recovery"] = json!(waiting.state);
                status["recovery_request_id"] = json!(waiting.request_id);
                if matches!(waiting.state, Decision::Independent) {
                    status["recovery_action"] = json!("--register-as-new");
                }
            }
        }
    }
}

pub(super) fn queue() -> ResultType<()> {
    let authority = bootstrap::authority().context("automatic enrollment is unavailable")?;
    match read_record()? {
        State::None => bootstrap::queue_recovery(authority, store::bootstrap()?.as_deref())?,
        State::Applied(old, mut record, current) => {
            ensure!(
                record.authority == authority && current.disposition == Disposition::Active,
                "enrollment is not eligible for recovery"
            );
            record.recovery = Some(Ticket::new(&store::identity(true)?));
            store::replace(Some(&old), Some(&serde_json::to_vec(&record)?))?;
        }
        State::Pending(_) => bail!("a manual enrollment is in progress"),
    }
    println!("Recovery queued for the installed service. Check --policy status for the result.");
    Ok(())
}

pub(super) fn request(
    origin: &str,
    key: &sign::SecretKey,
    ticket: &mut Ticket,
    current: Option<&Snapshot>,
) -> ResultType<Option<(EnrollmentReply, Host)>> {
    let authority = Authority::new(origin)?;
    let guid = device_guid()?;
    let binding = ticket.binding(current);
    let (nonce, challenge) = authority.challenge(&guid, "recover", binding.enrollment_id)?;
    let (proof, host) = bootstrap::host::recovery_proof(origin, &guid, &nonce, key, binding)?;
    let reply: Response = authority.post(
        "recover",
        &json!({"payload":proof.payload,"signature":proof.signature,"challenge":challenge}),
    )?;
    match reply {
        Response::Approved {
            public_key,
            enrollment_id,
            snapshot,
            confirmation,
        } => {
            let reply = EnrollmentReply {
                public_key,
                enrollment_id,
                snapshot,
            };
            verify_confirmation(
                &reply,
                &confirmation,
                &nonce,
                &key.public_key(),
                binding.instance_id,
            )?;
            Ok(Some((reply, host)))
        }
        Response::Waiting(waiting) => {
            Uuid::parse_str(&waiting.request_id)?;
            ticket.waiting = Some(waiting);
            Ok(None)
        }
    }
}

fn verify_confirmation(
    reply: &EnrollmentReply,
    confirmation: &Signed,
    nonce: &str,
    key: &sign::PublicKey,
    instance: &str,
) -> ResultType<()> {
    let confirmed: Value =
        serde_json::from_slice(&confirmation.verify_recovery_confirmation(&reply.public_key)?)?;
    ensure!(
        confirmed
            == json!({
                "nonce": nonce,
                "public_key": STANDARD.encode(key.0),
                "instance_id": instance,
                "enrollment_id": reply.enrollment_id,
                "snapshot_sha256": digest(&STANDARD.decode(&reply.snapshot.payload)?),
            }),
        "recovery confirmation does not match the request"
    );
    Ok(())
}

fn accept(
    record: &mut Record,
    current: &Snapshot,
    key: &sign::PublicKey,
    guid: String,
    reply: EnrollmentReply,
) -> ResultType<()> {
    ensure!(
        current.disposition == Disposition::Active
            && record.device_guid == guid
            && record.public_key == reply.public_key
            && !reply.enrollment_id.is_empty()
            && reply.enrollment_id.len() <= 128,
        "invalid recovery authority or enrollment"
    );
    let next = reply.snapshot.verify_snapshot(
        &record.public_key,
        &record.authority,
        &guid,
        &reply.enrollment_id,
        std::env::consts::OS,
    )?;
    ensure!(
        next.disposition == Disposition::Active
            && revision(&next.revision)? >= revision(&current.revision)?,
        "stale or revoked recovery policy"
    );
    if record.enrollment_id == reply.enrollment_id {
        ensure!(
            record.device_public_key == STANDARD.encode(key.0),
            "policy key change requires a new enrollment"
        );
        reply
            .snapshot
            .accept_after(&next, &record.snapshot, current)?;
    } else {
        if next.revision == current.revision {
            let mut previous: Value =
                serde_json::from_slice(&STANDARD.decode(&record.snapshot.payload)?)?;
            previous["enrollment_id"] = json!(reply.enrollment_id);
            let incoming: Value =
                serde_json::from_slice(&STANDARD.decode(&reply.snapshot.payload)?)?;
            ensure!(incoming == previous, "conflicting recovery policy revision");
        }
        record.local_enrollment = Uuid::new_v4().to_string();
        record.device_password = None;
        // The previous enrollment's delivery cannot authenticate the new binding.
        record.password_v2 = None;
        record.fleet_password = None;
    }
    record.enrollment_id = reply.enrollment_id;
    record.device_public_key = STANDARD.encode(key.0);
    record.snapshot = reply.snapshot;
    record.last_sync = now()?;
    record.error = None;
    record.recovery = None;
    Ok(())
}

pub(super) fn resume(
    old: &[u8],
    mut record: Record,
    current: &Snapshot,
    overlap: bool,
) -> ResultType<bool> {
    let key = store::identity(true)?;
    let provisional = overlap && record.recovery.as_ref().map_or(true, |ticket| ticket.overlap);
    let ticket = record.recovery.get_or_insert_with(|| Ticket::new(&key));
    ticket.refresh(&key);
    ticket.overlap = provisional;
    let expected = serde_json::to_vec(&record)?;
    if expected != old {
        store::replace(Some(old), Some(&expected))?;
    }
    let ticket = record
        .recovery
        .as_mut()
        .context("missing recovery attempt")?;
    let result = request(&record.authority, &key, ticket, Some(current));
    let applied_revision = match result {
        Ok(Some((reply, _))) => {
            accept(
                &mut record,
                current,
                &key.public_key(),
                device_guid()?,
                reply,
            )?;
            Some(record.verify()?.revision)
        }
        Ok(None) => None,
        Err(error) => {
            record.error = Some(error.to_string());
            let next = serde_json::to_vec(&record)?;
            if next != expected {
                store::replace(Some(&expected), Some(&next))?;
            }
            return Err(error);
        }
    };
    let next = serde_json::to_vec(&record)?;
    if next != expected {
        store::replace(Some(&expected), Some(&next))?;
    }
    if let Some(revision) = applied_revision {
        crate::managed_policy::overlay::apply_current();
        if let Err(error) = device_password::refresh(&next, record, &revision) {
            hbb_common::throttled_log!(
                std::time::Duration::from_secs(300),
                warn,
                "Recovery applied, but managed device password setup failed: {error}"
            );
        }
        return Ok(true);
    }
    Ok(false)
}

#[cfg(test)]
mod tests {
    use super::*;
    use base::managed_policy::catalog_sha256;
    use hbb_common::sodiumoxide;

    #[test]
    fn recovery_requires_pinned_current_policy_before_replacing_a_cached_enrollment() {
        sodiumoxide::init().unwrap();
        let (pin, signer) = sign::gen_keypair();
        let (candidate, _) = sign::gen_keypair();
        let authority = "https://policy.example";
        let reply = |guid: &str, enrollment: &str, revision: &str| {
            let payload = serde_json::to_vec(&json!({
                "schema_version":1,"authority":authority,"device_guid":guid,
                "enrollment_id":enrollment,"revision":revision,"disposition":"active",
                "catalog_sha256":catalog_sha256(),"defaults":{},"enforced":{}
            }))
            .unwrap();
            let message = [b"TcDesk/policy/v1/snapshot\0".as_slice(), &payload].concat();
            EnrollmentReply {
                public_key: STANDARD.encode(pin.0),
                enrollment_id: enrollment.into(),
                snapshot: Signed {
                    payload: STANDARD.encode(payload),
                    signature: STANDARD.encode(sign::sign_detached(&message, &signer).to_bytes()),
                },
            }
        };
        let old = reply("new", "previous", "42");
        let mut record: Record = serde_json::from_value(json!({
            "local_enrollment":"local","authority":authority,"device_guid":"new",
            "enrollment_id":old.enrollment_id,"public_key":old.public_key,
            "device_public_key":"previous-key","snapshot":old.snapshot,"last_sync":1,
            "device_password":{"payload":"","signature":""}
        }))
        .unwrap();
        let current = record.verify_binding().unwrap();
        let mut impostor = reply("new", "approved", "43");
        impostor.public_key = STANDARD.encode(sign::gen_keypair().0 .0);
        for invalid in [
            impostor,
            reply("other", "approved", "43"),
            reply("new", "approved", "41"),
            reply("new", "previous", "43"),
        ] {
            assert!(accept(&mut record, &current, &candidate, "new".into(), invalid).is_err());
            assert_eq!(record.verify_binding().unwrap().revision, "42");
            assert!(record.device_password.is_some());
        }
        let approved = reply("new", "approved", "43");
        let payload = serde_json::to_vec(&json!({
            "nonce":"nonce", "instance_id":instance_id(), "enrollment_id":"approved",
            "public_key":STANDARD.encode(candidate.0),
            "snapshot_sha256":digest(&STANDARD.decode(&approved.snapshot.payload).unwrap())
        }))
        .unwrap();
        let message = [
            b"TcDesk/policy/v1/recover-confirmation\0".as_slice(),
            &payload,
        ]
        .concat();
        let confirmation = Signed {
            payload: STANDARD.encode(payload),
            signature: STANDARD.encode(sign::sign_detached(&message, &signer).to_bytes()),
        };
        verify_confirmation(&approved, &confirmation, "nonce", &candidate, instance_id()).unwrap();
        assert!(verify_confirmation(
            &approved,
            &confirmation,
            "replay",
            &candidate,
            instance_id()
        )
        .is_err());
        assert!(
            verify_confirmation(&approved, &confirmation, "nonce", &candidate, "other").is_err()
        );
        accept(&mut record, &current, &candidate, "new".into(), approved).unwrap();
        let next = record.verify_binding().unwrap();
        assert_eq!(next.device_guid, "new");
        assert_eq!(next.enrollment_id, "approved");
        assert_eq!(record.device_public_key, STANDARD.encode(candidate.0));
        assert!(record.device_password.is_none() && record.fleet_password.is_none());
    }

    #[test]
    fn independent_decision_only_reports_the_local_registration_command() {
        let reply = json!({"state":"independent","request_id":Uuid::new_v4().to_string()});
        let Response::Waiting(waiting) = serde_json::from_value(reply.clone()).unwrap() else {
            panic!("expected a local action");
        };
        let ticket = Ticket {
            fingerprint: String::new(),
            instance_id: instance_id().to_owned(),
            waiting: Some(waiting),
            overlap: false,
        };
        let mut status = json!({"state":"applied"});
        ticket.status(&mut status);
        assert_eq!(status["state"], "applied");
        assert_eq!(status["recovery_action"], "--register-as-new");
        let mut invalid = reply;
        invalid["wipe"] = json!(true);
        assert!(serde_json::from_value::<Response>(invalid).is_err());
    }
}
