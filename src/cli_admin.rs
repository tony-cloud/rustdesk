use base::config::keys;
use hbb_common::{
    anyhow::{anyhow, ensure, Context},
    config::{self, Config, Config2, LocalConfig},
    ResultType,
};
use std::{
    fs::{self, File, OpenOptions},
    sync::{Once, OnceLock},
};

pub const CLI_ADMIN_USAGE: &str = "tcdesk-cli --build-date | --get-id
tcdesk-cli discover | wol ID
tcdesk-cli --profile NAME --config 'host=HOST[:PORT],key=PUBLIC_KEY,api=https://HOST,relay=HOST'
tcdesk-cli --option custom-rendezvous-server | api-server | relay-server
tcdesk-cli --policy status
API and relay are optional. Use a new profile to change the server host or public key.
Use the installed TcDesk application as an OS administrator to inspect desktop options,
show the machine identity or change machine policy.";

static PROFILE: OnceLock<Option<String>> = OnceLock::new();

pub(crate) fn is_cli() -> bool {
    PROFILE.get().is_some()
}

fn profile_app_name(name: &str) -> ResultType<String> {
    ensure!(
        (1..=32).contains(&name.len()) && name.bytes().all(|b| b.is_ascii_alphanumeric()),
        "Use 1 to 32 ASCII letters or digits for the profile name"
    );
    Ok(format!("TcDesk-CLI-{}", name.to_ascii_lowercase()))
}

pub fn init_cli_profile(name: &str, args: &[String]) -> ResultType<Option<File>> {
    PROFILE
        .set(Some(profile_app_name(name)?))
        .map_err(|_| anyhow!("The CLI profile is already selected"))?;
    init_cli_config();
    #[cfg(windows)]
    if let Ok(server) = crate::platform::get_license_from_exe_name() {
        ensure!(
            server == crate::custom_server::CustomServer::default(),
            "Use a CLI executable without embedded server settings for a separate profile"
        );
    }
    let lock = match args {
        [command, action]
            if command == "--config"
                || (command == "account" && matches!(action.as_str(), "login" | "logout")) =>
        {
            let path = Config::path("account.lock");
            ensure!(path.is_absolute(), "Could not locate the CLI profile");
            fs::create_dir_all(path.parent().context("Invalid profile directory")?)?;
            Some(lock_profile(&path)
                .context("Cannot lock this profile. Wait for other account or server changes to finish and try again")?)
        }
        _ => None,
    };
    let login = matches!(args, [command, action] if command == "account" && action == "login");
    let (session, saved_credentials) = match args {
        [flag, rest @ ..] if matches!(flag.as_str(), "--remember" | "--saved") => (rest, true),
        _ => (args, false),
    };
    if login
        || matches!(session, [command, id, ..]
            if matches!(command.as_str(), "terminal" | "--terminal" | "files" | "forward" | "kvm" | "camera")
                && !crate::client::secure_lan::is_lan_target(id)
                && !crate::is_direct_ip_access(id))
    {
        verify_profile_servers(login || saved_credentials)?;
    }
    Ok(lock)
}

fn verify_profile_servers(require_config: bool) -> ResultType<()> {
    const SERVERS: [&str; 4] = [
        keys::OPTION_CUSTOM_RENDEZVOUS_SERVER,
        keys::OPTION_KEY,
        keys::OPTION_API_SERVER,
        keys::OPTION_RELAY_SERVER,
    ];
    let saved = Config2::get().options;
    let token = LocalConfig::get_option("access_token");
    if !require_config
        && token.is_empty()
        && !saved.contains_key(keys::OPTION_CUSTOM_RENDEZVOUS_SERVER)
    {
        return Ok(());
    }
    if !token.is_empty() {
        crate::cli_account::verify_account_issuer()?;
        // Sessions cache the server and account in separate files. Refuse a
        // server change between those reads without locking a live session.
        let current = config::load_path::<Config2>(Config2::file()).options;
        ensure!(
            SERVERS
                .iter()
                .all(|&key| saved.get(key) == current.get(key)),
            "The profile changed during startup. Try again"
        );
    }
    ensure!(
        SERVERS.iter().all(
            |&key| saved.get(key).map(String::as_str).unwrap_or_default()
                == Config::get_option(key)
        ),
        "A preset overrides the server configured for this profile"
    );
    ensure!(
        saved
            .get(keys::OPTION_CUSTOM_RENDEZVOUS_SERVER)
            .is_some_and(|host| !host.is_empty())
            && saved
                .get(keys::OPTION_KEY)
                .and_then(|key| crate::get_rs_pk(key))
                .is_some(),
        "Use --profile NAME --config to set a server and public key"
    );
    Ok(())
}

