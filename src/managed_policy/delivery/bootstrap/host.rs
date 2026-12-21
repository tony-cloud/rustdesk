use super::{authority, device_guid, digest, fleet_authorized, recovery, store, Attempt, STANDARD};
use crate::managed_policy::delivery::{
    catalog_sha256, device_password::Host, Proof, Signed, URL_SAFE_NO_PAD,
};
use hbb_common::{
    anyhow::{anyhow, ensure, Context},
    base64::Engine,
    sodiumoxide::{self, crypto::sign},
    ResultType,
};
use serde_derive::{Deserialize, Serialize};

pub(crate) const BOOTSTRAP_HOST_PREFIX: &str = "managed-policy-bootstrap-host:";
const CONTEXT: &[u8] = b"TcDesk/policy/v1/bootstrap-host\0";
const FLEET_CONTEXT: &[u8] = b"TcDesk/policy/v1/bootstrap-host-fleet\0";
const RECOVER_CONTEXT: &[u8] = b"TcDesk/policy/v1/recover-host\0";

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Binding {
    peer_id: String,
    peer_public_key: String,
    signature: String,
}

struct HostChallenge<'a> {
    authority: &'a str,
    guid: &'a str,
    platform: &'a str,
    catalog: &'a str,
    nonce: &'a str,
    fingerprint: &'a str,
    fleet_password: bool,
    recovery: Option<recovery::Binding<'a>>,
}

impl<'a> HostChallenge<'a> {
    fn new(
        authority: &'a str,
        guid: &'a str,
        nonce: &'a str,
        fingerprint: &'a str,
        fleet_password: bool,
    ) -> Self {
        Self {
            authority,
            guid,
            platform: std::env::consts::OS,
            catalog: catalog_sha256(),
            nonce,
            fingerprint,
            fleet_password,
            recovery: None,
        }
    }

    fn message(&self, peer_id: &str, peer_public_key: &str) -> ResultType<Vec<u8>> {
        if let Some(binding) = self.recovery {
            let mut message = RECOVER_CONTEXT.to_vec();
            serde_json::to_writer(
                &mut message,
                &(
                    self.authority,
                    self.guid,
                    self.platform,
                    self.catalog,
                    self.nonce,
                    self.fingerprint,
                    peer_id,
                    peer_public_key,
                    binding.enrollment_id,
                    binding.instance_id,
                    false,
                ),
            )?;
            return Ok(message);
        }
        let mut message = if self.fleet_password {
            FLEET_CONTEXT
        } else {
            CONTEXT
        }
        .to_vec();
        serde_json::to_writer(
            &mut message,
            &(
                self.authority,
                self.guid,
                self.platform,
                self.catalog,
                self.nonce,
                self.fingerprint,
                peer_id,
                peer_public_key,
            ),
        )?;
        Ok(message)
    }

    fn sign(&self, peer_id: String, key: &sign::SecretKey) -> ResultType<Binding> {
        let peer_public_key = STANDARD.encode(key.public_key().0);
        let signature = sign::sign_detached(&self.message(&peer_id, &peer_public_key)?, key);
        Ok(Binding {
            peer_id,
            peer_public_key,
            signature: STANDARD.encode(signature.to_bytes()),
        })
    }

    fn proof(&self, key: &sign::SecretKey, binding: Binding) -> ResultType<(Signed, Host)> {
        sodiumoxide::init().map_err(|_| anyhow!("cryptography unavailable"))?;
        let public = sign::PublicKey::from_slice(&STANDARD.decode(&binding.peer_public_key)?)
            .context("invalid host key")?;
        let signature = sign::Signature::from_bytes(&STANDARD.decode(&binding.signature)?)
            .map_err(|_| anyhow!("invalid host signature"))?;
        let message = self.message(&binding.peer_id, &binding.peer_public_key)?;
        ensure!(
            !binding.peer_id.is_empty()
                && binding.peer_id.len() <= 256
                && sign::verify_detached(&signature, &message, &public),
            "invalid host binding"
        );
        let proof = Proof {
            schema_version: 1,
            operation: if self.recovery.is_some() {
                "recover"
            } else {
                "bootstrap"
            },
            platform: self.platform,
            authority: self.authority,
            device_guid: self.guid,
            enrollment_id: self.recovery.and_then(|binding| binding.enrollment_id),
            applied_revision: self.recovery.and_then(|binding| binding.revision),
            nonce: self.nonce,
            public_key: &STANDARD.encode(key.public_key().0),
            catalog_sha256: self.catalog,
            status: if self.recovery.is_some() {
                "recover-host"
            } else if self.fleet_password {
                "enrolling-host-fleet"
            } else {
                "enrolling-host"
            },
            ticket_sha256: None,
            effective_sources: None,
        };
        let host = serde_json::to_value(&binding)?;
        let proof = match self.recovery {
            Some(binding) => proof.sign_instance(key, binding.instance_id, Some(host))?,
            None => proof.sign_bootstrap_host(key, host)?,
        };
        Ok((
            proof,
            Host {
                peer_id: binding.peer_id,
                peer_public_key: binding.peer_public_key,
            },
        ))
    }
}

