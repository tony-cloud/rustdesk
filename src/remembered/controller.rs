use super::{
    mode_scope, payload_hash, public_key, sign_payload, storage, verify, Advertisement, Attempt,
    ControllerProof, Receipt, Request, Success, CLOCK_SKEW_SECS,
};
use crate::client::{Interface, LoginConfigHandler};
use base::message_proto::{login_response, LoginRequest, LoginResponse, Message};
use hbb_common::{
    anyhow::{anyhow, ensure, Context},
    base64::{engine::general_purpose::STANDARD, Engine},
    config::Config,
    protobuf::Message as _,
    sha2::{Digest, Sha256},
    sodiumoxide::crypto::sign,
    tokio::task::spawn_blocking,
    ResultType,
};
use std::{
    sync::{Arc, RwLock},
    time::{SystemTime, UNIX_EPOCH},
};

mod api;
pub(crate) mod forget;
mod managed;
pub(crate) use api::EXPIRED;
pub(crate) use managed::ManagedAccount;

const ACCOUNT: &str = "account";
const CLIENT: &str = "client";
const UNAVAILABLE: &str =
    "This host does not support remembered connections. Enter the host password again";
const CHANGED: &str =
    "The destination changed. Reconnect to review where to remember this connection";
pub(crate) const DENIED: &str = "Remembered connection denied. Enter the host password again.";

fn now() -> ResultType<i64> {
    Ok(SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs() as i64)
}

#[derive(Clone)]
struct Target {
    offer: Advertisement,
    mode: String,
    scope: String,
    slot: String,
}

impl Target {
    fn new(offer: Advertisement, login: &LoginRequest) -> ResultType<Self> {
        let (mode, scope) = mode_scope(login);
        ensure!(mode != "unsupported", UNAVAILABLE);
        let binding = serde_json::to_vec(&(
            Config::file(),
            Config::get_id(),
            Config::get_key_pair().1,
            &offer.authority,
            &offer.peer_guid,
            &offer.enrollment_id,
            &offer.peer_id,
            &offer.peer_public_key,
            &mode,
            &scope,
        ))?;
        let slot = format!("{:x}", Sha256::digest(&binding));
        Ok(Self {
            offer,
            mode,
            scope,
            slot,
        })
    }

    fn authority(&self) -> ResultType<&str> {
        self.offer
            .authority
            .as_deref()
            .context("This host has no account server")
    }

    async fn local(&self) -> ResultType<Option<storage::Record>> {
        let slot = self.slot.clone();
        if self.offer.authority.is_some() {
            let pending = spawn_blocking(move || storage::pending(&slot)).await??;
            if let Some(signed) = pending {
                ensure!(
                    forget::flush(self.authority()?, self.slot.clone(), signed).await?,
                    "Remote revocation is pending"
                );
            }
        }
        let slot = self.slot.clone();
        spawn_blocking(move || storage::load(&slot)).await?
    }
}

#[derive(Clone)]
struct Saved {
    target: Target,
    destination: &'static str,
    management_id: String,
}

#[derive(Default)]
pub(crate) struct Selection {
    destination: &'static str,
    saved: Option<Saved>,
    pub(crate) fresh: bool,
}

impl Selection {
    pub(crate) fn destination(&self) -> &'static str {
        self.destination
    }

    pub(crate) fn saved(&self) -> &'static str {
        self.saved.as_ref().map_or("", |s| s.destination)
    }
}

pub(crate) async fn forget(
    lc: Arc<RwLock<LoginConfigHandler>>,
    destination: String,
) -> ResultType<bool> {
    let saved = lc
        .read()
        .unwrap()
        .remembered
        .saved
        .clone()
        .filter(|s| s.destination == destination)
        .context("This connection is not remembered here")?;
    let confirmed = forget::Reference::from(&saved).revoke().await?;
    let mut lc = lc.write().unwrap();
    if lc
        .remembered
        .saved
        .as_ref()
        .is_some_and(|s| s.management_id == saved.management_id)
    {
        lc.remembered.saved = None;
    }
    Ok(confirmed)
}

struct Offer {
    target: Target,
    challenge: String,
    destination: &'static str,
    token: Option<String>,
    saved_id: Option<String>,
    device: Option<storage::Record>,
}

