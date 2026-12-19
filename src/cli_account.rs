use crate::{client::terminal_cli::tty, common, hbbs_http, ui_interface};
use base::config::keys;
use hbb_common::{
    anyhow::{anyhow, Context},
    bail,
    config::{self, Config, LocalConfig},
    ResultType,
};
use reqwest::{Client, StatusCode};
use serde_json::{json, Value};
use url::Url;

pub const CLI_ACCOUNT_USAGE: &str = "rustdesk-cli account login|logout|status";

pub async fn run_cli_account(args: &[String]) -> Option<ResultType<u8>> {
    if args.first()?.as_str() != "account" {
        return None;
    }
    Some(match &args[1..] {
        [command] if command == "login" => login().await,
        [command] if command == "logout" => logout().await,
        [command] if command == "status" => {
            if LocalConfig::get_option("access_token").is_empty() {
                println!("No saved account session");
            } else {
                println!("Account session saved locally");
            }
            Ok(0)
        }
        _ => {
            eprintln!("{CLI_ACCOUNT_USAGE}");
            Ok(2)
        }
    })
}

fn endpoint(action: &str) -> ResultType<Url> {
    let server = common::get_api_server(
        Config::get_option(keys::OPTION_API_SERVER),
        Config::get_option(keys::OPTION_CUSTOM_RENDEZVOUS_SERVER),
    );
    account_url(&server, action)
}

fn account_url(server: &str, action: &str) -> ResultType<Url> {
    let mut url = Url::parse(server)
        .ok()
        .filter(|url| {
            url.scheme() == "https"
                && url.has_host()
                && url.username().is_empty()
                && url.password().is_none()
                && url.query().is_none()
                && url.fragment().is_none()
        })
        .context("Configure an HTTPS API server without embedded credentials, query or fragment")?;
    url.path_segments_mut()
        .map_err(|_| anyhow!("Invalid API server address"))?
        .pop_if_empty()
        .extend(["api", action]);
    Ok(url)
}

fn client() -> ResultType<Client> {
    // This client honors the configured proxy and never follows redirects or relaxes TLS.
    hbbs_http::create_release_check_client()
        .map_err(|_| anyhow!("Could not initialize the HTTPS client"))
}

fn save(key: &str, value: &str) -> ResultType<()> {
    LocalConfig::set_explicit_option(key.into(), value.into())
        .map_err(|_| anyhow!("Could not save the local account settings"))?;
    if LocalConfig::get_option(key) != value {
        bail!("The profile prevents changes to account settings");
    }
    Ok(())
}

async fn request_login(client: &Client, url: &Url, body: &Value) -> ResultType<Value> {
    let response = client
        .post(url.clone())
        .json(body)
        .send()
        .await
        .map_err(|_| anyhow!("Could not connect securely to the account server"))?;
    if response.status() != StatusCode::OK {
        bail!(
            "Account sign-in failed (HTTP {})",
            response.status().as_u16()
        );
    }
    let reply: Value = response
        .json()
        .await
        .map_err(|_| anyhow!("Invalid account response"))?;
    if !reply["error"].is_null() {
        bail!("Account sign-in failed");
    }
    Ok(reply)
}

fn challenge(reply: &Value) -> ResultType<bool> {
    match &reply["tfa_type"] {
        Value::Null => Ok(false),
        Value::String(kind) if kind == "email_check" => Ok(false),
        Value::String(kind) if kind == "tfa_check" => Ok(true),
        _ => bail!("Unsupported account verification method"),
    }
}

fn session(reply: &Value) -> ResultType<(&str, Value)> {
    if reply["type"] != "access_token" {
        bail!("Unsupported account sign-in response");
    }
    let token = reply["access_token"]
        .as_str()
        .filter(|v| !v.is_empty() && v.bytes().all(|b| b.is_ascii_graphic()))
        .context("Invalid account token")?;
    let user = &reply["user"];
    let name = user["name"]
        .as_str()
        .filter(|v| !v.is_empty())
        .context("Missing account name")?;
    let cached = json!({
        "name": name,
        "display_name": user["display_name"].as_str().unwrap_or_default(),
        "avatar": user["avatar"].as_str().unwrap_or_default(),
        "status": user["status"].as_i64().unwrap_or(1),
    });
    Ok((token, cached))
}