// Keep this file in place. Removing a locked file would allow a second process
// to create and lock a different file at the same path.
fn lock_profile(path: &std::path::Path) -> std::io::Result<File> {
    let mut options = OpenOptions::new();
    options.read(true).write(true).create(true).truncate(false);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        options.share_mode(0);
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options
            .mode(0o600)
            .custom_flags(hbb_common::libc::O_NOFOLLOW);
    }
    let file = options.open(path)?;
    #[cfg(unix)]
    {
        use hbb_common::libc;
        use std::os::fd::AsRawFd;
        if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
            return Err(std::io::Error::last_os_error());
        }
    }
    Ok(file)
}

pub(crate) fn init_cli_config() {
    static INIT: Once = Once::new();
    INIT.call_once(|| {
        let profile = PROFILE.get_or_init(|| None);
        crate::common::init_sodium();
        crate::load_custom_client();
        // Config and IPC both derive their paths from the app name on first use.
        if let Some(profile) = profile {
            config::APP_NAME.write().unwrap().clone_from(profile);
        } else if crate::get_app_name() == config::DEFAULT_APP_NAME {
            crate::managed_policy::image::startup(false);
        }
        crate::managed_policy::backend::initialize();
        crate::managed_policy::overlay::initialize();
        crate::platform::managed_service::initialize();
    });
}

pub(crate) fn isolated() -> bool {
    PROFILE.get().is_some_and(|name| name.is_some())
}

pub fn run_cli_admin(args: &[String]) -> Option<ResultType<u8>> {
    let command = args.first()?.as_str();
    match (command, &args[1..]) {
        ("--build-date", []) => {
            println!("{}", crate::BUILD_DATE);
            Some(Ok(0))
        }
        ("--get-id", [])
        | ("discover" | "--discover", [])
        | ("wol" | "--wol", [_])
        | ("--config", [_]) => Some(admin(command, args).map(|()| 0)),
        ("--option", [key])
            if matches!(
                key.as_str(),
                keys::OPTION_CUSTOM_RENDEZVOUS_SERVER
                    | keys::OPTION_API_SERVER
                    | keys::OPTION_RELAY_SERVER
            ) =>
        {
            Some(admin(command, args).map(|()| 0))
        }
        ("--policy", [action, rest @ ..])
            if matches!(
                (action.as_str(), rest),
                (
                    "status" | "identity" | "sync" | "recover" | "unenroll"
                        | "disable-device-password",
                    []
                ) | ("enable-device-password", [] | [_])
                    | ("enroll", [_])
            ) =>
        {
            Some(admin(command, args).map(|()| 0))
        }
        _ => None,
    }
}

