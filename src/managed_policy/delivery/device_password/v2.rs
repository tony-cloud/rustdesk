use super::{
    catalog_sha256, read_record, store, Authority, Disposition, Host, PasswordVersion, Proof,
    Record, Signed, State, MAX_LIFETIME, STANDARD,
};
use crate::managed_policy::delivery::UnsupportedPasswordChallenge;
use base::managed_policy::revision;
use hbb_common::{
    anyhow::{anyhow, ensure, Context},
    base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine},
    sodiumoxide::crypto::{sealedbox, sign},
    ResultType,
};
use serde_derive::Deserialize;
use serde_json::json;
use uuid::Uuid;

#[derive(Clone, PartialEq, Eq)]
pub(crate) struct ManagedHost {
    pub(crate) authority: String,
    pub(crate) device_guid: String,
    pub(crate) enrollment_id: String,
    pub(crate) public_key: String,
    pub(crate) peer_guid: String,
    pub(crate) peer_id: String,
    pub(crate) peer_public_key: String,
    pub(crate) delivery_revision: String,
    pub(crate) password_epoch: i64,
    pub(crate) access_generation: i64,
    pub(crate) lease_expires_at: i64,
    pub(crate) password_deadline: i64,
    pub(crate) activated: bool,
    pub(crate) managed_enabled: bool,
}

impl ManagedHost {
    pub(crate) fn lease_possible_at(&self, time: i64, skew: i64) -> bool {
        self.managed_enabled
            && self.lease_expires_at > time.saturating_sub(skew)
            && self.lease_expires_at <= time.saturating_add(MAX_LIFETIME as i64 + skew)
    }
}

#[derive(Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub(super) struct Delivery {
    schema_version: u32,
    authority: String,
    device_guid: String,
    enrollment_id: String,
    nonce: String,
    peer_guid: String,
    peer_id: String,
    peer_public_key: String,
    pub(super) activated: bool,
    pub(super) enabled: bool,
    local_blocked: bool,
    delivery_revision: String,
    password_epoch: i64,
    access_generation: i64,
    issued_at: i64,
    password_deadline: i64,
    lease_expires_at: i64,
    #[serde(deserialize_with = "serde::Deserialize::deserialize")]
    sealed_password: Option<String>,
}

impl Delivery {
    fn verify(record: &Record, signed: &Signed) -> ResultType<Self> {
        let bytes = signed.verify_password_v2(&record.public_key)?;
        let d: Self = serde_json::from_slice(&bytes).context("invalid password delivery")?;
        ensure!(
            d.schema_version == 2
                && d.authority == record.authority
                && d.device_guid == record.device_guid
                && d.enrollment_id == record.enrollment_id
                && Uuid::parse_str(&d.peer_guid).is_ok_and(|id| id.to_string() == d.peer_guid)
                && URL_SAFE_NO_PAD.decode(&d.nonce)?.len() == 32
                && d.password_epoch >= 0
                && d.access_generation >= 0
                && (revision(&d.delivery_revision)? > 0) == d.activated
                && (!d.local_blocked || d.activated),
            "invalid password registration"
        );
        if d.enabled {
            ensure!(
                d.activated
                    && !d.local_blocked
                    && d.password_epoch > 0
                    && d.issued_at > 0
                    && d.password_deadline > d.issued_at
                    && d.password_deadline - d.issued_at <= 30 * 86400
                    && d.lease_expires_at > d.issued_at
                    && d.sealed_password
                        .as_ref()
                        .and_then(|s| STANDARD.decode(s).ok())
                        .is_some_and(|s| s.len() == sealedbox::SEALBYTES + 24),
                "invalid managed password lease"
            );
        } else {
            ensure!(
                d.sealed_password.is_none()
                    && d.issued_at == 0
                    && d.password_deadline == 0
                    && d.lease_expires_at == 0,
                "invalid managed password disable"
            );
        }
        Ok(d)
    }

    pub(super) fn stored(record: &Record) -> ResultType<Option<Self>> {
        record
            .password_v2
            .as_ref()
            .map(|signed| Self::verify(record, signed))
            .transpose()
    }

