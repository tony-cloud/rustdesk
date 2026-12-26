use super::{
    mode_scope, payload_hash, plausible_grant_expiry, public_key, random_nonce, verify,
    Advertisement, Attempt, Grant, Receipt, Request, Signed, Success, CLOCK_SKEW_SECS,
};
use crate::managed_policy::delivery::device_password::{
    current_v2, signing_key, ManagedHost, PasswordVersion,
};
use base::message_proto::{LoginRequest, LoginResponse};
use hbb_common::{
    anyhow::{anyhow, ensure, Context as _},
    base64::{engine::general_purpose::STANDARD, Engine},
    config::Config,
    password_security::{self as password, ApproveMode},
    tokio::{
        self,
        sync::Notify,
        task::JoinHandle,
        time::{self, Duration, Instant},
    },
    ResultType,
};
use std::time::{SystemTime, UNIX_EPOCH};
use uuid::Uuid;

mod rpc;
pub(crate) mod store;

static CLEARED: Notify = Notify::const_new();

fn now() -> ResultType<i64> {
    Ok(SystemTime::now()
        .duration_since(UNIX_EPOCH)?
        .as_secs()
        .try_into()?)
}

fn offer(host: Option<&ManagedHost>, nonce: String) -> ResultType<Advertisement> {
    let key = signing_key().context("Host identity unavailable")?;
    let peer_id = Config::get_id_or(String::new());
    let peer_public_key = STANDARD.encode(key.public_key().0);
    if let Some(h) = host {
        ensure!(
            h.peer_id == peer_id && h.peer_public_key == peer_public_key,
            "Host changed"
        );
    }
    Ok(Advertisement {
        nonce,
        peer_id,
        peer_public_key,
        authority: host.map(|h| h.authority.clone()),
        enrollment_id: host.map(|h| h.enrollment_id.clone()),
        peer_guid: host.map(|h| h.peer_guid.clone()),
    })
}

pub(crate) async fn challenge() -> ResultType<String> {
    tokio::task::spawn_blocking(|| offer(current_v2()?.as_ref(), random_nonce()?)?.encode()).await?
}

fn password_retry_offer(mut offer: Advertisement) -> ResultType<Advertisement> {
    // The authority can consume the challenge before it rejects an optional save.
    offer.nonce = random_nonce()?;
    Ok(offer)
}

async fn reconcile(host: &ManagedHost, gens: store::Generations) -> ResultType<()> {
    rpc::request(host, "reset", None, gens, None, None).await?;
    tokio::task::spawn_blocking(move || store::synced(gens)).await?
}

pub(crate) async fn clear() -> ResultType<bool> {
    let gens = tokio::task::spawn_blocking(store::clear).await??;
    CLEARED.notify_waiters();
    match tokio::task::spawn_blocking(current_v2).await? {
        Ok(Some(host)) => Ok(reconcile(&host, gens).await.is_ok()),
        Ok(None) => Ok(true),
        Err(_) => Ok(false),
    }
}

struct Context {
    challenge: String,
    session_id: String,
    mode: String,
    scope: String,
    source: String,
    saved: bool,
    epoch: Option<i64>,
    access_generation: i64,
    management_id: Option<String>,
    request: Option<Request>,
    attempt: Option<Attempt>,
}

impl Context {
    fn validate_managed(
        &self,
        host: &ManagedHost,
        renewal: bool,
        permit: Option<&rpc::Permit>,
    ) -> ResultType<()> {
        ensure!(
            host.managed_enabled && host.access_generation == self.access_generation,
            "Managed access revoked"
        );
        if self.saved {
            let wall = now()?;
            let (time, skew) = match permit {
                Some(p) => (p.authority_time(wall).context("Invalid permit time")?, 0),
                None => (wall, CLOCK_SKEW_SECS),
            };
            ensure!(host.lease_possible_at(time, skew), "Managed lease expired");
        } else if !renewal {
            ensure!(
                self.epoch == Some(host.password_epoch),
                "Managed password changed"
            );
        }
        Ok(())
    }
}