fn admin(command: &str, args: &[String]) -> ResultType<()> {
    init_cli_config();
    if command == "--policy" {
        if args.len() == 2 && args[1] == "status" {
            let mut status = crate::managed_policy::status();
            // Effective settings can contain credentials from the local profile.
            if let Some(fields) = status.as_object_mut() {
                fields.retain(|key, _| {
                    matches!(
                        key.as_str(),
                        "scope"
                            | "state"
                            | "revision"
                            | "last_sync"
                            | "managed_password"
                            | "recovery"
                            | "recovery_action"
                    )
                });
            }
            println!("{}", serde_json::to_string_pretty(&status)?);
            return Ok(());
        }
        ensure!(
            !isolated(),
            "Run --policy with the installed TcDesk application"
        );
        return crate::managed_policy::delivery::command(args);
    }
    if matches!(command, "discover" | "--discover" | "wol" | "--wol") {
        ensure!(
            !config::is_incoming_only(),
            "Outgoing connections are disabled"
        );
        if let Some(id) = args.get(1) {
            return wake(id);
        }
        crate::lan::discover()?;
        for peer in config::LanPeers::load().peers {
            if peer.online && crate::is_valid_untrusted_peer_id(&peer.id) {
                println!("{}", peer.id);
            }
        }
        return Ok(());
    }

    #[cfg(windows)]
    let admin = crate::platform::is_elevated(None).unwrap_or(false) || crate::platform::is_root();
    #[cfg(unix)]
    let admin = crate::platform::is_root();
    let installed_admin = !isolated() && crate::platform::is_installed() && admin;
    #[cfg(unix)]
    let _scope = installed_admin.then(crate::ipc::UserMainIpcScope::new);
    if command == "--get-id" {
        let id = crate::ipc::get_id();
        ensure!(
            crate::is_valid_untrusted_peer_id(&id),
            "No valid local ID is available"
        );
        println!("{id}");
        return Ok(());
    }

    let allow = keys::OPTION_ALLOW_COMMAND_LINE_SETTINGS_WHEN_SETTINGS_DISABLED;
    ensure!(
        !config::is_disable_settings()
            || config::option2bool(allow, &crate::get_builtin_option(allow)),
        "Settings are disabled"
    );
    if command == "--config" {
        ensure!(
            isolated(),
            "Select a separate CLI profile with --profile NAME to configure a server"
        );
        return configure(&args[1]);
    }

    let key = args[1].as_str();
    let value = if isolated() {
        Config::get_option(key)
    } else {
        ensure!(
            installed_admin && crate::managed_policy::status()["scope"] == "machine",
            "Use the installed TcDesk application as an administrator to inspect desktop settings"
        );
        crate::ipc::get_options().remove(key).unwrap_or_default()
    };
    if !value.is_empty() {
        validate_address(&value, key == keys::OPTION_API_SERVER)?;
    }
    println!("{value}");
    Ok(())
}

fn validate_address(value: &str, api: bool) -> ResultType<()> {
    let address = if api {
        let host = value
            .strip_prefix("https://")
            .context("The API server must use HTTPS")?;
        host.strip_suffix('/').unwrap_or(host)
    } else {
        value
    };
    ensure!(
        !address.is_empty()
            && !address.contains(['/', '\\', '@', '#', '?', '%', ','])
            && !address
                .chars()
                .any(|ch| ch.is_whitespace() || ch.is_control())
            && !address.ends_with(':')
            && url::Url::parse(&format!("https://{address}"))
                .is_ok_and(|url| url.has_host() && url.port() != Some(0)),
        "Expected a server host and optional port without credentials or a path"
    );
    Ok(())
}

fn parse_server(input: &str) -> ResultType<crate::custom_server::CustomServer> {
    if input.contains("host=") {
        let mut fields = Vec::new();
        for field in input.split(',') {
            let (name, _) = field.split_once('=').context("Expected a server setting")?;
            ensure!(
                matches!(name, "host" | "key" | "api" | "relay") && !fields.contains(&name),
                "Unknown or duplicate server setting"
            );
            fields.push(name);
        }
        ensure!(fields.first() == Some(&"host"), "Put the host first");
    } else {
        ensure!(
            input
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'-' | b'=')),
            "Invalid encoded server configuration"
        );
    }
    let server = crate::custom_server::get_custom_server_from_string(input)
        .map_err(|_| anyhow!("Invalid server configuration"))?;
    validate_address(&server.host, false)?;
    if !server.api.is_empty() {
        validate_address(&server.api, true)?;
    }
    if !server.relay.is_empty() {
        validate_address(&server.relay, false)?;
    }
    ensure!(
        crate::get_rs_pk(&server.key).is_some(),
        "Provide the server's public key"
    );
    Ok(server)
}

