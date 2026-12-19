use super::{tty, Hash, LoginConfigHandler, PeerInfo};
use hbb_common::{
    anyhow::{ensure, Context},
    bail,
    config::{self, Config, PeerConfig, PeerDisplayOption, PeerInfoSerde},
    sha2::{Digest, Sha256},
    tokio, ResultType,
};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Mode {
    Interactive,
    Remember,
    Saved,
}

pub(super) enum Credential {
    Prompted(String),
    Saved(Vec<u8>),
}

impl Mode {
    pub(super) async fn credential(self, login: &LoginConfigHandler) -> ResultType<Credential> {
        if self != Self::Interactive {
            ensure!(
                !config::is_incoming_only(),
                "Outgoing connections are disabled"
            );
            ensure!(!login.skips_saved_password(), "Password login is required");
        }
        match self {
            Self::Saved => {
                ensure!(
                    login.config.password.len() == 32,
                    "No usable password saved for this ID in the current profile"
                );
                Ok(Credential::Saved(login.config.password.clone()))
            }
            Self::Remember => {
                let password = tty::prompt("RustDesk password to remember: ").await?;
                ensure!(!password.is_empty(), "--remember requires a password");
                Ok(Credential::Prompted(password))
            }
            Self::Interactive => Ok(Credential::Prompted(
                tty::prompt("RustDesk password (Enter to request approval): ").await?,
            )),
        }
    }
}

impl Credential {
    pub(super) fn approval(&self) -> bool {
        matches!(self, Self::Prompted(password) if password.is_empty())
    }

    pub(super) fn answer(self, hash: Hash) -> (Vec<u8>, Vec<u8>) {
        let verifier = match self {
            Self::Prompted(password) if password.is_empty() => return Default::default(),
            Self::Prompted(password) => Sha256::new()
                .chain_update(password)
                .chain_update(hash.salt)
                .finalize()
                .to_vec(),
            Self::Saved(verifier) => verifier,
        };
        let response = Sha256::new()
            .chain_update(&verifier)
            .chain_update(hash.challenge)
            .finalize()
            .to_vec();
        (response, verifier)
    }
}

pub(super) fn check_record(id: &str) -> ResultType<()> {
    let dir = Config::path("peers");
    ensure!(dir.is_absolute(), "Could not locate the peer directory");
    let name = format!("{id}.toml");
    match dir.join(&name).symlink_metadata() {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error.into()),
        Ok(meta) => ensure!(meta.is_file(), "Invalid peer configuration file"),
    }
    // A case-insensitive volume can resolve another ID's record.
    for entry in dir.read_dir()? {
        if entry?.file_name() == name.as_str() {
            // PeerConfig::load silently defaults on invalid TOML. This typed read fails closed.
            PeerConfig::get_trusted_device_v2(id)
                .context("Could not read the peer configuration")?;
            return Ok(());
        }
    }
    bail!("The ID does not exactly match the saved peer")
}

pub(super) async fn remember(id: String, verifier: Vec<u8>, info: &PeerInfo) -> ResultType<()> {
    let info = PeerInfoSerde {
        username: info.username.clone(),
        hostname: info.hostname.clone(),
        platform: info.platform.clone(),
    };
    tokio::task::spawn_blocking(move || {
        check_record(&id)?;
        let mut config = PeerConfig::load(&id);
        config.password = verifier;
        // The desktop recent list discards peers without a platform.
        if config.info.platform.is_empty() {
            ensure!(!info.platform.is_empty(), "Missing host platform");
            config.info = info;
        }
        let seeds = crate::managed_policy::display::Rules::current().explicit_seed_options();
        config.store_preserving_display_with_explicit_seeds(&id, &PeerDisplayOption::ALL, &seeds)
    })
    .await?
    .context("Could not save the host password")
}