fn valid_nonce(nonce: &str) -> bool {
    nonce.len() == 43
        && URL_SAFE_NO_PAD
            .decode(nonce)
            .is_ok_and(|bytes| bytes.len() == 32)
}

// The desktop accepts only a challenge. The elevated service cannot supply a
// different policy key, machine identity, or authority for this host to sign.
pub(crate) fn bootstrap_host_reply(nonce: &str) -> ResultType<String> {
    ensure!(valid_nonce(nonce), "invalid bootstrap challenge");
    #[cfg(windows)]
    {
        use crate::platform::windows as platform;
        let session = platform::get_current_process_session_id().context("missing host session")?;
        ensure!(
            session != 0
                && session != u32::MAX
                && (session == platform::get_current_session_id(false)
                    || (platform::is_share_rdp()
                        && platform::get_available_sessions(false)
                            .iter()
                            .any(|s| s.sid == session))),
            "inactive desktop host"
        );
    }
    let authority = authority().context("automatic enrollment is unavailable")?;
    if let crate::managed_policy::State::Applied(_, record, snapshot) =
        crate::managed_policy::read_record()?
    {
        ensure!(
            record.authority == authority && snapshot.disposition == super::Disposition::Active,
            "enrollment recovery is unavailable"
        );
        let ticket = record
            .recovery
            .context("no enrollment recovery in progress")?;
        return recovery_reply(&authority, nonce, &ticket, Some(&snapshot));
    }
    let state = store::bootstrap()?.context("no automatic enrollment attempt")?;
    let attempt = Attempt::read(&state, &authority)?.context("automatic enrollment disabled")?;
    ensure!(store::read()?.is_none(), "already enrolled");
    if let Some(ticket) = attempt.recovery {
        return recovery_reply(&authority, nonce, &ticket, None);
    }
    ensure!(
        !attempt.fleet_password || fleet_authorized(&authority),
        "fleet authorization unavailable"
    );
    let fingerprint = attempt.fingerprint.context("missing policy fingerprint")?;
    ensure!(
        fingerprint.len() == 64
            && fingerprint
                .bytes()
                .all(|b| b.is_ascii_digit() || matches!(b, b'a'..=b'f')),
        "invalid automatic enrollment state"
    );
    sodiumoxide::init().map_err(|_| anyhow!("cryptography unavailable"))?;
    let (host, key) = Host::local().context("host identity unavailable")?;
    let guid = device_guid()?;
    let binding = HostChallenge::new(
        &authority,
        &guid,
        nonce,
        &fingerprint,
        attempt.fleet_password,
    )
    .sign(host.peer_id, &key)?;
    Ok(serde_json::to_string(&binding)?)
}

fn recovery_reply(
    authority: &str,
    nonce: &str,
    ticket: &recovery::Ticket,
    snapshot: Option<&base::managed_policy::Snapshot>,
) -> ResultType<String> {
    sodiumoxide::init().map_err(|_| anyhow!("cryptography unavailable"))?;
    let (host, key) = Host::local().context("host identity unavailable")?;
    let guid = device_guid()?;
    let mut challenge = HostChallenge::new(authority, &guid, nonce, &ticket.fingerprint, false);
    challenge.recovery = Some(ticket.binding(snapshot));
    Ok(serde_json::to_string(&challenge.sign(host.peer_id, &key)?)?)
}

pub(in crate::managed_policy::delivery) fn recovery_proof(
    authority: &str,
    guid: &str,
    nonce: &str,
    key: &sign::SecretKey,
    binding: recovery::Binding<'_>,
) -> ResultType<(Signed, Host)> {
    #[cfg(unix)]
    let _scope = crate::ipc::UserMainIpcScope::new();
    let raw = crate::ipc::get_config(&format!("{BOOTSTRAP_HOST_PREFIX}{nonce}"))?
        .context("active desktop host unavailable")?;
    ensure!(raw.len() <= 2048, "oversized host binding");
    let fingerprint = digest(&key.public_key().0);
    let mut challenge = HostChallenge::new(authority, guid, nonce, &fingerprint, false);
    challenge.recovery = Some(binding);
    challenge.proof(key, serde_json::from_str(&raw)?)
}

