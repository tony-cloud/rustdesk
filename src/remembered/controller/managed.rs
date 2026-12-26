use super::{api, now, Session, ACCOUNT, CHANGED, DENIED, UNAVAILABLE};
use crate::remembered::{
    self, mode_scope, Advertisement, Attempt, ControllerProof, Grant, Request, Signed, Success,
};
use base::message_proto::{LoginRequest, Message};
use hbb_common::{
    anyhow::{ensure, Context},
    base64::{engine::general_purpose::STANDARD, Engine},
    config::{self, Config},
    log,
    protobuf::Message as _,
    sodiumoxide::crypto::sign,
    ResultType,
};

#[derive(PartialEq, Eq)]
pub(crate) struct ManagedAccount {
    authority: String,
    token: String,
}

impl ManagedAccount {
    pub(crate) fn current() -> Option<Self> {
        if config::is_incoming_only() {
            return None;
        }
        let token = api::current_account().ok()??;
        let authority = api::configured_issuer().ok()?;
        #[cfg(any(windows, target_os = "linux", target_os = "macos"))]
        if crate::cli_admin::isolated() {
            let url = crate::cli_account::verify_account_issuer().ok()?;
            if url.origin().ascii_serialization() != authority {
                return None;
            }
        }
        Some(Self { authority, token })
    }

    async fn prepare(
        &self,
        peer: &(String, Vec<u8>),
        challenge: &str,
        message: &mut Message,
    ) -> ResultType<Option<String>> {
        let ad = Advertisement::parse(challenge)?;
        ad.check_peer(&peer.0, &peer.1)?;
        let login = message.login_request();
        ensure!(
            login.username == ad.peer_id
                && login.password.is_empty()
                && login.remember_v2.is_empty()
                && ad.authority.as_ref() == Some(&self.authority)
                && Self::current().as_ref() == Some(self),
            CHANGED
        );
        let (secret, _) = Config::get_key_pair();
        let registration = sign::SecretKey::from_slice(&secret).context("Invalid registration key")?;
        let proof = proof(login, challenge, &registration)?;
        let Some(grant) = api::managed(&self.authority, &self.token, &proof).await? else {
            return Ok(None);
        };
        ensure!(Self::current().as_ref() == Some(self), CHANGED);
        attach(message, &self.authority, proof, grant).map(Some)
    }
}

fn proof(
    login: &LoginRequest,
    challenge: &str,
    registration: &sign::SecretKey,
) -> ResultType<ControllerProof> {
    let (mode, scope) = mode_scope(login);
    ensure!(
        mode != "unsupported" && remembered::valid_id(&login.my_id),
        UNAVAILABLE
    );
    remembered::crypto()?;
    let (public, key) = sign::gen_keypair();
    ControllerProof::new(
        &Attempt {
            challenge: challenge.to_owned(),
            client_id: login.my_id.clone(),
            client_public_key: STANDARD.encode(registration.public_key().as_ref()),
            proof_public_key: STANDARD.encode(public.as_ref()),
            session_id: login.session_id.to_string(),
            mode,
            scope,
            action: "use".into(),
            destination: ACCOUNT.into(),
            management_id: None,
        },
        &key,
        registration,
    )
}

fn attach(
    message: &mut Message,
    authority: &str,
    proof: ControllerProof,
    signed: Signed,
) -> ResultType<String> {
    // HTTPS authenticates the issuer here. The enrolled host verifies the pinned signature.
    let grant: Grant = remembered::parse(&remembered::payload(&signed)?)?;
    let time = now()?;
    let id = grant
        .management_id
        .filter(|id| remembered::valid_uuid(id))
        .context(DENIED)?;
    ensure!(
        grant.authority == authority
            && grant.attempt_hash == remembered::payload_hash(&proof.attempt)?
            && grant.source.as_deref() == Some("managed")
            && remembered::valid_uuid(&grant.user_guid)
            && remembered::valid_nonce(&grant.nonce)
            && remembered::plausible_grant_expiry(grant.expires_at, time),
        DENIED
    );
    let login = message.mut_login_request();
    login.remember_v2 = Request {
        proof,
        account_grant: Some(signed),
        handle: None,
    }
    .encode()?
    .into();
    login.hwid.clear();
    login.trusted_device_v2_token.clear();
    login.trusted_device_v2_supported = false;
    if login.union.is_none() && message.compute_size() > 4076 {
        message.mut_login_request().avatar.clear();
        ensure!(message.compute_size() <= 4076, "Managed login is too large");
    }
    Ok(id)
}

impl Session {
    pub(crate) async fn managed(
        &mut self,
        account: ManagedAccount,
        challenge: &str,
        message: &mut Message,
    ) -> bool {
        let Some(peer) = &self.peer else {
            return false;
        };
        if !challenge.starts_with(remembered::OFFER) {
            return false;
        }
        match account.prepare(peer, challenge, message).await {
            Ok(Some(id)) => {
                self.managed_id = Some(id);
                true
            }
            Ok(None) => false,
            Err(error) => {
                log::trace!("Managed login unavailable: {error}");
                false
            }
        }
    }
}