struct Pending {
    ctx: Context,
    host: Option<ManagedHost>,
    offer: Advertisement,
    generations: store::Generations,
    token: Option<store::Token>,
    user_guid: Option<String>,
    permit: Option<rpc::Permit>,
}

impl Pending {
    async fn preflight(ctx: Context, gens: Option<store::Generations>) -> ResultType<Self> {
        let mut pending = tokio::task::spawn_blocking(move || Self::prepare(ctx, gens)).await??;
        if pending.ctx.saved || pending.ctx.attempt.is_some() {
            pending.authorize("check").await?;
        }
        Ok(pending)
    }

    fn prepare(mut ctx: Context, expected: Option<store::Generations>) -> ResultType<Self> {
        let host = current_v2()?;
        let ad = Advertisement::parse(&ctx.challenge)?;
        ensure!(
            offer(host.as_ref(), ad.nonce.clone())? == ad,
            "Host identity changed"
        );
        if ctx.epoch.is_some() && ctx.attempt.is_some() {
            let h = host.as_ref().context("Missing host policy")?;
            if expected.is_none()
                || !now().is_ok_and(|t| {
                    h.lease_possible_at(t, CLOCK_SKEW_SECS)
                        && h.password_deadline > t.saturating_sub(CLOCK_SKEW_SECS)
                })
            {
                ctx.request = None;
                ctx.attempt = None;
            }
        }
        let generations = if ctx.attempt.is_some() {
            let generations = store::snapshot()?;
            ensure!(expected == Some(generations), "Remembered access changed");
            generations
        } else {
            store::Generations::default()
        };
        let mut token = None;
        let mut user_guid = None;
        if let (Some(request), Some(attempt)) = (&mut ctx.request, &ctx.attempt) {
            if let Some(signed) = &request.account_grant {
                let h = host
                    .as_ref()
                    .context("Account access requires enrollment")?;
                let grant: Grant = verify(
                    b"TcDesk/remember/v2/grant\0",
                    signed,
                    &public_key(&h.public_key)?,
                )?;
                ensure!(
                    grant.authority == h.authority
                        && grant.attempt_hash == payload_hash(&request.proof.attempt)?
                        && plausible_grant_expiry(grant.expires_at, now()?)
                        && grant.management_id.is_some() == ctx.saved
                        && grant.source.is_some() == ctx.saved,
                    "Account grant invalid"
                );
                if let Some(source) = grant.source {
                    ctx.source = source;
                }
                user_guid = Some(grant.user_guid);
                ctx.management_id = grant.management_id;
            } else if ctx.saved {
                let local = store::verify(
                    &ad,
                    attempt,
                    generations,
                    &request.handle.take().context("Missing handle")?,
                )?;
                ctx.source = local.source.clone();
                ctx.management_id = Some(local.management_id.clone());
                token = Some(local);
            } else {
                ctx.management_id = Some(Uuid::new_v4().to_string());
            }
        }
        if ctx.epoch.is_none() {
            ctx.access_generation = host.as_ref().map_or(0, |h| h.access_generation);
        }
        if let Some(token) = &token {
            ensure!(
                ctx.source != "managed" || token.access_generation == ctx.access_generation,
                "Managed access revoked"
            );
        }
        let mut pending = Self {
            ctx,
            host,
            offer: ad,
            generations,
            token,
            user_guid,
            permit: None,
        };
        pending.validate(false)?;
        Ok(pending)
    }

