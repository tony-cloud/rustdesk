use base::message_proto::{login_request, LoginRequest};
use hbb_common::{
    anyhow::{anyhow, ensure, Context},
    base64::{
        engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD},
        Engine,
    },
    sodiumoxide::{self, crypto::sign, randombytes::randombytes},
    ResultType,
};
use serde::de::DeserializeOwned;
use serde_derive::{Deserialize, Serialize};
use serde_json::json;
use sha2::{Digest, Sha256};
use uuid::Uuid;

pub(crate) mod controller;
#[cfg(any(windows, target_os = "linux", target_os = "macos"))]
pub(crate) mod host;
pub(crate) mod storage;

const MAX_JSON: usize = 32 * 1024;
const OFFER: &str = "TC2.";
// Allow ten minutes of clock skew plus thirty seconds in transit.
const CLOCK_SKEW_SECS: i64 = 600 + 30;
pub(crate) const CONTROLLER: &[u8] = b"TcDesk/remember/v2/controller\0";
pub(crate) const REGISTRATION: &[u8] = b"TcDesk/remember/v2/registration\0";

#[derive(Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(crate) struct Advertisement {
    pub nonce: String,
    pub peer_id: String,
    pub peer_public_key: String,
    pub authority: Option<String>,
    pub enrollment_id: Option<String>,
    pub peer_guid: Option<String>,
}

#[derive(Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(crate) struct Signed {
    pub payload: String,
    pub signature: String,
}

#[derive(Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(crate) struct Attempt {
    pub challenge: String,
    pub client_id: String,
    pub client_public_key: String,
    pub proof_public_key: String,
    pub session_id: String,
    pub mode: String,
    pub scope: String,
    pub action: String,
    pub destination: String,
    pub management_id: Option<String>,
}

#[derive(Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(crate) struct ControllerProof {
    pub attempt: Signed,
    pub registration_signature: String,
}

#[derive(Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(crate) struct Grant {
    pub authority: String,
    pub attempt_hash: String,
    pub user_guid: String,
    pub management_id: Option<String>,
    pub source: Option<String>,
    pub expires_at: i64,
    pub nonce: String,
}

#[derive(Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(crate) struct Receipt {
    pub authority: String,
    pub enrollment_id: String,
    pub peer_guid: String,
    pub session_id: String,
    pub challenge: String,
    pub mode: String,
    pub scope: String,
    pub source: String,
    pub password_epoch: Option<i64>,
    pub access_generation: i64,
    pub reset_generation: i64,
    pub personal_generation: i64,
    pub management_id: String,
    pub attempt_hash: String,
    pub decision_nonce: String,
    pub user_guid: Option<String>,
    pub issued_at: i64,
    pub expires_at: i64,
}

#[derive(Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(crate) struct Request {
    pub proof: ControllerProof,
    pub account_grant: Option<Signed>,
    pub handle: Option<String>,
}

#[derive(Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(crate) struct Success {
    pub destination: String,
    pub management_id: Option<String>,
    pub handle: Option<String>,
    pub receipt: Option<Signed>,
    pub error: Option<String>,
}

fn encode<T: serde::Serialize>(claims: &T) -> ResultType<Vec<u8>> {
    let bytes = serde_json::to_vec(claims)?;
    ensure!(
        bytes.len() <= MAX_JSON,
        "Remembered connection is too large"
    );
    Ok(bytes)
}

fn parse<T: DeserializeOwned>(bytes: &[u8]) -> ResultType<T> {
    ensure!(
        bytes.len() <= MAX_JSON && bytes.iter().find(|b| !b.is_ascii_whitespace()) == Some(&b'{'),
        "Invalid remembered connection"
    );
    serde_json::from_slice(bytes).map_err(|_| anyhow!("Invalid remembered connection"))
}

fn crypto() -> ResultType<()> {
    sodiumoxide::init().map_err(|_| anyhow!("Cryptography unavailable"))
}

pub(crate) fn random_nonce() -> ResultType<String> {
    crypto()?;
    Ok(URL_SAFE_NO_PAD.encode(randombytes(32)))
}

fn valid_id(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 256
        && value.trim() == value
        && !value.chars().any(char::is_control)
}

fn valid_nonce(value: &str) -> bool {
    value.len() == 43 && URL_SAFE_NO_PAD.decode(value).is_ok_and(|v| v.len() == 32)
}

fn valid_uuid(value: &str) -> bool {
    Uuid::parse_str(value).is_ok_and(|id| id.to_string() == value)
}