async fn login() -> ResultType<u8> {
    if config::is_disable_account()
        || common::get_builtin_option(keys::OPTION_HIDE_ACCOUNT_PASSWORD_LOGIN) == "Y"
    {
        bail!("Account password sign-in is disabled by this profile");
    }
    let url = endpoint("login")?;
    let client = client()?;
    tty::size()?;
    eprintln!("Sign in to {}", url.origin().ascii_serialization());
    let username = tty::prompt("Account username (hidden): ").await?;
    let password = tty::prompt("Account password: ").await?;
    if username.trim().is_empty() || password.is_empty() {
        bail!("Enter your account username and password");
    }
    let id = Config::get_id();
    let uuid = ui_interface::get_uuid();
    let device = ui_interface::get_login_device_info();
    let mut reply = request_login(
        &client,
        &url,
        &json!({
            "type": "account", "username": username, "password": password,
            "id": id, "uuid": uuid, "deviceInfo": device, "autoLogin": true,
        }),
    )
    .await?;
    if reply["type"] == "email_check" {
        let authenticator = challenge(&reply)?;
        let code = tty::prompt(if authenticator {
            "Authenticator code: "
        } else {
            "Email verification code: "
        })
        .await?;
        if code.is_empty() {
            bail!("Enter the verification code");
        }
        // Both challenges use email_code. Authenticator codes also go in tfaCode.
        let mut body = json!({
            "type": "email_code", "username": reply["user"]["name"].as_str().unwrap_or(&username),
            "verificationCode": code, "id": id, "uuid": uuid, "deviceInfo": device,
            "autoLogin": true,
        });
        if let Some(secret) = reply["secret"].as_str() {
            body["secret"] = secret.into();
        }
        if authenticator {
            body["tfaCode"] = code.into();
        }
        reply = request_login(&client, &url, &body).await?;
    }
    let (token, user) = session(&reply)?;
    save("user_info", &user.to_string())?;
    save("access_token", token)?;
    println!("Signed in");
    Ok(0)
}

async fn revoke(token: &str) -> ResultType<()> {
    let url = endpoint("logout")?;
    let response = client()?
        .post(url)
        .bearer_auth(token)
        .json(&json!({"id": Config::get_id(), "uuid": ui_interface::get_uuid()}))
        .send()
        .await?;
    if !response.status().is_success() || !response.json::<Value>().await?["error"].is_null() {
        bail!("Logout failed");
    }
    Ok(())
}

async fn logout() -> ResultType<u8> {
    let token = LocalConfig::get_option("access_token");
    save("access_token", "")?;
    save("user_info", "")?;
    config::Ab::remove();
    config::Group::remove();
    if !token.is_empty() && (config::is_disable_account() || revoke(&token).await.is_err()) {
        bail!("Signed out locally. Could not confirm session revocation on the server");
    }
    println!("Signed out");
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn account_requests_require_https_and_preserve_the_api_prefix() {
        for server in [
            "http://example.org",
            "https://",
            "https://user:secret@example.org",
            "https://example.org?token=secret",
            "https://example.org/#secret",
        ] {
            assert!(account_url(server, "login").is_err());
        }
        assert_eq!(
            account_url("https://example.org/prefix/", "login")
                .unwrap()
                .as_str(),
            "https://example.org/prefix/api/login"
        );
    }

    #[test]
    fn only_a_token_response_can_create_a_session_and_cache_public_user_fields() {
        let mut reply = json!({
            "type": "access_token", "access_token": "session",
            "user": {"name": "user", "email": "private", "admin": false},
        });
        assert_eq!(
            session(&reply).unwrap(),
            (
                "session",
                json!({"name": "user", "display_name": "", "avatar": "", "status": 1})
            )
        );
        reply["type"] = "email_check".into();
        assert!(session(&reply).is_err());
        assert!(!challenge(&reply).unwrap());
        reply["tfa_type"] = "tfa_check".into();
        assert!(challenge(&reply).unwrap());
        reply["tfa_type"] = "unknown".into();
        assert!(challenge(&reply).is_err());
    }
}
