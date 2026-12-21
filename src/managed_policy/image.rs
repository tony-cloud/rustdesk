//! Local preparation of a stopped TcDesk installation for cloning.
use super::store;
use base::config::keys;
use hbb_common::{
    anyhow::{anyhow, ensure, Context},
    rand::Rng,
    sodiumoxide::{self, crypto::sign},
    sysinfo::System,
    toml, ResultType,
};
use std::{env, sync::OnceLock};
use uuid::Uuid;

#[cfg(unix)]
#[path = "image/unix.rs"]
mod profiles;
#[cfg(windows)]
#[path = "image/windows.rs"]
mod profiles;

pub(super) const PREPARING: &[u8] = b"preparing";
pub(super) const READY: &[u8] = b"ready";
static INSTANCE: OnceLock<Vec<u8>> = OnceLock::new();

const REMOVE_FILES: &[&str] = &[
    "TcDesk.toml",
    "TcDesk_local.toml",
    "TcDesk_lan_peers.toml",
    "TcDesk_default.toml",
    "TcDesk_ab",
    "TcDesk_group",
];

pub(crate) fn instance_uuid() -> Option<Vec<u8>> {
    INSTANCE.get().cloned()
}

pub(crate) fn enter() -> bool {
    let mut args = env::args_os().skip(1);
    let first = args.next();
    if first
        .as_deref()
        .is_some_and(|arg| arg == "--prepare-image" || arg == "--register-as-new")
    {
        #[cfg(windows)]
        {
            use windows::Win32::System::Console::{AttachConsole, ATTACH_PARENT_PROCESS};
            if let Err(error) = unsafe { AttachConsole(ATTACH_PARENT_PROCESS) } {
                hbb_common::log::trace!("Image command using existing standard handles: {error}");
            }
        }
        if args.next().is_some() {
            eprintln!("Run the image command by itself.");
            std::process::exit(1);
        }
        if let Err(error) = prepare() {
            eprintln!("TcDesk preparation failed: {error:#}");
            std::process::exit(1);
        }
        if first.as_deref().is_some_and(|arg| arg == "--prepare-image") {
            println!(
                "TcDesk is ready for capture. Shut down now. Start the service only on each clone."
            );
        } else {
            println!("Start the TcDesk service to create a new identity, then approve the new enrollment.");
        }
        return true;
    }
    if store::installed() {
        startup(first.as_deref().is_some_and(|arg| arg == "--service"));
    }
    false
}

pub(crate) fn startup(service: bool) {
    if let Err(error) = initialize(service) {
        eprintln!("TcDesk cannot load its machine identity: {error:#}");
        std::process::exit(1);
    }
}

fn initialize(service: bool) -> ResultType<()> {
    if service && !store::installed() {
        return Ok(());
    }
    let Some(mut marker) = store::image_marker()? else {
        return Ok(());
    };
    if marker == READY && service {
        marker = store::initialize_image_identity()?;
    }
    ensure!(
        marker != PREPARING,
        "Preparation was interrupted. Run --prepare-image again as administrator."
    );
    ensure!(marker != READY, "Start the installed TcDesk service first.");
    let uuid = Uuid::from_slice(&marker).context("Invalid TcDesk instance identity")?;
    ensure!(
        uuid.get_version_num() == 4 && uuid.get_variant() == uuid::Variant::RFC4122,
        "Invalid TcDesk instance identity"
    );
    ensure!(
        *INSTANCE.get_or_init(|| marker.clone()) == marker,
        "TcDesk identity changed during startup"
    );
    Ok(())
}

fn prepare() -> ResultType<()> {
    ensure!(store::installed(), "Run the installed TcDesk application");
    ensure!(
        hbb_common::config::Config::get_preset_password_storage_and_salt()
            .0
            .is_empty(),
        "Use a TcDesk build without a preset remote password"
    );
    store::prepare_image()
}

pub(super) fn require_stopped() -> ResultType<()> {
    #[cfg(windows)]
    ensure!(
        !crate::platform::is_self_service_running(),
        "Stop the TcDesk service first"
    );
    let mut system = System::new();
    system.refresh_processes();
    let current = (std::process::id() as usize).into();
    ensure!(
        system.process(current).is_some(),
        "Cannot check running TcDesk processes"
    );
    let exe = env::current_exe()?;
    for process in system.processes().values() {
        if process.pid() == current {
            continue;
        }
        let name = process.name().to_ascii_lowercase();
        ensure!(
            process.exe() != exe
                && !matches!(name.as_str(), "tcdesk" | "tcdesk.exe" | "rustdesk-cli" | "rustdesk-cli.exe" | "tcdesk-cli" | "tcdesk-cli.exe")
                && !name.starts_with("rustdesk-cli-")
                && !name.starts_with("tcdesk-cli-")
                && !(cfg!(target_os = "macos") && process.exe().parent() == exe.parent()),
            "Stop the TcDesk service and close all TcDesk windows, tray processes and sessions first"
        );
    }
    Ok(())
}

