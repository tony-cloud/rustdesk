use crate::{cli_admin, client::terminal_cli::tty, common, hbbs_http, ui_interface};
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

pub const CLI_ACCOUNT_USAGE: &str = "tcdesk-cli account login|logout|status";
const ISSUER: &str = "cli_account_issuer";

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
    let api = Config::get_option(keys::OPTION_API_SERVER);
    if cli_admin::isolated() {
        if Config::no_register_device() {
            bail!("Account access is disabled by this profile");
        }
        // A profile's rendezvous server must never receive a token from a built-in API.
        return profile_url(
            Config::get_explicit_option(keys::OPTION_API_SERVER).as_deref(),
            &api,
            action,
        );
    }
    let server = common::get_api_server(
        api,
        Config::get_option(keys::OPTION_CUSTOM_RENDEZVOUS_SERVER),
    );
    account_url(&server, action)
}

fn profile_url(saved: Option<&str>, effective: &str, action: &str) -> ResultType<Url> {
    let server = saved
        .filter(|url| !url.is_empty() && *url == effective)
        .context(
            "Set an explicit HTTPS API server with --profile NAME --config before signing in",
        )?;
    account_url(server, action)
}

pub(crate) fn verify_account_issuer() -> ResultType<Url> {
    let token = LocalConfig::get_option("access_token");
    let api = Config::get_option(keys::OPTION_API_SERVER);
    let invalid = || {
        anyhow!("Cannot verify the saved session's server. Run account logout for this profile and sign in again")
    };
    if Config::no_register_device()
        || token.is_empty()
        || LocalConfig::get_cached_explicit_option("access_token").as_ref() != Some(&token)
        || Config::get_explicit_option(keys::OPTION_API_SERVER).as_ref() != Some(&api)
        || LocalConfig::get_option(ISSUER) != api
    {
        return Err(invalid());
    }
    profile_url(
        LocalConfig::get_cached_explicit_option(ISSUER).as_deref(),
        &api,
        "logout",
    )
    .map_err(|_| invalid())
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
    if LocalConfig::get_option(key) != value
        || (cli_admin::isolated()
            && LocalConfig::get_cached_explicit_option(key).as_deref() != Some(value))
    {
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
    if cli_admin::isolated() {
        LocalConfig::reload_explicit_option("access_token")
            .map_err(|_| anyhow!("Could not read the local account settings"))?;
        if !LocalConfig::get_option("access_token").is_empty()
            || LocalConfig::get_cached_explicit_option("access_token")
                .is_some_and(|v| !v.is_empty())
        {
            bail!("Run account logout for this profile before signing in again");
        }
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
    if cli_admin::isolated() {
        // Write the issuer before publishing the token so an interrupted login fails closed.
        save(ISSUER, &Config::get_option(keys::OPTION_API_SERVER))?;
    } else {
        let api = url.as_str().strip_suffix("/api/login").unwrap_or_default();
        common::bind_connection_geo_account(api, token);
    }
    save("access_token", token)?;
    println!("Signed in");
    Ok(0)
}

async fn revoke(token: &str, url: Url) -> ResultType<()> {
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
    let url = if cli_admin::isolated() {
        verify_account_issuer()
    } else {
        endpoint("logout")
    };
    save("access_token", "")?;
    if cli_admin::isolated() {
        save(ISSUER, "")?;
    } else {
        common::bind_connection_geo_account("", "");
    }
    save("user_info", "")?;
    config::Ab::remove();
    config::Group::remove();
    if !token.is_empty() {
        let revoked = match url {
            Ok(url) if !config::is_disable_account() => revoke(&token, url).await.is_ok(),
            _ => false,
        };
        if !revoked {
            bail!("Signed out locally. Could not confirm session revocation on the server");
        }
    }
    println!("Signed out");
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn named_profiles_only_use_the_explicit_api_including_its_port() {
        let api = "https://example.org:21114";
        assert!(profile_url(None, api, "login").is_err());
        assert!(profile_url(None, api, "logout").is_err());
        assert!(profile_url(Some("https://example.org"), api, "logout").is_err());
        assert!(profile_url(Some(api), "https://other.example.org", "logout").is_err());
        for action in ["login", "logout"] {
            assert_eq!(
                profile_url(Some(api), api, action).unwrap().as_str(),
                format!("{api}/api/{action}")
            );
        }
    }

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
