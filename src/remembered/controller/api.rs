use super::{now, Target};
use crate::{
    hbbs_http,
    remembered::{self, ControllerProof, Grant, Signed},
};
use base::config::keys;
use hbb_common::{
    anyhow::{anyhow, ensure, Context},
    config::{self, Config, LocalConfig},
    ResultType,
};
use reqwest::StatusCode;
use serde::de::DeserializeOwned;
use serde_derive::Deserialize;
use serde_json::{json, Value};
use url::Url;

pub(crate) const EXPIRED: &str = "Sign in again to use your account";

pub(super) fn issuer(authority: &str) -> ResultType<String> {
    let origin = configured_issuer()?;
    ensure!(origin == authority, "The host uses a different account server");
    Ok(origin)
}

pub(super) fn configured_issuer() -> ResultType<String> {
    let configured = crate::get_api_server(
        Config::get_option(keys::OPTION_API_SERVER),
        Config::get_option(keys::OPTION_CUSTOM_RENDEZVOUS_SERVER),
    );
    let url = Url::parse(&configured).context("Configure the host's HTTPS API server")?;
    let origin = url.origin().ascii_serialization();
    ensure!(
        url.scheme() == "https"
            && url.username().is_empty()
            && url.password().is_none()
            && url.path() == "/"
            && url.query().is_none()
            && url.fragment().is_none(),
        "The host uses a different account server"
    );
    Ok(origin)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Managed {
    grant: Option<Signed>,
}

pub(super) async fn managed(
    authority: &str,
    token: &str,
    proof: &ControllerProof,
) -> ResultType<Option<Signed>> {
    // Saved-login discovery can already take 15 seconds of the host's 30-second login window.
    let result: Managed = hbb_common::tokio::time::timeout(
        std::time::Duration::from_secs(5),
        post(
            authority,
            "account",
            Some(token),
            json!({"operation":"managed","proof":proof}),
        ),
    )
    .await??;
    Ok(result.grant)
}

pub(super) fn current_account() -> ResultType<Option<String>> {
    if config::is_disable_account() || Config::no_register_device() {
        return Ok(None);
    }
    LocalConfig::reload_explicit_option("access_token")?;
    let token = LocalConfig::get_option("access_token");
    if token.is_empty() {
        return Ok(None);
    }
    #[cfg(any(windows, target_os = "linux", target_os = "macos"))]
    if crate::cli_admin::isolated() {
        crate::cli_account::verify_account_issuer()?;
    }
    Ok(Some(token))
}

async fn post<T: DeserializeOwned>(
    authority: &str,
    route: &str,
    token: Option<&str>,
    body: Value,
) -> ResultType<T> {
    let origin = issuer(authority)?;
    let client = hbbs_http::create_release_check_client()?;
    let mut request = client
        .post(format!("{origin}/api/policy/v2/remembered/{route}"))
        .json(&body);
    if let Some(token) = token {
        ensure!(
            current_account()?.as_deref() == Some(token),
            "The signed-in account changed"
        );
        request = request.bearer_auth(token);
    }
    let mut response = request
        .send()
        .await
        .map_err(|_| anyhow!("The account server is unavailable"))?;
    if let Some(token) = token {
        ensure!(
            current_account()?.as_deref() == Some(token),
            "The signed-in account changed"
        );
        if response.status() == StatusCode::UNAUTHORIZED {
            LocalConfig::set_explicit_option("access_token".into(), String::new())?;
            LocalConfig::set_explicit_option("user_info".into(), String::new())?;
            config::Ab::remove();
            config::Group::remove();
            return Err(anyhow!(EXPIRED));
        }
    }
    ensure!(
        response.status() == StatusCode::OK,
        "The server declined this remembered connection (HTTP {})",
        response.status().as_u16()
    );
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await? {
        ensure!(
            bytes.len() + chunk.len() <= 32768,
            "Oversized account response"
        );
        bytes.extend_from_slice(&chunk);
    }
    serde_json::from_slice(&bytes).map_err(|_| anyhow!("Invalid account response"))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Eligibility {
    pub eligible: bool,
    pub saved: bool,
    pub management_id: Option<String>,
}

pub(super) async fn eligible(target: &Target, token: &str) -> ResultType<Eligibility> {
    let offer = &target.offer;
    let result: Eligibility = post(
        target.authority()?,
        "account",
        Some(token),
        json!({
            "operation":"eligible", "peer_guid":offer.peer_guid, "peer_id":offer.peer_id,
            "peer_public_key":offer.peer_public_key, "mode":target.mode, "scope":target.scope,
        }),
    )
    .await?;
    ensure!(
        result.saved == result.management_id.is_some() && (!result.saved || result.eligible),
        "Invalid remembered connection status"
    );
    Ok(result)
}

pub(super) async fn grant(
    target: &Target,
    token: &str,
    proof: &ControllerProof,
    management_id: Option<&str>,
) -> ResultType<(Signed, String)> {
    let authority = target.authority()?;
    let signed: Signed = post(
        authority,
        "account",
        Some(token),
        json!({"operation":"grant","proof":proof}),
    )
    .await?;
    // The controller uses its configured HTTPS issuer. The enrolled host independently
    // verifies the authority signature against its pinned key before admission.
    let grant: Grant = remembered::parse(&remembered::payload(&signed)?)?;
    let time = now()?;
    ensure!(
        grant.authority == authority
            && grant.attempt_hash == remembered::payload_hash(&proof.attempt)?
            && grant.management_id.as_deref() == management_id
            && grant.source.is_some() == management_id.is_some()
            && remembered::valid_uuid(&grant.user_guid)
            && grant.expires_at > time
            && grant.expires_at <= time + 30,
        "The account grant does not match this connection"
    );
    Ok((signed, grant.user_guid))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Issued {
    management_id: String,
}

pub(super) async fn issue(
    target: &Target,
    token: &str,
    receipt: &Signed,
    proof: &ControllerProof,
    signature: String,
) -> ResultType<String> {
    let result: Issued = post(
        target.authority()?,
        "account",
        Some(token),
        json!({"operation":"issue","proof":proof,"receipt":receipt,"signature":signature}),
    )
    .await?;
    Ok(result.management_id)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Forgotten {
    revoked: bool,
}

pub(super) async fn forget_account(authority: &str, token: &str, id: &str) -> ResultType<()> {
    let result: Forgotten = post(
        authority,
        "account",
        Some(token),
        json!({"operation":"forget","management_id":id}),
    )
    .await?;
    ensure!(
        result.revoked,
        "The server could not confirm account revocation"
    );
    Ok(())
}

pub(super) async fn forget_client(authority: &str, signed: &Signed) -> ResultType<()> {
    let result: Forgotten = post(authority, "forget", None, json!(signed)).await?;
    ensure!(
        result.revoked,
        "The server could not confirm device revocation"
    );
    Ok(())
}