    fn validate(&mut self, renewal: bool) -> ResultType<()> {
        let ctx = &self.ctx;
        let host = current_v2()?;
        ensure!(
            self.offer == offer(host.as_ref(), self.offer.nonce.clone())?
                && self.host.as_ref().map(|h| &h.public_key)
                    == host.as_ref().map(|h| &h.public_key),
            "Host authorization changed"
        );
        ensure!(
            password::permanent_enabled() && password::approve_mode() != ApproveMode::Click,
            "Password access is disabled"
        );
        match ctx.source.as_str() {
            "personal" => ensure!(
                Config::has_permanent_password(),
                "Personal password removed"
            ),
            "managed" => ctx.validate_managed(
                host.as_ref().context("Missing host policy")?,
                renewal,
                self.permit.as_ref(),
            )?,
            _ => return Err(anyhow!("Invalid password source")),
        }
        if ctx.saved || (!renewal && ctx.attempt.is_some()) {
            let current = store::snapshot()?;
            ensure!(
                current.reset == self.generations.reset
                    && (ctx.source == "managed" || current.personal == self.generations.personal),
                "Remembered access changed"
            );
            if let Some(token) = &self.token {
                store::revalidate(self.generations, token)?;
            }
        }
        self.host = host;
        Ok(())
    }

    async fn authorize(&mut self, operation: &str) -> ResultType<()> {
        if let Some(host) = &self.host {
            if operation == "check"
                && self.ctx.attempt.is_some()
                && tokio::task::spawn_blocking(store::pending_sync).await??
            {
                reconcile(host, self.generations).await?;
            }
            if operation == "admit" {
                ensure!(
                    self.permit
                        .as_ref()
                        .context("Missing check")?
                        .unexpired(now()?),
                    "Authorization check expired"
                );
            }
            let permit = rpc::request(
                host,
                operation,
                Some(&self.ctx),
                self.generations,
                self.permit.as_ref(),
                None,
            )
            .await?;
            self.ctx
                .management_id
                .clone_from(&permit.decision.management_id);
            self.permit = Some(permit);
        }
        Ok(())
    }

    async fn checked(mut self, renewal: bool) -> ResultType<Self> {
        tokio::task::spawn_blocking(move || {
            self.validate(renewal)?;
            Ok(self)
        })
        .await?
    }

    fn password_retry(&self) -> ResultType<Option<Self>> {
        let ctx = &self.ctx;
        if ctx.saved || ctx.epoch.is_none() || ctx.attempt.is_none() {
            return Ok(None);
        }
        let offer = password_retry_offer(self.offer.clone())?;
        Ok(Some(Self {
            ctx: Context {
                challenge: offer.encode()?,
                session_id: ctx.session_id.clone(),
                mode: ctx.mode.clone(),
                scope: ctx.scope.clone(),
                source: ctx.source.clone(),
                saved: false,
                epoch: ctx.epoch,
                access_generation: ctx.access_generation,
                management_id: None,
                request: None,
                attempt: None,
            },
            host: self.host.clone(),
            offer,
            generations: store::Generations::default(),
            token: None,
            user_guid: None,
            permit: None,
        }))
    }

    async fn finish(self) -> ResultType<Self> {
        let mut pending = self.checked(false).await?;
        if !pending.ctx.saved
            && pending.ctx.epoch.is_some()
            && pending.ctx.attempt.is_none()
            && pending.permit.is_none()
        {
            return Ok(pending);
        }
        pending.authorize("admit").await?;
        pending.checked(false).await
    }

    fn receipt(&self, host: &ManagedHost, id: &str) -> ResultType<Signed> {
        let permit = self.permit.as_ref().context("Missing authorization")?;
        let decision = &permit.decision;
        ensure!(permit.unexpired(now()?), "Authorization expired");
        let ctx = &self.ctx;
        let claims = Receipt {
            authority: host.authority.clone(),
            enrollment_id: host.enrollment_id.clone(),
            peer_guid: host.peer_guid.clone(),
            session_id: ctx.session_id.clone(),
            challenge: ctx.challenge.clone(),
            mode: ctx.mode.clone(),
            scope: ctx.scope.clone(),
            source: ctx.source.clone(),
            password_epoch: ctx.epoch,
            access_generation: ctx.access_generation,
            reset_generation: self.generations.reset,
            personal_generation: self.generations.personal,
            management_id: id.to_owned(),
            attempt_hash: payload_hash(
                &ctx.request.as_ref().context("Missing proof")?.proof.attempt,
            )?,
            decision_nonce: decision.nonce.clone(),
            user_guid: self.user_guid.clone(),
            issued_at: decision.issued_at,
            expires_at: decision.expires_at,
        };
        rpc::signed(host, b"TcDesk/remember/v2/receipt\0", &claims)
    }

