use super::{now, Context, ManagedHost, Signed};
use crate::{
    managed_policy::delivery::device_password::signing_key,
    remembered::{payload_hash, public_key, random_nonce, sign, verify, CLOCK_SKEW_SECS},
};
use hbb_common::{
    anyhow::{anyhow, ensure, Context as _},
    base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine},
    config::Config,
    tokio::time::Instant,
    ResultType,
};
use serde_derive::Deserialize;
use serde_json::json;
use std::time::Duration;
use uuid::Uuid;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Decision {
    operation: String,
    authority: String,
    enrollment_id: String,
    peer_guid: String,
    request_hash: String,
    pub(super) nonce: String,
    session_id: Option<String>,
    mode: Option<String>,
    scope: Option<String>,
    source: Option<String>,
    password_epoch: Option<i64>,
    access_generation: Option<i64>,
    reset_generation: i64,
    personal_generation: i64,
    pub(super) management_id: Option<String>,
    pub(super) issued_at: i64,
    pub(super) expires_at: i64,
    renew_until: i64,
}

pub(super) struct Permit {
    pub(super) decision: Decision,
    pub(super) signed: Signed,
    request_start: Instant,
    request_wall: i64,
}

impl Permit {
    // Wall time counts suspend. Monotonic time keeps rollback from extending the permit.
    pub(super) fn authority_time(&self, wall: i64) -> Option<i64> {
        let elapsed = i64::try_from(self.request_start.elapsed().as_secs()).ok()?;
        self.decision
            .issued_at
            .checked_add(elapsed.max(wall.checked_sub(self.request_wall)?))
    }

    fn deadline(&self, until: i64, wall: i64, max: i64) -> Option<Instant> {
        let lifetime = until.checked_sub(self.decision.issued_at)?;
        if !(1..=max).contains(&lifetime) {
            return None;
        }
        let limit = self
            .request_start
            .checked_add(Duration::from_secs(lifetime as u64))?;
        let current = Instant::now();
        let remaining = until.checked_sub(self.authority_time(wall)?)?;
        if remaining <= 0 || limit <= current {
            return None;
        }
        let local = current.checked_add(Duration::from_secs(remaining as u64))?;
        Some(limit.min(local))
    }

    pub(super) fn unexpired(&self, wall: i64) -> bool {
        self.deadline(self.decision.expires_at, wall, 30).is_some()
    }

    pub(super) fn renewal_deadline(&self, wall: i64) -> Option<Instant> {
        self.deadline(self.decision.renew_until, wall, 300)
    }

    fn valid_at(&self, wall: i64) -> bool {
        let d = &self.decision;
        d.issued_at.abs_diff(wall) <= CLOCK_SKEW_SECS as u64
            && self.unexpired(wall)
            && if matches!(d.operation.as_str(), "admit" | "renew") {
                self.renewal_deadline(wall).is_some()
            } else {
                d.renew_until <= d.issued_at.saturating_add(300)
            }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Denial {
    authority: String,
    request_hash: String,
    issued_at: i64,
}

#[derive(Debug)]
pub(super) struct Outage;

impl std::fmt::Display for Outage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Authorization service unavailable")
    }
}

impl std::error::Error for Outage {}

pub(super) fn signed<T: serde::Serialize>(
    host: &ManagedHost,
    domain: &[u8],
    claims: &T,
) -> ResultType<Signed> {
    let key = signing_key().context("Host identity unavailable")?;
    ensure!(
        key.public_key() == public_key(&host.peer_public_key)?
            && Config::get_id_or(String::new()) == host.peer_id,
        "Host identity changed"
    );
    sign(domain, claims, &key)
}