pub(super) fn proof(
    authority: &str,
    guid: &str,
    nonce: &str,
    key: &sign::SecretKey,
    fleet_password: bool,
) -> ResultType<(Signed, Host)> {
    #[cfg(unix)]
    let _scope = crate::ipc::UserMainIpcScope::new();
    let raw = crate::ipc::get_config(&format!("{BOOTSTRAP_HOST_PREFIX}{nonce}"))?
        .context("active desktop host unavailable")?;
    ensure!(raw.len() <= 2048, "oversized host binding");
    ensure!(store::read()?.is_none(), "already enrolled");
    let fingerprint = digest(&key.public_key().0);
    HostChallenge::new(authority, guid, nonce, &fingerprint, fleet_password)
        .proof(key, serde_json::from_str(&raw)?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bootstrap_ipc_accepts_only_canonical_challenges() {
        let nonce = URL_SAFE_NO_PAD.encode([0x33; 32]);
        assert!(valid_nonce(&nonce));
        assert!(!valid_nonce(&format!("{nonce}=")));
        assert!(!valid_nonce(&format!("{}N", &nonce[..42])));
        assert!(!valid_nonce(&URL_SAFE_NO_PAD.encode([0x33; 31])));
    }

    #[test]
    fn recovery_host_proof_binds_the_instance_and_previous_enrollment() {
        sodiumoxide::init().unwrap();
        let (_, host) = sign::gen_keypair();
        let (public, key) = sign::gen_keypair();
        let nonce = URL_SAFE_NO_PAD.encode([0x33; 32]);
        let fingerprint = digest(&public.0);
        let mut challenge = HostChallenge::new(
            "https://policy.example",
            "guid",
            &nonce,
            &fingerprint,
            false,
        );
        let binding = recovery::Binding {
            enrollment_id: Some("previous"),
            revision: Some("42"),
            instance_id: recovery::instance_id(),
        };
        challenge.recovery = Some(binding);
        let peer = challenge.sign("7654321".into(), &host).unwrap();
        let (proof, _) = challenge.proof(&key, peer).unwrap();
        let payload = STANDARD.decode(proof.payload).unwrap();
        let json: serde_json::Value = serde_json::from_slice(&payload).unwrap();
        assert_eq!(json["status"], "recover-host");
        assert_eq!(json["operation"], "recover");
        assert_eq!(json["instance_id"], binding.instance_id);
        assert_eq!(json["enrollment_id"], "previous");
        assert_eq!(json["applied_revision"], "42");
        for changed in [
            recovery::Binding {
                enrollment_id: None,
                ..binding
            },
            recovery::Binding {
                instance_id: "other",
                ..binding
            },
        ] {
            challenge.recovery = Some(changed);
            let peer = serde_json::from_value(json["bootstrap_host"].clone()).unwrap();
            assert!(challenge.proof(&key, peer).is_err());
        }
    }

    #[test]
    fn bootstrap_proof_binds_the_registered_host_to_this_policy_key_and_challenge() {
        sodiumoxide::init().unwrap();
        let (_, host) = sign::keypair_from_seed(&sign::Seed([0x11; 32]));
        let (public, key) = sign::keypair_from_seed(&sign::Seed([0x22; 32]));
        let nonce = URL_SAFE_NO_PAD.encode([0x33; 32]);
        let fingerprint = digest(&public.0);
        let mut challenge = HostChallenge {
            authority: "https://policy.example",
            guid: "dGVzdC1tYWNoaW5l",
            platform: "linux",
            catalog: "0f061cdc29e87193015456d9e5066307317728ca859b1e3c8cf67e36cf12bbd8",
            nonce: &nonce,
            fingerprint: &fingerprint,
            fleet_password: false,
            recovery: None,
        };
        let binding = challenge.sign("7654321".into(), &host).unwrap();
        assert_eq!(
            binding.signature,
            "nm2byHRyBrvKw+BStp7ol+qbnFBTwmRFW2ywNt7LOX2/nWQnDtSx/xhhFDNBYo+CITkRlKpZ1zvMWd4nzh6MBA=="
        );
        let (proof, verified) = challenge.proof(&key, binding).unwrap();
        let payload = STANDARD.decode(proof.payload).unwrap();
        let signature =
            sign::Signature::from_bytes(&STANDARD.decode(proof.signature).unwrap()).unwrap();
        let message = [b"TcDesk/policy/v1/device-proof\0".as_slice(), &payload].concat();
        assert!(sign::verify_detached(&signature, &message, &public));
        let proof: serde_json::Value = serde_json::from_slice(&payload).unwrap();
        assert_eq!(proof["status"], "enrolling-host");
        assert_eq!(proof["operation"], "bootstrap");
        assert_eq!(proof["nonce"], nonce);
        assert_eq!(proof["public_key"], STANDARD.encode(public.0));
        assert_eq!(proof["bootstrap_host"]["peer_id"], "7654321");
        assert_eq!(verified.peer_id, proof["bootstrap_host"]["peer_id"]);
        assert_eq!(
            verified.peer_public_key,
            proof["bootstrap_host"]["peer_public_key"]
        );
        challenge.fleet_password = true;
        let old = serde_json::from_value(proof["bootstrap_host"].clone()).unwrap();
        assert!(challenge.proof(&key, old).is_err());
        let (fleet, _) = challenge
            .proof(&key, challenge.sign("7654321".into(), &host).unwrap())
            .unwrap();
        let fleet: serde_json::Value =
            serde_json::from_slice(&STANDARD.decode(fleet.payload).unwrap()).unwrap();
        assert_eq!(fleet["status"], "enrolling-host-fleet");
        assert_ne!(
            fleet["bootstrap_host"]["signature"],
            proof["bootstrap_host"]["signature"]
        );
        challenge.fleet_password = false;
        let old = serde_json::from_value(proof["bootstrap_host"].clone()).unwrap();
        challenge.nonce = "different";
        assert!(challenge.proof(&key, old).is_err());
    }
}