    async fn issue(&self) -> ResultType<Success> {
        let ctx = &self.ctx;
        let attempt = ctx.attempt.as_ref().context("Missing remember request")?;
        let id = ctx
            .management_id
            .as_ref()
            .context("Missing management ID")?;
        let mut result = Success {
            destination: attempt.destination.clone(),
            management_id: Some(id.clone()),
            handle: None,
            receipt: None,
            error: None,
        };
        if ctx.saved {
            return Ok(result);
        }
        let receipt = self
            .host
            .as_ref()
            .map(|h| self.receipt(h, id))
            .transpose()?;
        if attempt.destination == "account" {
            result.receipt = Some(receipt.context("Missing account receipt")?);
            return Ok(result);
        }
        let handle = random_nonce()?;
        let (ad, attempt, gens, source, generation, management_id, value) = (
            self.offer.clone(),
            attempt.clone(),
            self.generations,
            ctx.source.clone(),
            ctx.access_generation,
            id.clone(),
            handle.clone(),
        );
        tokio::task::spawn_blocking(move || {
            store::issue(
                &ad,
                &attempt,
                gens,
                &source,
                generation,
                &management_id,
                &value,
            )
        })
        .await??;
        if let Some(host) = &self.host {
            if let Err(err) = rpc::request(
                host,
                "register",
                Some(ctx),
                gens,
                self.permit.as_ref(),
                receipt.as_ref(),
            )
            .await
            {
                let id = id.clone();
                tokio::task::spawn_blocking(move || store::invalidate(&id)).await??;
                return Err(err);
            }
        }
        result.handle = Some(handle);
        Ok(result)
    }

    async fn monitor(mut self) -> ResultType<()> {
        // Transport recovery reuses this session and cannot extend its deadline.
        self.ctx.request = None;
        self.ctx.attempt = None;
        let mut next = Instant::now() + Duration::from_secs(60);
        let mut deadline = self.deadline()?;
        loop {
            time::sleep(Duration::from_secs(1)).await;
            self = self.checked(true).await?;
            if let Some(permit) = &self.permit {
                ensure!(
                    permit.renewal_deadline(now()?).is_some(),
                    "Authorization expired"
                );
            }
            if let Some(limit) = deadline {
                ensure!(Instant::now() < limit, "Authorization expired");
                if Instant::now() < next {
                    continue;
                }
                next = Instant::now() + Duration::from_secs(60);
                match time::timeout_at(limit, self.authorize("renew")).await? {
                    Ok(()) => deadline = self.deadline()?,
                    Err(error) if error.is::<rpc::Outage>() => {}
                    Err(error) => return Err(error),
                }
            }
        }
    }

    fn deadline(&self) -> ResultType<Option<Instant>> {
        let Some(permit) = &self.permit else {
            return Ok(None);
        };
        let deadline = permit
            .renewal_deadline(now()?)
            .context("Invalid renewal deadline")?;
        Ok(Some(deadline))
    }
}

#[derive(Default)]
pub(crate) struct Admission {
    pub(crate) password: Option<PasswordVersion>,
    generations: Option<store::Generations>,
    pending: Option<Box<Pending>>,
    ready: Option<Box<Pending>>,
    response: Option<Success>,
    monitor: Option<JoinHandle<ResultType<()>>>,
}

impl Drop for Admission {
    fn drop(&mut self) {
        if let Some(task) = self.monitor.take() {
            task.abort();
        }
    }
}