pub(super) fn scrub_profiles() -> ResultType<()> {
    // An automatic restart may have passed the startup guard before PREPARING was durable.
    require_stopped()?;
    profiles::scrub_profiles()
}

fn deployment_config(contents: &[u8]) -> ResultType<String> {
    let mut table: toml::Table = toml::from_str(std::str::from_utf8(contents)?)?;
    table.retain(|key, value| match key {
        "rendezvous_server" => value.is_str(),
        "options" => true,
        _ => false,
    });
    if let Some(options) = table.get_mut("options") {
        let options = options
            .as_table_mut()
            .context("Invalid TcDesk deployment options")?;
        options.retain(|key, value| {
            value.is_str()
                && matches!(
                    key,
                    keys::OPTION_CUSTOM_RENDEZVOUS_SERVER
                        | keys::OPTION_API_SERVER
                        | keys::OPTION_RELAY_SERVER
                        | keys::OPTION_KEY
                        | keys::OPTION_DIRECT_SERVER
                        | keys::OPTION_DIRECT_ACCESS_PORT
                        | keys::OPTION_ALLOW_WEBSOCKET
                        | keys::OPTION_WEBSOCKET_PORT
                        | keys::OPTION_DISABLE_UDP
                        | keys::OPTION_INCOMING_TRANSPORT_PREFERENCE
                        | keys::OPTION_ALLOW_DRM_CAPTURE
                        | "stop-service"
                )
        });
    }
    Ok(toml::to_string_pretty(&table)?)
}

fn fresh_host() -> ResultType<String> {
    sodiumoxide::init().map_err(|_| anyhow!("Failed to initialize TcDesk cryptography"))?;
    let id = hbb_common::rand::thread_rng().gen_range(1_000_000_000..2_000_000_000);
    let (public, secret) = sign::gen_keypair();
    // Config::load migrates a plain initial ID to local encrypted storage.
    #[derive(serde_derive::Serialize)]
    struct Host<'a> {
        id: String,
        key_pair: (&'a [u8], &'a [u8]),
    }

    Ok(toml::to_string(&Host {
        id: id.to_string(),
        key_pair: (&secret.0, &public.0),
    })?)
}

pub(super) fn seed_host() -> ResultType<Vec<u8>> {
    profiles::seed_host(fresh_host()?.as_bytes())?;
    Ok(Uuid::new_v4().as_bytes().to_vec())
}

#[cfg(test)]
mod tests {
    use super::*;
    use hbb_common::config;

    #[test]
    fn cloned_hosts_start_with_distinct_unconfirmed_keys_and_random_ids() {
        let host = || toml::from_str::<config::Config>(&fresh_host().unwrap()).unwrap();
        let a = host();
        let b = host();
        for config in [&a, &b] {
            assert!(!config.is_empty());
            assert!((1_000_000_000..2_000_000_000).contains(&config.id.parse::<i32>().unwrap()));
            let data = serde_json::to_value(config).unwrap();
            assert_eq!(data["key_confirmed"], false);
            assert_eq!(data["password"], "");
        }
        assert_ne!(
            serde_json::to_value(a).unwrap()["key_pair"],
            serde_json::to_value(b).unwrap()["key_pair"]
        );
    }

    #[test]
    fn preparation_keeps_deployment_settings_and_removes_credentials() {
        let clean = deployment_config(
            br#"
unlock_pin = "pin"
trusted_devices = "legacy"
trusted_devices_v2 = { token = "trusted" }
[socks]
password = "proxy"
[options]
custom-rendezvous-server = "server"
key = "public"
stop-service = "Y"
totp = "secret"
access_token = "token"
"#,
        )
        .unwrap();
        let parsed: toml::Table = toml::from_str(&clean).unwrap();
        assert_eq!(parsed.len(), 1);
        let options = parsed["options"].as_table().unwrap();
        assert_eq!(options.len(), 3);
        assert_eq!(options["custom-rendezvous-server"].as_str(), Some("server"));
        assert_eq!(options["key"].as_str(), Some("public"));
        assert_eq!(options["stop-service"].as_str(), Some("Y"));
    }
}