pub(super) fn confirmed(bytes: &[u8], id: &str) -> bool {
    Success::parse(bytes).is_ok_and(|reply| {
        reply.destination == ACCOUNT
            && reply.management_id.as_deref() == Some(id)
            && reply.handle.is_none()
            && reply.receipt.is_none()
            && reply.error.is_none()
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use base::message_proto::{LoginResponse, PeerInfo, Terminal};
    use hbb_common::tokio;
    use std::sync::{Arc, RwLock};
    use uuid::Uuid;

    #[tokio::test]
    async fn legacy_and_unverified_hosts_keep_the_manual_login_path() {
        let account = || ManagedAccount {
            authority: "https://account.example".into(),
            token: "synthetic".into(),
        };
        let mut login = Message::new();
        login.mut_login_request().username = "123123123".into();
        let mut session = Session::authenticated("123123123", &[1; 32]);
        assert!(!session.managed(account(), "legacy", &mut login).await);
        let ad = Advertisement {
            peer_id: login.login_request().username.clone(),
            peer_public_key: STANDARD.encode([2; 32]),
            authority: Some(account().authority),
            enrollment_id: Some(Uuid::new_v4().to_string()),
            peer_guid: Some(Uuid::new_v4().to_string()),
            nonce: remembered::random_nonce().unwrap(),
        };
        let challenge = ad.encode().unwrap();
        assert!(!session.managed(account(), &challenge, &mut login).await);
        assert!(login.login_request().remember_v2.is_empty());
    }

    #[tokio::test]
    async fn managed_login_binds_the_service_and_never_creates_a_saved_connection() {
        remembered::crypto().unwrap();
        let authority = "https://account.example";
        let (host, _) = sign::gen_keypair();
        let (_, registration) = sign::gen_keypair();
        let (_, issuer) = sign::gen_keypair();
        let uuid = || Uuid::new_v4().to_string();
        let ad = Advertisement {
            peer_id: "123123123".into(),
            peer_public_key: STANDARD.encode(host.as_ref()),
            authority: Some(authority.into()),
            enrollment_id: Some(uuid()),
            peer_guid: Some(uuid()),
            nonce: remembered::random_nonce().unwrap(),
        };
        let challenge = ad.encode().unwrap();
        let mut message = Message::new();
        let login = message.mut_login_request();
        login.username = ad.peer_id.clone();
        login.my_id = "456456456".into();
        login.session_id = 123;
        login.hwid = vec![1; 32].into();
        login.trusted_device_v2_supported = true;
        login.trusted_device_v2_token = vec![2; 32].into();
        login.set_terminal(Terminal::default());
        let proof = proof(login, &challenge, &registration).unwrap();
        let grant = Grant {
            authority: authority.into(),
            attempt_hash: remembered::payload_hash(&proof.attempt).unwrap(),
            user_guid: uuid(),
            management_id: Some(uuid()),
            source: Some("managed".into()),
            expires_at: now().unwrap() + 30,
            nonce: remembered::random_nonce().unwrap(),
        };
        for (skew, accepted) in [(-900, false), (-600, true), (600, true), (900, false)] {
            let mut shifted = grant.clone();
            shifted.expires_at += skew;
            let signed =
                remembered::sign(b"TcDesk/remember/v2/grant\0", &shifted, &issuer).unwrap();
            assert_eq!(
                attach(&mut message.clone(), authority, proof.clone(), signed).is_ok(),
                accepted,
                "server clock offset {skew}s"
            );
        }
        let signed = remembered::sign(b"TcDesk/remember/v2/grant\0", &grant, &issuer).unwrap();
        let id = attach(&mut message, authority, proof, signed).unwrap();
        let login = message.login_request();
        assert!(login.password.is_empty() && login.hwid.is_empty());
        assert!(!login.trusted_device_v2_supported && login.trusted_device_v2_token.is_empty());
        let request = Request::parse(&login.remember_v2).unwrap();
        let attempt = request.verify(login, &challenge).unwrap();
        assert_eq!(attempt.action, "use");
        assert_eq!(attempt.destination, ACCOUNT);
        assert!(attempt.management_id.is_none() && request.handle.is_none());
        let mut changed = login.clone();
        changed.mut_terminal().service_id = "another".into();
        assert!(request.verify(&changed, &challenge).is_err());

        let mut session = Session::authenticated(&ad.peer_id, host.as_ref());
        session.managed_id = Some(id);
        let config = Arc::new(RwLock::new(crate::client::LoginConfigHandler::default()));
        let mut response = LoginResponse::new();
        response.set_error(crate::client::REQUIRE_2FA.into());
        session.response(&response, &config).await.unwrap();
        response.set_peer_info(PeerInfo::default());
        response.remember_v2 = Success {
            destination: ACCOUNT.into(),
            management_id: grant.management_id,
            handle: None,
            receipt: None,
            error: None,
        }
        .encode()
        .unwrap()
        .into();
        assert!(session.response(&response, &config).await.unwrap().is_none());
        assert!(config.read().unwrap().remembered.saved().is_empty());
    }
}