pub(super) async fn request(
    host: &ManagedHost,
    operation: &str,
    session: Option<&Context>,
    generations: super::store::Generations,
    previous: Option<&Permit>,
    receipt: Option<&Signed>,
) -> ResultType<Permit> {
    let renewal = operation == "renew";
    let proof = session
        .filter(|_| !renewal)
        .and_then(|s| s.request.as_ref());
    let management_id = session
        .filter(|s| !renewal || s.saved)
        .and_then(|s| s.management_id.as_deref());
    let epoch = session.filter(|_| !renewal).and_then(|s| s.epoch);
    let access_generation = session.map(|s| s.access_generation);
    let request_start = Instant::now();
    let request_wall = now()?;
    let body = json!({
        "operation":operation,
        "authority":host.authority,
        "enrollment_id":host.enrollment_id,
        "peer_guid":host.peer_guid,
        "peer_id":host.peer_id,
        "nonce":random_nonce()?,
        "issued_at":request_wall,
        "challenge":session.map(|s| &s.challenge),
        "session_id":session.map(|s| &s.session_id),
        "mode":session.map(|s| &s.mode),
        "scope":session.map(|s| &s.scope),
        "source":session.map(|s| &s.source),
        "password_epoch":epoch,
        "access_generation":access_generation,
        "reset_generation":generations.reset,
        "personal_generation":generations.personal,
        "management_id":management_id,
        "proof":proof.map(|r| &r.proof),
        "account_grant":proof.and_then(|r| r.account_grant.as_ref()),
        "decision":previous.map(|p| &p.signed),
        "receipt":receipt,
    });
    let signed_body = signed(host, b"TcDesk/remember/v2/host\0", &body)?;
    let hash = payload_hash(&signed_body)?;
    let key = public_key(&host.public_key)?;
    let url = url::Url::parse(&host.authority)?;
    ensure!(
        url.scheme() == "https" && url.origin().ascii_serialization() == host.authority,
        "Invalid host authority"
    );
    let client = reqwest::Client::builder()
        .https_only(true)
        .redirect(reqwest::redirect::Policy::none())
        .no_proxy()
        .timeout(Duration::from_secs(8))
        .build()?;
    let mut response = client
        .post(url.join("/api/policy/v2/remembered/host")?)
        .json(&signed_body)
        .send()
        .await
        .map_err(|_| Outage)?;
    let status = response.status();
    if status.is_server_error() {
        return Err(Outage.into());
    }
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(|_| {
        if status.is_success() {
            anyhow!(Outage)
        } else {
            anyhow!("Authorization failed")
        }
    })? {
        ensure!(
            bytes.len() + chunk.len() <= 32768,
            "Oversized host decision"
        );
        bytes.extend_from_slice(&chunk);
    }
    let signed = serde_json::from_slice(&bytes)?;
    let time = now()?;
    if status == reqwest::StatusCode::FORBIDDEN {
        let denial: Denial = verify(b"TcDesk/remember/v2/denial\0", &signed, &key)?;
        ensure!(
            denial.authority == host.authority
                && denial.request_hash == hash
                && denial.issued_at.abs_diff(time) <= CLOCK_SKEW_SECS as u64,
            "Invalid denial"
        );
        return Err(anyhow!("Authorization denied"));
    }
    ensure!(status.is_success(), "Authorization failed");
    let permit = Permit {
        decision: verify(b"TcDesk/remember/v2/decision\0", &signed, &key)?,
        signed,
        request_start,
        request_wall,
    };
    let d = &permit.decision;
    // The authority may already have staged a new delivery with different deadlines.
    let password_only = matches!(operation, "check" | "admit")
        && host.managed_enabled
        && host.password_epoch > 0
        && epoch == Some(host.password_epoch)
        && access_generation == Some(host.access_generation)
        && session.is_some_and(|s| {
            s.source == "managed"
                && !s.saved
                && s.attempt.is_none()
                && s.request.is_none()
                && s.management_id.is_none()
        });
    let assigns_id = operation == "check"
        && session.is_some_and(|s| {
            !s.saved
                && s.attempt
                    .as_ref()
                    .is_some_and(|a| a.destination == "account")
        });
    ensure!(
        d.operation == operation
            && d.authority == host.authority
            && d.enrollment_id == host.enrollment_id
            && d.peer_guid == host.peer_guid
            && d.request_hash == hash
            && URL_SAFE_NO_PAD.decode(&d.nonce)?.len() == 32
            && d.session_id.as_ref() == session.map(|s| &s.session_id)
            && d.mode.as_ref() == session.map(|s| &s.mode)
            && d.scope.as_ref() == session.map(|s| &s.scope)
            && d.source.as_ref() == session.map(|s| &s.source)
            && d.password_epoch == epoch
            && d.access_generation == access_generation
            && d.reset_generation == generations.reset
            && d.personal_generation == generations.personal
            && (if assigns_id {
                d.management_id
                    .as_ref()
                    .is_some_and(|id| Uuid::parse_str(id).is_ok_and(|u| u.to_string() == *id))
            } else {
                d.management_id.as_deref() == management_id
            })
            && permit.valid_at(time)
            && (password_only
                || ((d.source.as_deref() != Some("managed")
                    || d.expires_at <= host.lease_expires_at)
                    && (epoch.is_none() || d.expires_at <= host.password_deadline))),
        "Invalid authorization decision"
    );
    Ok(permit)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn permit(
        operation: &str,
        start: Instant,
        request_wall: i64,
        expires_at: i64,
        renew_until: i64,
    ) -> Permit {
        Permit {
            decision: serde_json::from_value(json!({
                "operation": operation, "authority": "https://policy.example",
                "enrollment_id": "host", "peer_guid": "peer", "request_hash": "hash",
                "nonce": "nonce", "reset_generation": 1, "personal_generation": 1,
                "issued_at": 1000, "expires_at": expires_at, "renew_until": renew_until,
            }))
            .unwrap(),
            signed: Signed {
                payload: String::new(),
                signature: String::new(),
            },
            request_start: start,
            request_wall,
        }
    }

    #[test]
    fn decision_allows_bounded_clock_skew_without_extending_expiry() {
        let start = Instant::now();
        for wall in [400, 1600] {
            let check = permit("check", start - Duration::from_secs(2), wall, 1030, 0);
            assert!(check.valid_at(wall + 2));
            assert!(!check.unexpired(wall + 30));
            let short = permit("check", start - Duration::from_secs(2), wall, 1002, 0);
            assert!(!short.valid_at(wall - 1));
        }
        for wall in [370, 1630] {
            assert!(permit("check", start, wall, 1030, 0).valid_at(wall));
        }
        for wall in [369, 1631] {
            assert!(!permit("check", start, wall, 1030, 0).valid_at(wall));
        }
        for expires_at in [999, 1000, 1031, i64::MIN] {
            assert!(!permit("check", start, 1000, expires_at, 0).valid_at(1000));
        }
    }

    #[test]
    fn renewal_uses_the_earlier_wall_or_signed_deadline() {
        let start = Instant::now();
        for operation in ["admit", "renew"] {
            for wall in [400, 1600] {
                let admit = permit(operation, start, wall, 1030, 1300);
                assert!(admit.valid_at(wall));
                assert_eq!(
                    admit.renewal_deadline(wall - 1),
                    Some(start + Duration::from_secs(300))
                );
                let local = admit.renewal_deadline(wall + 20).unwrap();
                assert!(local >= start + Duration::from_secs(280));
                assert!(local <= Instant::now() + Duration::from_secs(280));
                assert!(admit.renewal_deadline(wall + 300).is_none());
            }
            for until in [999, 1000, 1301, i64::MIN] {
                assert!(!permit(operation, start, 1000, 1030, until).valid_at(1000));
            }
            assert!(!permit(operation, start, 1000, 1030, 1010).valid_at(1010));
            let delayed = start - Duration::from_secs(2);
            assert!(!permit(operation, delayed, 1000, 1030, 1002).valid_at(999));
        }
        assert!(!permit("check", start, 1000, 1030, 1301).valid_at(1000));
    }
}