impl Offer {
    async fn discover(target: Target, challenge: &str) -> ResultType<Self> {
        let token = if let Some(authority) = &target.offer.authority {
            api::issuer(authority)?;
            api::current_account()?
        } else {
            None
        };
        let mut destination = CLIENT;
        let mut saved_id = None;
        if let Some(token) = &token {
            let eligible = api::eligible(&target, token).await?;
            if eligible.eligible {
                destination = ACCOUNT;
                saved_id = eligible.management_id;
            }
        }
        let device = if destination == CLIENT {
            ensure!(
                storage::supported(),
                "Secure storage is unavailable on this device"
            );
            let record = target.local().await?;
            saved_id = record.as_ref().map(|record| record.management_id.clone());
            record
        } else {
            None
        };
        Ok(Self {
            target,
            challenge: challenge.into(),
            destination,
            token,
            saved_id,
            device,
        })
    }

    async fn prepare(&mut self, login: &mut LoginRequest, use_saved: bool) -> ResultType<Pending> {
        ensure!(
            login.password.is_empty() == use_saved,
            "Authentication method changed"
        );
        let target = Target::new(self.target.offer.clone(), login)?;
        ensure!(
            self.target.slot == target.slot && login.username == target.offer.peer_id,
            CHANGED
        );
        if target.offer.authority.is_some() {
            ensure!(self.token == api::current_account()?, CHANGED);
        }
        let saved_id = if use_saved {
            Some(self.saved_id.clone().context(
                "No remembered connection for this service. Enter the host password again",
            )?)
        } else {
            None
        };
        let (key, management_id, handle) = if use_saved && self.destination == CLIENT {
            let record = self.device.take().context("Device token is missing")?;
            (
                record.secret_key,
                Some(record.management_id),
                Some(record.handle),
            )
        } else {
            super::crypto()?;
            (sign::gen_keypair().1, None, None)
        };
        let (secret, public) = Config::get_key_pair();
        let registration =
            sign::SecretKey::from_slice(&secret).context("Invalid registration key")?;
        let attempt = Attempt {
            challenge: self.challenge.clone(),
            client_id: Config::get_id(),
            client_public_key: STANDARD.encode(public),
            proof_public_key: STANDARD.encode(key.public_key().as_ref()),
            session_id: login.session_id.to_string(),
            mode: target.mode.clone(),
            scope: target.scope.clone(),
            action: if use_saved { "use" } else { "remember" }.into(),
            destination: self.destination.into(),
            management_id,
        };
        let proof = ControllerProof::new(&attempt, &key, &registration)?;
        let (account_grant, user_guid) = if self.destination == ACCOUNT {
            let token = self.token.as_deref().context(EXPIRED)?;
            let (grant, user) = api::grant(&target, token, &proof, saved_id.as_deref()).await?;
            (Some(grant), Some(user))
        } else {
            (None, None)
        };
        let request = Request {
            proof,
            account_grant,
            handle,
        };
        let bytes = request.encode()?;
        login.hwid.clear();
        login.trusted_device_v2_token.clear();
        login.trusted_device_v2_supported = false;
        login.remember_v2 = bytes.into();
        Ok(Pending {
            attempt,
            proof: request.proof,
            key,
            saved_id,
            user_guid,
        })
    }
}

struct Pending {
    attempt: Attempt,
    proof: ControllerProof,
    key: sign::SecretKey,
    saved_id: Option<String>,
    user_guid: Option<String>,
}

impl Pending {
    async fn finish(self, offer: &Offer, bytes: &[u8]) -> ResultType<Saved> {
        let success = Success::parse(bytes)?;
        ensure!(success.destination == offer.destination, CHANGED);
        ensure!(
            success.error.is_none(),
            "The host could not remember this connection"
        );
        let target = offer.target.clone();
        let management_id = if let Some(id) = self.saved_id {
            ensure!(
                success.handle.is_none()
                    && success.receipt.is_none()
                    && success.management_id.as_ref() == Some(&id),
                DENIED
            );
            id
        } else if offer.destination == CLIENT {
            let id = success
                .management_id
                .filter(|s| super::valid_uuid(s))
                .context("Missing device token ID")?;
            let handle = success
                .handle
                .filter(|s| super::valid_nonce(s))
                .context("Missing device token")?;
            ensure!(success.receipt.is_none(), CHANGED);
            let record = storage::Record {
                management_id: id.clone(),
                handle,
                secret_key: self.key,
            };
            let slot = target.slot.clone();
            spawn_blocking(move || storage::save(&slot, &record)).await??;
            id
        } else {
            ensure!(success.handle.is_none(), CHANGED);
            let receipt = success
                .receipt
                .context("The host did not confirm this login")?;
            let host = &target.offer;
            let claims: Receipt = verify(
                b"TcDesk/remember/v2/receipt\0",
                &receipt,
                &public_key(&host.peer_public_key)?,
            )?;
            let time = now()?;
            ensure!(
                claims.authority == target.authority()?
                    && Some(&claims.enrollment_id) == host.enrollment_id.as_ref()
                    && Some(&claims.peer_guid) == host.peer_guid.as_ref()
                    && claims.session_id == self.attempt.session_id
                    && claims.challenge == self.attempt.challenge
                    && claims.mode == target.mode
                    && claims.scope == target.scope
                    && claims.user_guid == self.user_guid
                    && success.management_id.as_ref() == Some(&claims.management_id)
                    && claims.attempt_hash == payload_hash(&self.proof.attempt)?
                    && claims.issued_at >= time.saturating_sub(CLOCK_SKEW_SECS)
                    && claims.issued_at <= time.saturating_add(CLOCK_SKEW_SECS)
                    && matches!(
                        claims.expires_at.checked_sub(claims.issued_at),
                        Some(1..=30)
                    )
                    && super::valid_uuid(&claims.management_id),
                "The receipt does not match this login"
            );
            let signature = sign_payload(b"TcDesk/remember/v2/claim\0", &receipt, &self.key)?;
            let token = offer.token.as_deref().context(EXPIRED)?;
            let id = api::issue(&target, token, &receipt, &self.proof, signature).await?;
            ensure!(id == claims.management_id, "The account token changed");
            id
        };
        Ok(Saved {
            target,
            destination: offer.destination,
            management_id,
        })
    }
}