    pub(super) fn into_host(self) -> Host {
        Host {
            peer_id: self.peer_id,
            peer_public_key: self.peer_public_key,
        }
    }

    pub(super) fn bound_to(&self, host: &Host) -> bool {
        self.peer_id == host.peer_id && self.peer_public_key == host.peer_public_key
    }

    pub(super) fn matched_password(
        &self,
        key: &sign::SecretKey,
        check: impl FnOnce(&str) -> bool,
    ) -> Option<PasswordVersion> {
        // Only a newer signed delivery can replace the installed password while offline.
        (self.enabled && super::check_password(self.sealed_password.as_deref(), key, check))
            .then_some(PasswordVersion {
                epoch: self.password_epoch,
                access_generation: self.access_generation,
            })
    }

    fn accept(
        record: &Record,
        signed: &Signed,
        nonce: &str,
        host: &Host,
        previous: Option<Self>,
    ) -> ResultType<Self> {
        let d = Self::verify(record, signed)?;
        ensure!(
            d.nonce == nonce && d.bound_to(host) && (!record.password_v2_pinned || d.activated),
            "password delivery does not match this host or request"
        );
        if let Some(previous) = previous {
            d.accept_after(previous)?;
        }
        Ok(d)
    }

    fn accept_after(&self, mut previous: Self) -> ResultType<()> {
        ensure!(
            self.password_epoch >= previous.password_epoch
                && self.access_generation >= previous.access_generation
                && revision(&self.delivery_revision)? >= revision(&previous.delivery_revision)?,
            "stale password delivery"
        );
        if self.delivery_revision == previous.delivery_revision {
            previous.nonce.clone_from(&self.nonce);
            ensure!(self == &previous, "conflicting password delivery");
        }
        Ok(())
    }
}

// The desktop can read the signed machine record but cannot use the service identity.
pub(crate) fn current_v2() -> ResultType<Option<ManagedHost>> {
    let record = match read_record()? {
        State::None => return Ok(None),
        State::Applied(_, record, snapshot) if snapshot.disposition == Disposition::Active => {
            record
        }
        _ => return Err(anyhow!("host enrollment is not active")),
    };
    let d = Delivery::stored(&record)?.context("host registration is unavailable")?;
    let (host, _) = Host::local().context("desktop host identity unavailable")?;
    ensure!(d.bound_to(&host), "host registration changed");
    let managed_enabled =
        !record.device_password_disabled && record.password_v2_pinned && d.enabled;
    Ok(Some(ManagedHost {
        authority: d.authority,
        device_guid: d.device_guid,
        enrollment_id: d.enrollment_id,
        public_key: record.public_key,
        peer_guid: d.peer_guid,
        peer_id: d.peer_id,
        peer_public_key: d.peer_public_key,
        delivery_revision: d.delivery_revision,
        password_epoch: d.password_epoch,
        access_generation: d.access_generation,
        lease_expires_at: d.lease_expires_at,
        password_deadline: d.password_deadline,
        activated: d.activated || record.password_v2_pinned,
        managed_enabled,
    }))
}

fn request(
    record: &Record,
    applied_revision: &str,
    host: &Host,
    status: &str,
) -> ResultType<(Signed, Delivery)> {
    let previous = Delivery::stored(record)?;
    let key = store::identity(false)?;
    ensure!(
        record.device_public_key == STANDARD.encode(key.public_key().0),
        "device policy key changed; re-enroll locally"
    );
    let authority = Authority::new(&record.authority)?;
    let (nonce, challenge) = authority.challenge(
        &record.device_guid,
        "password_v2",
        Some(&record.enrollment_id),
    )?;
    let proof = Proof {
        schema_version: 1,
        operation: "password_v2",
        platform: std::env::consts::OS,
        authority: &record.authority,
        device_guid: &record.device_guid,
        enrollment_id: Some(&record.enrollment_id),
        applied_revision: Some(applied_revision),
        nonce: &nonce,
        public_key: &record.device_public_key,
        catalog_sha256: catalog_sha256(),
        status,
        ticket_sha256: None,
        effective_sources: None,
    }
    .sign_password_v2(
        &key,
        json!({
            "peer_id":host.peer_id, "peer_public_key":host.peer_public_key,
            "delivery_revision":previous.as_ref().map_or("0", |d| d.delivery_revision.as_str()),
            "password_epoch":previous.as_ref().map_or(0, |d| d.password_epoch)
        }),
    )?;
    let signed: Signed = authority.post_version(
        "v2",
        "device-password",
        &json!({"payload":proof.payload,"signature":proof.signature,"challenge":challenge}),
    )?;
    let d = Delivery::accept(record, &signed, &nonce, host, previous)?;
    Ok((signed, d))
}