// Grants carry only an expiry. The authority checks the actual deadline and single use.
fn plausible_grant_expiry(expires_at: i64, time: i64) -> bool {
    expires_at > time.saturating_sub(CLOCK_SKEW_SECS)
        && expires_at <= time.saturating_add(CLOCK_SKEW_SECS + 30)
}

pub(crate) fn public_key(value: &str) -> ResultType<sign::PublicKey> {
    sign::PublicKey::from_slice(&STANDARD.decode(value)?).context("Invalid signing key")
}

impl Advertisement {
    pub(crate) fn encode(&self) -> ResultType<String> {
        self.validate()?;
        Ok(format!("{OFFER}{}", URL_SAFE_NO_PAD.encode(encode(self)?)))
    }

    pub(crate) fn parse(challenge: &str) -> ResultType<Self> {
        let encoded = challenge.strip_prefix(OFFER).context("Unsupported host")?;
        ensure!(
            encoded.len() <= MAX_JSON * 4 / 3 + 1,
            "Host offer too large"
        );
        let offer: Self = parse(&URL_SAFE_NO_PAD.decode(encoded)?)?;
        offer.validate()?;
        Ok(offer)
    }

    fn validate(&self) -> ResultType<()> {
        ensure!(
            valid_nonce(&self.nonce) && valid_id(&self.peer_id),
            "Invalid host offer"
        );
        public_key(&self.peer_public_key)?;
        match (&self.authority, &self.enrollment_id, &self.peer_guid) {
            (None, None, None) => Ok(()),
            (Some(origin), Some(enrollment), Some(guid)) => {
                let url = url::Url::parse(origin)?;
                ensure!(
                    url.scheme() == "https"
                        && url.origin().ascii_serialization() == *origin
                        && !enrollment.is_empty()
                        && valid_uuid(guid),
                    "Invalid host enrollment"
                );
                Ok(())
            }
            _ => Err(anyhow!("Incomplete host enrollment")),
        }
    }

    // The offer is only a capability hint. Use the identity from the secured transport.
    pub(crate) fn check_peer(
        &self,
        authenticated_id: &str,
        authenticated_key: &[u8],
    ) -> ResultType<()> {
        ensure!(
            self.peer_id == authenticated_id
                && public_key(&self.peer_public_key)?.as_ref() == authenticated_key,
            "Host identity changed"
        );
        Ok(())
    }
}

fn payload(signed: &Signed) -> ResultType<Vec<u8>> {
    ensure!(
        signed.payload.len() <= MAX_JSON.div_ceil(3) * 4,
        "Signed payload too large"
    );
    let bytes = STANDARD.decode(&signed.payload)?;
    ensure!(bytes.len() <= MAX_JSON, "Signed payload too large");
    Ok(bytes)
}

pub(crate) fn payload_hash(signed: &Signed) -> ResultType<String> {
    Ok(format!("{:x}", Sha256::digest(payload(signed)?)))
}

fn signature(domain: &[u8], bytes: &[u8], key: &sign::SecretKey) -> ResultType<String> {
    crypto()?;
    Ok(STANDARD.encode(sign::sign_detached(&[domain, bytes].concat(), key).to_bytes()))
}

pub(crate) fn sign<T: serde::Serialize>(
    domain: &[u8],
    claims: &T,
    key: &sign::SecretKey,
) -> ResultType<Signed> {
    let bytes = encode(claims)?;
    Ok(Signed {
        payload: STANDARD.encode(&bytes),
        signature: signature(domain, &bytes, key)?,
    })
}

pub(crate) fn sign_payload(
    domain: &[u8],
    signed: &Signed,
    key: &sign::SecretKey,
) -> ResultType<String> {
    signature(domain, &payload(signed)?, key)
}

fn check_signature(
    domain: &[u8],
    bytes: &[u8],
    signature: &str,
    key: &sign::PublicKey,
) -> ResultType<()> {
    crypto()?;
    ensure!(signature.len() == 88, "Invalid signature");
    let signature = sign::Signature::from_bytes(&STANDARD.decode(signature)?)
        .map_err(|_| anyhow!("Invalid signature"))?;
    ensure!(
        sign::verify_detached(&signature, &[domain, bytes].concat(), key),
        "Signature verification failed"
    );
    Ok(())
}

pub(crate) fn verify<T: DeserializeOwned>(
    domain: &[u8],
    signed: &Signed,
    key: &sign::PublicKey,
) -> ResultType<T> {
    let bytes = payload(signed)?;
    check_signature(domain, &bytes, &signed.signature, key)?;
    parse(&bytes)
}