#[derive(Default)]
pub(crate) struct Session {
    peer: Option<(String, Vec<u8>)>,
    offer: Option<Box<Offer>>,
    pending: Option<Box<Pending>>,
    managed_id: Option<String>,
    warning: Option<String>,
}

impl Session {
    pub(crate) fn authenticated(id: &str, key: &[u8]) -> Self {
        Self {
            peer: Some((id.to_owned(), key.to_vec())),
            ..Self::default()
        }
    }

    async fn discover(&mut self, challenge: &str, login: &LoginRequest) -> ResultType<bool> {
        let (id, key) = self.peer.as_ref().context(UNAVAILABLE)?;
        let ad = Advertisement::parse(challenge)?;
        ad.check_peer(id, key)?;
        ensure!(login.username == *id, "The requested host changed");
        let target = Target::new(ad, login)?;
        let offer = Offer::discover(target, challenge).await?;
        let saved = offer.saved_id.is_some();
        self.offer = Some(Box::new(offer));
        Ok(saved)
    }

    async fn prepare(&mut self, message: &mut Message, saved: bool) -> ResultType<()> {
        let offer = self.offer.as_mut().context(UNAVAILABLE)?;
        let pending = offer.prepare(message.mut_login_request(), saved).await?;
        if message.compute_size() > 4076 {
            message.mut_login_request().avatar.clear();
        }
        if offer.target.mode == "desktop" && message.compute_size() > 4076 {
            message.mut_login_request().remember_v2.clear();
            return Err(anyhow!(
                "The remembered login is too large for this connection"
            ));
        }
        self.pending = Some(Box::new(pending));
        Ok(())
    }

    pub(crate) async fn cli(
        &mut self,
        challenge: &str,
        message: &mut Message,
        saved: bool,
    ) -> ResultType<()> {
        ensure!(challenge.starts_with(super::OFFER), UNAVAILABLE);
        self.discover(challenge, message.login_request()).await?;
        let destination = self.offer.as_ref().context(UNAVAILABLE)?.destination;
        eprintln!(
            "{} {}",
            if saved {
                "Using a connection remembered"
            } else {
                "Remembering this connection"
            },
            if destination == ACCOUNT {
                "in your account"
            } else {
                "on this device only"
            }
        );
        self.prepare(message, saved).await
    }

    pub(crate) fn start_challenge(&mut self, challenge: &str) -> bool {
        self.offer = None;
        self.pending = None;
        self.managed_id = None;
        self.warning = None;
        self.peer.is_some() && challenge.starts_with(super::OFFER)
    }

    pub(crate) async fn begin(
        &mut self,
        interface: &impl Interface,
        challenge: &str,
        mut message: Message,
        automatic: bool,
    ) -> ResultType<Option<Message>> {
        let lc = interface.get_lch();
        let account = if automatic && lc.read().unwrap().other_server.is_none() {
            ManagedAccount::current()
        } else {
            None
        };
        let discovered = self.discover(challenge, message.login_request()).await;
        // Account authorization does not depend on local secure storage being available.
        if !matches!(discovered, Ok(true)) {
            if let Some(account) = account {
                if self.managed(account, challenge, &mut message).await {
                    self.offer = None;
                    lc.write().unwrap().remembered.fresh = true;
                    return Ok(Some(message));
                }
            }
        }
        let saved = match discovered {
            Ok(saved) => saved,
            Err(error) => {
                warning(interface, &error.to_string());
                return Ok(None);
            }
        };
        if let Some(offer) = &self.offer {
            let mut lc = lc.write().unwrap();
            lc.remembered.destination = offer.destination;
            lc.remember = true;
        }
        if automatic && saved {
            self.prepare(&mut message, true).await?;
            return Ok(Some(message));
        }
        Ok(None)
    }