fn configure(input: &str) -> ResultType<()> {
    let server = parse_server(input)?;
    for key in ["access_token", "user_info"] {
        LocalConfig::reload_explicit_option(key)?;
        ensure!(
            LocalConfig::get_option(key).is_empty()
                && LocalConfig::get_cached_explicit_option(key)
                    .unwrap_or_default()
                    .is_empty(),
            "Log out of this profile before changing servers"
        );
    }
    let mut profile = Config2::get();
    for (key, value) in [
        (keys::OPTION_CUSTOM_RENDEZVOUS_SERVER, server.host),
        (keys::OPTION_KEY, server.key),
        (keys::OPTION_API_SERVER, server.api),
        (keys::OPTION_RELAY_SERVER, server.relay),
    ] {
        if matches!(
            key,
            keys::OPTION_CUSTOM_RENDEZVOUS_SERVER | keys::OPTION_KEY
        ) {
            ensure!(
                profile
                    .options
                    .get(key)
                    .map_or(true, |stored| stored == &value),
                "Use a new --profile NAME for a different server host or public key"
            );
        }
        ensure!(
            !crate::ui_interface::is_option_fixed(key),
            "Server settings are locked"
        );
        // Keep explicit values even if they match a default in this build.
        profile.options.insert(key.to_owned(), value);
    }
    Config2::set_preserving_stored_keys(profile, &[], &[])?;
    Ok(())
}

fn wake(id: &str) -> ResultType<()> {
    ensure!(
        !id.starts_with('-') && crate::is_valid_untrusted_peer_id(id),
        "Invalid peer ID"
    );
    let peer = config::LanPeers::load()
        .peers
        .into_iter()
        .find(|p| p.id == id)
        .context("No cached LAN peer for this ID. Run discover first")?;
    let interfaces = default_net::get_interfaces();
    let mut sent = false;
    for mac in peer
        .ip_mac
        .values()
        .filter_map(|mac| mac.parse::<wol::MacAddr>().ok())
    {
        for ipv4 in interfaces.iter().flat_map(|i| &i.ipv4) {
            match wol::send_wol(mac, None, Some(ipv4.addr.into())) {
                Ok(()) => sent = true,
                Err(error) => hbb_common::log::trace!("Wake-on-LAN send failed: {error}"),
            }
        }
    }
    ensure!(sent, "Could not send a wake packet to this LAN peer");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn profiles_cannot_select_desktop_or_escape_the_config_directory() {
        assert_eq!(profile_app_name("Home42").unwrap(), "TcDesk-CLI-home42");
        for name in [
            "",
            ".",
            "../TcDesk",
            "C:\\other",
            "--server",
            &"a".repeat(33),
        ] {
            assert!(profile_app_name(name).is_err());
        }
    }

    #[test]
    fn server_addresses_exclude_secrets_and_insecure_api_urls() {
        let settings = "host=example.org,key=AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=";
        assert!(parse_server(settings).is_ok());
        assert!(parse_server(&format!("{settings},password=secret")).is_err());
        assert!(parse_server(&format!("{settings},host=other")).is_err());
        assert!(validate_address("https://api.example.org:8443/", true).is_ok());
        assert!(validate_address("[::1]:21116", false).is_ok());
        for value in [
            "http://example.org",
            "https://name:secret@example.org",
            "https://example.org/?token",
        ] {
            assert!(validate_address(value, true).is_err());
        }
    }

    #[test]
    fn desktop_flags_and_command_line_secrets_are_not_dispatched() {
        for args in [
            vec!["--server"],
            vec!["--password", "secret"],
            vec!["--get-id", "--install"],
            vec!["--option", "key"],
            vec!["--option", "key", "secret"],
            vec!["--policy", "status", "--install"],
        ] {
            assert!(
                run_cli_admin(&args.into_iter().map(str::to_owned).collect::<Vec<_>>()).is_none()
            );
        }
    }

    #[test]
    fn account_updates_exclude_concurrent_server_changes_until_exit() {
        let path = std::env::temp_dir().join(format!("tcdesk-account-{}", uuid::Uuid::new_v4()));
        let first = lock_profile(&path).unwrap();
        assert!(lock_profile(&path).is_err());
        drop(first);
        drop(lock_profile(&path).unwrap());
        fs::remove_file(path).unwrap();
    }
}