impl Admission {
    pub(crate) async fn start(&mut self, login: &LoginRequest, secured: bool) -> ResultType<()> {
        *self = Self::default();
        if login.remember_v2.is_empty() {
            return Ok(());
        }
        ensure!(secured, "Secure connection required");
        self.generations = tokio::task::spawn_blocking(store::snapshot).await?.ok();
        Ok(())
    }

    pub(crate) fn active(&self) -> bool {
        self.pending.is_some() || self.ready.is_some() || self.monitor.is_some()
    }

    pub(crate) async fn revoked(&mut self) {
        match &mut self.monitor {
            Some(task) => {
                if !matches!(task.await, Ok(Ok(()))) {
                    hbb_common::log::trace!("Session authorization ended");
                }
            }
            None => std::future::pending().await,
        }
    }

    pub(crate) async fn begin(
        &mut self,
        login: &LoginRequest,
        challenge: &str,
        personal: bool,
        secured: bool,
    ) -> ResultType<()> {
        let saved = login.password.is_empty();
        let password = self.password.filter(|_| !saved);
        let epoch = password.map(|p| p.epoch);
        let password_context = || {
            let (mode, scope) = mode_scope(login);
            Context {
                challenge: challenge.to_owned(),
                session_id: login.session_id.to_string(),
                mode,
                scope,
                source: if epoch.is_some() {
                    "managed"
                } else {
                    "personal"
                }
                .into(),
                saved,
                epoch,
                access_generation: password.map_or(0, |p| p.access_generation),
                management_id: None,
                request: None,
                attempt: None,
            }
        };
        let mut ctx = password_context();
        if !login.remember_v2.is_empty() {
            ensure!(secured, "Secure connection required");
            let request = Request::parse(&login.remember_v2)?;
            let attempt = request.verify(login, challenge)?;
            self.response = Some(Success {
                destination: attempt.destination.clone(),
                management_id: None,
                handle: None,
                receipt: None,
                error: Some("The connection could not be remembered.".into()),
            });
            ctx.attempt = Some(attempt);
            ctx.request = Some(request);
        }
        if !saved && epoch.is_none() && (!personal || ctx.request.is_none()) {
            return Ok(());
        }
        ensure!(
            secured && (!saved || ctx.attempt.is_some()),
            "Authorization unavailable"
        );
        let generations = self.generations;
        self.pending = match Pending::preflight(ctx, generations).await {
            Ok(pending) => Some(Box::new(pending)),
            Err(_) if !saved && epoch.is_none() => None,
            Err(err) if !saved && !login.remember_v2.is_empty() => {
                let mut ctx = password_context();
                ctx.challenge = password_retry_offer(Advertisement::parse(challenge)?)?.encode()?;
                let mut retry = Pending::preflight(ctx, None).await?;
                // A denial needs an independent online decision. Only an outage allows local use.
                if !err.is::<rpc::Outage>() {
                    retry.authorize("check").await?;
                }
                Some(Box::new(retry))
            }
            Err(err) => return Err(err),
        };
        Ok(())
    }

    pub(crate) async fn admit(&mut self, independent: bool) -> ResultType<()> {
        let Some(pending) = self.pending.take() else {
            return Ok(());
        };
        if independent {
            ensure!(
                !pending.ctx.saved,
                "Saved connection requires fresh authentication"
            );
            return Ok(());
        }
        let required = pending.ctx.saved || pending.ctx.epoch.is_some();
        let result: ResultType<()> = async {
            let retry = pending.password_retry();
            let pending = match pending.finish().await {
                Ok(pending) => pending,
                Err(err) => {
                    let Some(retry) = retry? else {
                        return Err(err);
                    };
                    let mut retry = retry.checked(false).await?;
                    if !err.is::<rpc::Outage>() {
                        retry.authorize("check").await?;
                    }
                    retry.finish().await?
                }
            };
            if let Some(token) = pending.token.clone() {
                let gens = pending.generations;
                tokio::task::spawn_blocking(move || store::touch(gens, &token)).await??;
            }
            self.ready = Some(Box::new(pending));
            Ok(())
        }
        .await;
        if required {
            result
        } else {
            Ok(())
        }
    }