fn persist(
    expected: &[u8],
    record: &mut Record,
    signed: Signed,
    d: &Delivery,
    action: &str,
) -> ResultType<Vec<u8>> {
    if d.activated {
        record.password_v2_pinned = true;
        record.device_password = None;
        record.fleet_password = None;
    }
    if d.local_blocked || action == "unblock" {
        record.device_password_disabled = d.local_blocked;
    }
    record.password_v2 = Some(signed);
    let applied = serde_json::to_vec(record)?;
    store::replace(Some(expected), Some(&applied))?;
    Ok(applied)
}

// A legacy parser can only lead back to the original, independently authorized v1 flow.
fn legacy_only(record: &Record) -> bool {
    !record.device_password_disabled && !record.password_v2_pinned && record.password_v2.is_none()
}

pub(super) fn sync(
    expected: &[u8],
    record: &mut Record,
    revision: &str,
    host: &Host,
    unblock: bool,
) -> ResultType<Option<Vec<u8>>> {
    let action = if record.device_password_disabled {
        "block"
    } else {
        "sync"
    };
    let (signed, mut d) = match request(record, revision, host, action) {
        Err(error) if error.is::<UnsupportedPasswordChallenge>() && legacy_only(record) => {
            return Ok(Some(expected.to_vec()));
        }
        result => result?,
    };
    let mut applied = persist(expected, record, signed, &d, action)?;
    ensure!(action != "block" || d.local_blocked, "block not confirmed");
    if unblock && d.local_blocked {
        let (signed, next) = request(record, revision, host, "unblock")?;
        applied = persist(&applied, record, signed, &next, "unblock")?;
        ensure!(!next.local_blocked, "block changed, retry the command");
        d = next;
    }
    if !d.activated {
        return Ok(Some(applied));
    }
    if d.enabled && !record.device_password_disabled {
        ensure!(
            d.bound_to(&Host::active()?),
            "desktop host identity changed"
        );
        let (signed, response) = request(record, revision, host, "ack")?;
        if response.delivery_revision != d.delivery_revision {
            // A rotation or disable won the race. Store it now and retry ACK on the next poll.
            persist(&applied, record, signed, &response, "ack")?;
        }
    }
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn signed_rotation_replaces_the_password_and_rejects_stale_delivery() {
        hbb_common::sodiumoxide::init().unwrap();
        let (pin, signer) = sign::gen_keypair();
        let (public, key) = sign::gen_keypair();
        let host = Host {
            peer_id: "7654321".into(),
            peer_public_key: STANDARD.encode(public.0),
        };
        let mut record: Record = serde_json::from_value(json!({
            "local_enrollment":"local", "authority":"https://policy.example",
            "device_guid":"device", "enrollment_id":"enrolled", "last_sync":1,
            "public_key":STANDARD.encode(pin.0), "device_public_key":"machine-key",
            "snapshot":{"payload":"", "signature":""}
        }))
        .unwrap();
        let sign_reply = |claims: &serde_json::Value| {
            let payload = serde_json::to_vec(claims).unwrap();
            let message = [b"TcDesk/policy/v2/device-password\0".as_slice(), &payload].concat();
            Signed {
                payload: STANDARD.encode(payload),
                signature: STANDARD.encode(sign::sign_detached(&message, &signer).to_bytes()),
            }
        };
        let seal = |password: &[u8]| {
            STANDARD.encode(sealedbox::seal(
                password,
                &sign::to_curve25519_pk(&public).unwrap(),
            ))
        };
        let nonce = URL_SAFE_NO_PAD.encode([1; 32]);
        let mut claims = json!({
            "schema_version":2, "authority":record.authority, "device_guid":"device",
            "enrollment_id":"enrolled", "nonce":nonce, "peer_guid":Uuid::new_v4().to_string(),
            "peer_id":host.peer_id, "peer_public_key":host.peer_public_key, "activated":false,
            "enabled":false, "local_blocked":false, "delivery_revision":"0", "password_epoch":0,
            "access_generation":0, "issued_at":0, "password_deadline":0, "lease_expires_at":0,
            "sealed_password":null
        });
        let unactivated = sign_reply(&claims);
        assert!(legacy_only(&record));
        record.device_password_disabled = true;
        assert!(!legacy_only(&record));
        record.device_password_disabled = false;
        record.password_v2 = Some(unactivated.clone());
        assert!(!legacy_only(&record));
        record.password_v2 = None;
        let initial = Delivery::accept(&record, &unactivated, &nonce, &host, None).unwrap();
        claims["activated"] = json!(true);
        claims["enabled"] = json!(true);
        claims["delivery_revision"] = json!("1");
        claims["password_epoch"] = json!(1);
        claims["issued_at"] = json!(100);
        claims["password_deadline"] = json!(3700);
        claims["lease_expires_at"] = json!(9000);
        claims["sealed_password"] = json!(seal(&[b'a'; 24]));
        let first = sign_reply(&claims);
        let active = Delivery::accept(&record, &first, &nonce, &host, Some(initial)).unwrap();
        record.password_v2 = Some(first.clone());
        record.password_v2_pinned = true;
        assert_eq!(super::super::status(&record, Disposition::Active), "active");
        let password = active
            .matched_password(&key, |s| s.as_bytes() == [b'a'; 24])
            .unwrap();
        assert_eq!((password.epoch, password.access_generation), (1, 0));

        let retry_nonce = URL_SAFE_NO_PAD.encode([2; 32]);
        claims["nonce"] = json!(retry_nonce);
        let retry = sign_reply(&claims);
        assert!(Delivery::accept(&record, &retry, &nonce, &host, None).is_err());
        Delivery::accept(&record, &retry, &retry_nonce, &host, Some(active)).unwrap();
        claims["sealed_password"] = json!(seal(&[b'b'; 24]));
        let next = |claims: &serde_json::Value| {
            let previous = Delivery::verify(&record, &first).unwrap();
            Delivery::accept(
                &record,
                &sign_reply(claims),
                &retry_nonce,
                &host,
                Some(previous),
            )
        };
        assert!(next(&claims).is_err());
        claims["delivery_revision"] = json!("2");
        claims["password_epoch"] = json!(2);
        let rotated = next(&claims).unwrap();
        assert!(rotated
            .matched_password(&key, |s| s.as_bytes() == [b'a'; 24])
            .is_none());
        assert_eq!(
            rotated
                .matched_password(&key, |s| s.as_bytes() == [b'b'; 24])
                .map(|p| p.epoch),
            Some(2)
        );
        assert!(Delivery::accept(&record, &first, &nonce, &host, Some(rotated)).is_err());

        claims["enabled"] = json!(false);
        claims["delivery_revision"] = json!("3");
        claims["access_generation"] = json!(1);
        claims["issued_at"] = json!(0);
        claims["password_deadline"] = json!(0);
        claims["lease_expires_at"] = json!(0);
        claims["sealed_password"] = json!(null);
        let denied = next(&claims).unwrap();
        assert!(denied.matched_password(&key, |_| true).is_none());
        assert!(Delivery::accept(&record, &first, &nonce, &host, Some(denied)).is_err());
        assert!(!legacy_only(&record));
        assert!(Delivery::accept(&record, &unactivated, &nonce, &host, None).is_err());
    }
}