impl ControllerProof {
    pub(crate) fn new(
        attempt: &Attempt,
        proof_key: &sign::SecretKey,
        registration_key: &sign::SecretKey,
    ) -> ResultType<Self> {
        ensure!(
            public_key(&attempt.proof_public_key)? == proof_key.public_key()
                && public_key(&attempt.client_public_key)? == registration_key.public_key()
                && proof_key.public_key() != registration_key.public_key(),
            "Controller key mismatch"
        );
        let attempt = sign(CONTROLLER, attempt, proof_key)?;
        Ok(Self {
            registration_signature: sign_payload(REGISTRATION, &attempt, registration_key)?,
            attempt,
        })
    }
}

impl Request {
    pub(crate) fn encode(&self) -> ResultType<Vec<u8>> {
        encode(self)
    }

    pub(crate) fn parse(bytes: &[u8]) -> ResultType<Self> {
        parse(bytes)
    }

    // This proves possession of both keys. The authority verifies the live registration.
    pub(crate) fn verify(&self, login: &LoginRequest, challenge: &str) -> ResultType<Attempt> {
        let offer = Advertisement::parse(challenge)?;
        let bytes = payload(&self.proof.attempt)?;
        let attempt: Attempt = parse(&bytes)?;
        let proof = public_key(&attempt.proof_public_key)?;
        let registration = public_key(&attempt.client_public_key)?;
        let (mode, scope) = mode_scope(login);
        ensure!(
            proof != registration
                && valid_id(&attempt.client_id)
                && attempt.challenge == challenge
                && attempt.session_id == login.session_id.to_string()
                && attempt.mode == mode
                && mode != "unsupported"
                && attempt.scope == scope,
            "Controller proof does not match this connection"
        );
        check_signature(CONTROLLER, &bytes, &self.proof.attempt.signature, &proof)?;
        check_signature(
            REGISTRATION,
            &bytes,
            &self.proof.registration_signature,
            &registration,
        )?;
        let saved = login.password.is_empty();
        let account = attempt.destination == "account";
        ensure!(
            attempt.action == if saved { "use" } else { "remember" }
                && (account || attempt.destination == "client")
                && (!account || offer.authority.is_some())
                && self.account_grant.is_some() == account,
            "Invalid remembered connection request"
        );
        if saved && !account {
            ensure!(
                attempt.management_id.as_deref().is_some_and(valid_uuid)
                    && self.handle.as_deref().is_some_and(valid_nonce),
                "Invalid client token"
            );
        } else {
            ensure!(
                attempt.management_id.is_none() && self.handle.is_none(),
                "Unexpected client token"
            );
        }
        Ok(attempt)
    }
}

impl Success {
    pub(crate) fn encode(&self) -> ResultType<Vec<u8>> {
        encode(self)
    }

    pub(crate) fn parse(bytes: &[u8]) -> ResultType<Self> {
        parse(bytes)
    }
}