    pub(crate) async fn respond(&mut self, response: &mut LoginResponse) -> ResultType<()> {
        if !response.has_peer_info() {
            return Ok(());
        }
        if let Some(pending) = self.ready.take() {
            let required = pending.ctx.saved || pending.ctx.epoch.is_some();
            if let Some(permit) = pending.permit.as_ref() {
                ensure!(
                    !pending.ctx.saved || permit.unexpired(now()?),
                    "Authorization expired"
                );
            }
            if pending.ctx.attempt.is_some() {
                match pending.issue().await {
                    Ok(result) => self.response = Some(result),
                    Err(err) if pending.ctx.saved => return Err(err),
                    Err(_) => hbb_common::log::trace!("Remembering the connection failed"),
                }
            }
            if required {
                let mut pending = pending;
                let saved = pending.ctx.saved;
                if !saved {
                    // The permit authorized saving. The session proved the installed password.
                    pending.permit = None;
                    pending.ctx.attempt = None;
                    pending.ctx.request = None;
                }
                let pending = pending.checked(saved).await?;
                self.monitor = Some(tokio::spawn(async move {
                    tokio::select! {
                        result = pending.monitor() => result,
                        _ = CLEARED.notified(), if saved => Err(anyhow!("Remembered access cleared")),
                    }
                }));
            }
        }
        if let Some(success) = self.response.take() {
            response.remember_v2 = success.encode()?.into();
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::remembered::ControllerProof;
    use base::message_proto::{HardwareKvmRequest, PeerInfo, ViewCamera};
    use hbb_common::sodiumoxide::crypto::sign;

    fn kvm_save() -> (LoginRequest, String) {
        let nonce = random_nonce().unwrap();
        let (client, registration) = sign::gen_keypair();
        let (proof, key) = sign::gen_keypair();
        let (host, _) = sign::gen_keypair();
        let challenge = Advertisement {
            nonce,
            peer_id: "host".into(),
            peer_public_key: STANDARD.encode(host.0),
            authority: None,
            enrollment_id: None,
            peer_guid: None,
        }
        .encode()
        .unwrap();
        let mut login = LoginRequest::new();
        login.password = vec![1; 32].into();
        login.set_view_camera(ViewCamera {
            hardware_kvm: Some(HardwareKvmRequest::new()).into(),
            ..Default::default()
        });
        let (mode, scope) = mode_scope(&login);
        assert_eq!(mode, "kvm");
        let attempt = Attempt {
            challenge: challenge.clone(),
            client_id: "controller".into(),
            client_public_key: STANDARD.encode(client.0),
            proof_public_key: STANDARD.encode(proof.0),
            session_id: login.session_id.to_string(),
            mode,
            scope,
            action: "remember".into(),
            destination: "client".into(),
            management_id: None,
        };
        login.remember_v2 = Request {
            proof: ControllerProof::new(&attempt, &key, &registration).unwrap(),
            account_grant: None,
            handle: None,
        }
        .encode()
        .unwrap()
        .into();
        (login, challenge)
    }

    #[tokio::test]
    async fn temporary_kvm_login_does_not_issue_a_token() {
        let (login, challenge) = kvm_save();
        let mut admission = Admission::default();
        admission
            .begin(&login, &challenge, false, true)
            .await
            .unwrap();
        let mut response = LoginResponse::new();
        response.set_peer_info(PeerInfo::new());
        admission.respond(&mut response).await.unwrap();
        let success = Success::parse(&response.remember_v2).unwrap();
        assert!(success.error.is_some() && success.handle.is_none() && success.receipt.is_none());
        assert!(response.has_peer_info());
    }

    #[test]
    fn password_retry_changes_only_the_challenge_nonce() {
        let (_, challenge) = kvm_save();
        let mut original = Advertisement::parse(&challenge).unwrap();
        let retry = password_retry_offer(original.clone()).unwrap();
        assert_ne!(retry.nonce, original.nonce);
        original.nonce.clone_from(&retry.nonce);
        assert_eq!(retry.encode().unwrap(), original.encode().unwrap());
    }

    #[tokio::test]
    async fn only_a_password_save_can_retry_without_the_reservation() {
        let (login, challenge) = kvm_save();
        let request = Request::parse(&login.remember_v2).unwrap();
        let attempt = request.verify(&login, &challenge).unwrap();
        let mut pending = Pending {
            ctx: Context {
                challenge: challenge.clone(),
                session_id: attempt.session_id.clone(),
                mode: attempt.mode.clone(),
                scope: attempt.scope.clone(),
                source: "managed".into(),
                saved: false,
                epoch: Some(8),
                access_generation: 3,
                management_id: Some(Uuid::new_v4().to_string()),
                request: Some(request),
                attempt: Some(attempt),
            },
            offer: Advertisement::parse(&challenge).unwrap(),
            host: None,
            generations: store::Generations {
                reset: 2,
                personal: 9,
            },
            token: None,
            user_guid: None,
            permit: None,
        };
        let retry = pending.password_retry().unwrap().unwrap();
        assert_ne!(retry.ctx.challenge, challenge);
        assert_eq!(retry.ctx.epoch, Some(8));
        assert_eq!(retry.ctx.access_generation, 3);
        assert_eq!(retry.ctx.scope, pending.ctx.scope);
        assert!(retry.ctx.management_id.is_none() && retry.ctx.request.is_none());
        assert!(retry.issue().await.is_err());
        assert!(retry.password_retry().unwrap().is_none());
        pending.ctx.saved = true;
        assert!(pending.password_retry().unwrap().is_none());
    }

    #[tokio::test]
    async fn saved_login_rejects_invalid_proof_and_unsecured_links() {
        let mut login = LoginRequest::new();
        login.remember_v2 = b"{}".to_vec().into();
        let mut admission = Admission::default();
        assert!(admission.start(&login, false).await.is_err());
        assert!(admission
            .begin(&login, "legacy", false, true)
            .await
            .is_err());
    }

    #[test]
    fn only_the_installed_password_survives_an_expired_lease() {
        let mut host = ManagedHost {
            authority: "https://policy.example".into(),
            device_guid: "device".into(),
            enrollment_id: "enrollment".into(),
            public_key: "authority-key".into(),
            peer_guid: "peer".into(),
            peer_id: "host".into(),
            peer_public_key: "host-key".into(),
            delivery_revision: "9".into(),
            password_epoch: 8,
            access_generation: 3,
            lease_expires_at: 9000,
            password_deadline: 3700,
            activated: true,
            managed_enabled: true,
        };
        let mut ctx = Context {
            challenge: "challenge".into(),
            session_id: "1".into(),
            mode: "desktop".into(),
            scope: "display".into(),
            source: "managed".into(),
            saved: false,
            epoch: Some(8),
            access_generation: 3,
            management_id: None,
            request: None,
            attempt: None,
        };
        ctx.validate_managed(&host, false, None).unwrap();
        host.password_epoch += 1;
        assert!(ctx.validate_managed(&host, false, None).is_err());
        ctx.validate_managed(&host, true, None).unwrap();
        host.access_generation += 1;
        assert!(ctx.validate_managed(&host, true, None).is_err());
        ctx.access_generation = host.access_generation;
        ctx.saved = true;
        ctx.epoch = None;
        assert!(ctx.validate_managed(&host, false, None).is_err());
        assert!(ctx.validate_managed(&host, true, None).is_err());
        assert!(host.lease_possible_at(9600, CLOCK_SKEW_SECS));
        assert!(!host.lease_possible_at(9000, 0));
        host.lease_expires_at = 9000 + 7 * 86400;
        assert!(host.lease_possible_at(8400, CLOCK_SKEW_SECS));
        assert!(!host.lease_possible_at(8400, 0));
    }
}