    pub(crate) async fn manual(
        &mut self,
        message: &mut Message,
        remember: bool,
        displayed: &str,
        challenge: &str,
    ) {
        self.pending = None;
        self.managed_id = None;
        self.warning = None;
        if !remember || message.login_request().password.is_empty() {
            return;
        }
        if !self
            .offer
            .as_ref()
            .is_some_and(|o| o.destination == displayed && o.challenge == challenge)
        {
            self.warning = Some(CHANGED.to_owned());
            return;
        }
        if let Err(error) = self.prepare(message, false).await {
            self.warning = Some(error.to_string());
        }
    }

    pub(crate) async fn response(
        &mut self,
        response: &LoginResponse,
        lc: &Arc<RwLock<LoginConfigHandler>>,
    ) -> ResultType<Option<String>> {
        if let Some(login_response::Union::Error(error)) = response.union.as_ref() {
            use crate::client::{LOGIN_MSG_2FA_WRONG, LOGIN_MSG_NO_PASSWORD_ACCESS, REQUIRE_2FA};
            if !matches!(
                error.as_str(),
                LOGIN_MSG_2FA_WRONG | REQUIRE_2FA | LOGIN_MSG_NO_PASSWORD_ACCESS
            ) {
                if self.managed_id.take().is_some() {
                    lc.write().unwrap().remembered.fresh = true;
                    return Ok(None);
                }
                if self.pending.take().is_some_and(|p| p.saved_id.is_some()) {
                    lc.write().unwrap().remembered.fresh = true;
                    return Err(anyhow!(DENIED));
                }
                self.warning = None;
            }
            return Ok(None);
        }
        if !response.has_peer_info() {
            return Ok(None);
        }
        if let Some(id) = self.managed_id.take() {
            let mut lc = lc.write().unwrap();
            lc.remembered.fresh = !managed::confirmed(&response.remember_v2, &id);
            ensure!(!lc.remembered.fresh, DENIED);
            return Ok(None);
        }
        if !response.remember_v2.is_empty() && self.pending.is_none() {
            return Err(anyhow!(
                "The host sent an unsolicited remembered connection"
            ));
        }
        let Some(pending) = self.pending.take() else {
            self.offer = None;
            return Ok(self.warning.take());
        };
        let saved = pending.saved_id.is_some();
        let offer = self.offer.take().context(UNAVAILABLE)?;
        match pending.finish(&offer, &response.remember_v2).await {
            Ok(saved) => {
                lc.write().unwrap().remembered.saved = Some(saved);
                Ok(None)
            }
            Err(_) if saved => {
                lc.write().unwrap().remembered.fresh = true;
                Err(anyhow!(DENIED))
            }
            Err(error) => Ok(Some(error.to_string())),
        }
    }
}

pub(crate) fn warning(interface: &impl Interface, text: &str) {
    let kind = if text == EXPIRED {
        "account-session-expired"
    } else {
        "custom-error-remember"
    };
    interface.msgbox(kind, "Could not remember this connection", text, "");
}

#[cfg(test)]
mod tests {
    use super::*;
    use hbb_common::tokio;

    #[tokio::test]
    async fn saved_login_never_offers_a_token_to_an_unverified_or_different_host() {
        super::super::crypto().unwrap();
        let (host, _) = sign::gen_keypair();
        let offer = Advertisement {
            nonce: super::super::random_nonce().unwrap(),
            peer_id: "123456789".into(),
            peer_public_key: STANDARD.encode(host.as_ref()),
            authority: None,
            peer_guid: None,
            enrollment_id: None,
        };
        let challenge = offer.encode().unwrap();
        let mut login = Message::new();
        login.mut_login_request().username = offer.peer_id.clone();
        for mut session in [
            Session::default(),
            Session::authenticated("987654321", host.as_ref()),
            Session::authenticated(&offer.peer_id, &[0; 32]),
        ] {
            assert!(session.cli(&challenge, &mut login, true).await.is_err());
            assert!(login.login_request().remember_v2.is_empty());
            assert!(login.login_request().password.is_empty());
        }
    }
}