pub(crate) fn mode_scope(login: &LoginRequest) -> (String, String) {
    use login_request::Union;
    let (mode, resources) = match &login.union {
        None => ("desktop", json!([])),
        // A file session can browse beyond its initial directory.
        Some(Union::FileTransfer(_)) => ("files", json!([])),
        Some(Union::Terminal(terminal)) => ("terminal", json!([terminal.service_id])),
        Some(Union::ViewCamera(camera)) => match camera.hardware_kvm.as_ref() {
            Some(kvm) => ("kvm", json!([kvm.version, kvm.request_input])),
            None => ("camera", json!([])),
        },
        Some(Union::PortForward(tunnel)) => {
            let targets: Vec<_> = tunnel
                .targets
                .iter()
                .map(|target| (&target.host, target.port, target.udp))
                .collect();
            (
                "tunnel",
                json!([
                    tunnel.host,
                    tunnel.port,
                    tunnel.multiplex,
                    tunnel.multi_target,
                    targets
                ]),
            )
        }
        Some(_) => ("unsupported", json!([])),
    };
    let scope = json!([mode, login.os_login.username, resources]).to_string();
    (mode.into(), URL_SAFE_NO_PAD.encode(Sha256::digest(scope)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use base::message_proto::{Hash, PortForward};
    use hbb_common::protobuf::Message as _;

    fn offer() -> Advertisement {
        let nonce = random_nonce().unwrap();
        let (key, _) = sign::gen_keypair();
        Advertisement {
            nonce,
            peer_id: "123456789".into(),
            peer_public_key: STANDARD.encode(key.0),
            authority: None,
            enrollment_id: None,
            peer_guid: None,
        }
    }

    #[test]
    fn capability_checks_transport_identity() {
        assert!(Advertisement::parse("legacy").is_err());
        let host = offer();
        let hash = Hash {
            salt: "salt".into(),
            challenge: host.encode().unwrap(),
            ..Default::default()
        };
        let decoded = Hash::parse_from_bytes(&hash.write_to_bytes().unwrap()).unwrap();
        assert_eq!(decoded.challenge, hash.challenge);
        let advertised = Advertisement::parse(&decoded.challenge).unwrap();
        let key = STANDARD.decode(&host.peer_public_key).unwrap();
        assert!(advertised.check_peer(&host.peer_id, &key).is_ok());
        assert!(advertised.check_peer("other", &key).is_err());
        assert!(advertised.check_peer(&host.peer_id, &[0; 32]).is_err());
        assert!(LoginRequest::new().write_to_bytes().unwrap().is_empty());
        #[cfg(feature = "transport-v1")]
        {
            use crate::transport_v1::{
                desktop_ingress::{preflight, DesktopPhase, DesktopRole},
                file_scope::Phase,
                file_wire::needs_dispatch,
            };
            let mut message = base::message_proto::Message::new();
            message.set_hash(hash);
            let bytes = message.write_to_bytes().unwrap();
            preflight(DesktopRole::Viewer, DesktopPhase::Login, &bytes).unwrap();
            assert!(needs_dispatch(Phase::Login, &bytes).unwrap());
        }
    }

    #[test]
    fn saved_login_requires_both_keys_and_the_exact_challenge_session_and_resource() {
        let challenge = offer().encode().unwrap();
        let mut login = LoginRequest {
            session_id: 123,
            ..Default::default()
        };
        login.set_port_forward(PortForward {
            host: "localhost".into(),
            port: 8000,
            ..Default::default()
        });
        let (mode, scope) = mode_scope(&login);
        let (client, registration_key) = sign::gen_keypair();
        let (proof, proof_key) = sign::gen_keypair();
        let attempt = Attempt {
            challenge: challenge.clone(),
            client_id: "123123123".into(),
            client_public_key: STANDARD.encode(client.0),
            proof_public_key: STANDARD.encode(proof.0),
            session_id: login.session_id.to_string(),
            mode,
            scope,
            action: "use".into(),
            destination: "client".into(),
            management_id: Some(Uuid::new_v4().to_string()),
        };
        let request = Request {
            proof: ControllerProof::new(&attempt, &proof_key, &registration_key).unwrap(),
            account_grant: None,
            handle: Some(random_nonce().unwrap()),
        };
        login.remember_v2 = request.encode().unwrap().into();
        let mut request = Request::parse(&login.remember_v2).unwrap();
        assert!(request.verify(&login, &challenge).unwrap() == attempt);
        assert!(request.verify(&login, &offer().encode().unwrap()).is_err());
        let mut changed = login.clone();
        changed.session_id += 1;
        assert!(request.verify(&changed, &challenge).is_err());
        changed = login.clone();
        changed.mut_port_forward().port += 1;
        assert!(request.verify(&changed, &challenge).is_err());
        request.proof.registration_signature =
            sign_payload(REGISTRATION, &request.proof.attempt, &proof_key).unwrap();
        assert!(request.verify(&login, &challenge).is_err());
        request.proof = ControllerProof::new(&attempt, &proof_key, &registration_key).unwrap();
        request.proof.attempt.signature =
            sign_payload(REGISTRATION, &request.proof.attempt, &proof_key).unwrap();
        assert!(request.verify(&login, &challenge).is_err());
    }

    #[test]
    fn login_extensions_are_bounded_and_reject_ambiguous_json() {
        let mut bytes = br#"{"destination":"client"}"#.to_vec();
        bytes.resize(32 * 1024, b' ');
        assert!(Success::parse(&bytes).is_ok());
        bytes.push(b' ');
        assert!(Success::parse(&bytes).is_err());
        assert!(Success::parse(br#"{"destination":"client","extra":1}"#).is_err());
        assert!(Success::parse(br#"{"destination":"client","destination":"account"}"#).is_err());
    }

    #[test]
    fn account_proof_and_receipt_fit_desktop_login_records() {
        use base::message_proto::{DisplayInfo, LoginResponse, Message, PeerInfo};

        let mut host = offer();
        let (host_key, host_secret) = sign::gen_keypair();
        let (_, authority_key) = sign::gen_keypair();
        let (client, registration) = sign::gen_keypair();
        let (key, secret) = sign::gen_keypair();
        let uuid = || Uuid::new_v4().to_string();
        let origin = format!("https://{}.{}.test", "x".repeat(57), "y".repeat(57));
        host.peer_id = "1".repeat(256);
        host.peer_public_key = STANDARD.encode(host_key.0);
        host.peer_guid = Some(uuid());
        host.enrollment_id = Some(uuid());
        host.authority = Some(origin.clone());
        let mut login = LoginRequest {
            username: host.peer_id.clone(),
            my_id: "2".repeat(256),
            my_name: "n".repeat(64),
            avatar: "a".repeat(128),
            session_id: u64::MAX,
            password: vec![1; 32].into(),
            version: "1.5.5".into(),
            my_platform: "Mac OS".into(),
            ..Default::default()
        };
        let (mode, scope) = mode_scope(&login);
        let attempt = Attempt {
            challenge: host.encode().unwrap(),
            client_id: login.my_id.clone(),
            client_public_key: STANDARD.encode(client.0),
            proof_public_key: STANDARD.encode(key.0),
            session_id: login.session_id.to_string(),
            mode,
            scope,
            action: "remember".into(),
            destination: "account".into(),
            management_id: None,
        };
        let proof = ControllerProof::new(&attempt, &secret, &registration).unwrap();
        let grant = Grant {
            authority: origin.clone(),
            attempt_hash: payload_hash(&proof.attempt).unwrap(),
            user_guid: uuid(),
            management_id: None,
            source: None,
            expires_at: 1_900_000_030,
            nonce: random_nonce().unwrap(),
        };
        let request = Request {
            proof,
            account_grant: Some(
                sign(b"TcDesk/remember/v2/grant\0", &grant, &authority_key).unwrap(),
            ),
            handle: None,
        };
        login.remember_v2 = request.encode().unwrap().into();
        let mut message = Message::new();
        message.set_login_request(login);
        let sent = message.write_to_bytes().unwrap();
        let decoded = Message::parse_from_bytes(&sent).unwrap();
        let login = decoded.login_request();
        let request = Request::parse(&login.remember_v2).unwrap();
        assert!(request.verify(login, &attempt.challenge).unwrap() == attempt);

        let receipt = Receipt {
            authority: origin,
            enrollment_id: host.enrollment_id.unwrap(),
            peer_guid: host.peer_guid.unwrap(),
            session_id: attempt.session_id,
            challenge: attempt.challenge,
            mode: attempt.mode,
            scope: attempt.scope,
            source: "managed".into(),
            password_epoch: Some(i64::MAX),
            access_generation: i64::MAX,
            reset_generation: i64::MAX,
            personal_generation: i64::MAX,
            management_id: uuid(),
            attempt_hash: grant.attempt_hash,
            decision_nonce: random_nonce().unwrap(),
            user_guid: Some(grant.user_guid),
            issued_at: 1_900_000_000,
            expires_at: grant.expires_at,
        };
        let domain = b"TcDesk/remember/v2/receipt\0";
        let success = Success {
            destination: "account".into(),
            management_id: Some(receipt.management_id.clone()),
            handle: None,
            receipt: Some(sign(domain, &receipt, &host_secret).unwrap()),
            error: None,
        };
        let mut response = LoginResponse::new();
        response.set_peer_info(PeerInfo {
            username: "u".repeat(64),
            hostname: "h".repeat(64),
            displays: vec![
                DisplayInfo {
                    width: 1280,
                    height: 720,
                    name: "d".repeat(64),
                    ..Default::default()
                };
                2
            ],
            ..Default::default()
        });
        response.remember_v2 = success.encode().unwrap().into();
        message.set_login_response(response);
        let received = message.write_to_bytes().unwrap();
        let decoded = Message::parse_from_bytes(&received).unwrap();
        let reply = Success::parse(&decoded.login_response().remember_v2).unwrap();
        assert!(verify::<Receipt>(domain, &reply.receipt.unwrap(), &host_key).unwrap() == receipt);
        for size in [sent.len(), received.len()] {
            assert!(size <= 4076, "Desktop login record is {size} bytes");
        }
        #[cfg(feature = "transport-v1")]
        {
            use crate::transport_v1::{
                desktop_ingress::{preflight, DesktopPhase, DesktopRole},
                file_scope::Phase,
                file_wire::needs_dispatch,
            };
            preflight(DesktopRole::Host, DesktopPhase::Login, &sent).unwrap();
            preflight(DesktopRole::Viewer, DesktopPhase::Login, &received).unwrap();
            assert!(needs_dispatch(Phase::Login, &received).unwrap());
        }
    }
}
