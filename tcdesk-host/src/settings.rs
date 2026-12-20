use hbb_common::{
    anyhow::{anyhow, ensure, Context},
    bail,
    base64::{engine::general_purpose::STANDARD, Engine},
    config::compute_permanent_password_h1,
    directories_next::BaseDirs,
    rand::{thread_rng, Rng},
    sodiumoxide::{crypto::sign, utils::memzero},
    toml,
    uuid::Uuid,
    ResultType,
};
use serde::{Deserialize, Serialize};
use std::{
    env,
    fs::{self, File, OpenOptions},
    io::{self, BufRead, IsTerminal, Read, Write},
    net::{Ipv6Addr, SocketAddr},
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
};

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Settings {
    pub id: String,
    pub uuid: Vec<u8>,
    pub identity: sign::SecretKey,
    pub server: String,
    pub relay: String,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub direct_udp: bool,
    pub key: [u8; 32],
    pub salt: String,
    pub password_h1: [u8; 32],
    pub file_root: Option<PathBuf>,
    pub terminal: bool,
    pub forward: Vec<SocketAddr>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub forward_udp: Vec<SocketAddr>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub kvm: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub kvm_input: bool,
}

fn address(value: &str) -> ResultType<(&str, u16)> {
    let (host, port) = value.rsplit_once(':').context("Use HOST:PORT")?;
    let valid = !host.is_empty()
        && (host
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b".-".contains(&c))
            || host
                .strip_prefix('[')
                .and_then(|h| h.strip_suffix(']'))
                .is_some_and(|h| h.parse::<Ipv6Addr>().is_ok()));
    let port = port.parse::<u16>().context("Invalid port")?;
    ensure!(valid && port != 0, "Invalid server address");
    Ok((host, port))
}

fn private(metadata: &fs::Metadata) -> bool {
    metadata.uid() == unsafe { libc::geteuid() } && metadata.mode() & 0o077 == 0
}

fn check_root_tree(base: &Path, create: bool) -> ResultType<()> {
    // A root service must not follow an override into a user-controlled tree.
    for path in base.ancestors().collect::<Vec<_>>().into_iter().rev() {
        if create && !path.try_exists()? {
            fs::create_dir(path)?;
        }
        let meta = path.symlink_metadata()?;
        ensure!(
            meta.is_dir()
                && meta.uid() == 0
                && (meta.mode() & 0o022 == 0 || meta.mode() & 0o1000 != 0),
            "Use root-owned directories without symlinks or unprotected writes"
        );
    }
    Ok(())
}

fn config_dir(create: bool) -> ResultType<PathBuf> {
    let base = if unsafe { libc::geteuid() } == 0 {
        let base = env::var_os("XDG_CONFIG_HOME")
            .filter(|p| !p.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("/etc"));
        ensure!(base.is_absolute(), "Use an absolute XDG_CONFIG_HOME");
        check_root_tree(&base, create)?;
        base
    } else {
        BaseDirs::new()
            .context("Missing configuration directory")?
            .config_dir()
            .to_owned()
    };
    let dir = base.join("tcdesk-host");
    if create {
        fs::create_dir_all(&dir)?;
    }
    let metadata = dir
        .symlink_metadata()
        .context("Run tcdesk-host init first")?;
    ensure!(
        metadata.is_dir() && private(&metadata),
        "Use an owner-only tcdesk-host directory"
    );
    Ok(dir.canonicalize()?)
}

impl Settings {
    pub fn command(command: &str, args: impl Iterator<Item = String>) -> ResultType<Option<Self>> {
        ensure!(
            matches!(command, "init" | "id" | "run" | "password"),
            "See tcdesk-host --help"
        );
        let dir = config_dir(command == "init")?;
        let path = dir.join("host.toml");
        let mut settings = if command == "init" {
            ensure!(!path.try_exists()?, "Host already initialized");
            Self::new(args)?
        } else {
            ensure!(
                args.count() == 0,
                "Unexpected arguments. See tcdesk-host --help"
            );
            let file = OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
                .open(&path)
                .context("Run tcdesk-host init first")?;
            let meta = file.metadata()?;
            ensure!(
                meta.is_file() && private(&meta) && meta.len() <= 65536,
                "Use a private host.toml file"
            );
            let mut config = String::new();
            file.take(65537).read_to_string(&mut config)?;
            // TOML diagnostics include the source line, which may contain a secret.
            toml::from_str(&config).map_err(|_| anyhow!("Invalid host.toml"))?
        };
        settings.validate(&dir)?;
        if command == "run" {
            ensure!(settings.password_h1 != [0; 32], "Set a host password first");
            return Ok(Some(settings));
        }
        if command != "id" {
            settings.set_password()?;
            settings.save(&path, command == "init")?;
        }
        if command != "password" {
            println!("{}", settings.id);
        }
        Ok(None)
    }

    fn new(mut args: impl Iterator<Item = String>) -> ResultType<Self> {
        let (mut server, mut key, mut relay, mut file_root) = (None, None, None, None);
        let mut direct_udp = None;
        let mut terminal = false;
        let mut forward = Vec::new();
        let mut forward_udp = Vec::new();
        let (mut kvm, mut kvm_input) = (false, false);
        while let Some(arg) = args.next() {
            let mut value = || args.next().context("Missing option value");
            match arg.as_str() {
                "--server" if server.is_none() => server = Some(value()?),
                "--relay" if relay.is_none() => relay = Some(value()?),
                "--direct-udp" if direct_udp.is_none() => direct_udp = Some(true),
                "--relay-only" if direct_udp.is_none() => direct_udp = Some(false),
                "--key" if key.is_none() => {
                    key = Some(
                        STANDARD
                            .decode(value()?)?
                            .try_into()
                            .map_err(|_| anyhow!("Invalid public key"))?,
                    );
                }
                "--file-root" if file_root.is_none() => file_root = Some(PathBuf::from(value()?)),
                "--terminal" if !terminal => terminal = true,
                "--forward" => forward.push(value()?.parse()?),
                "--forward-udp" => forward_udp.push(value()?.parse()?),
                "--kvm" if !kvm => kvm = true,
                "--kvm-input" if !kvm_input => kvm_input = true,
                _ => bail!("Unexpected option. See tcdesk-host --help"),
            }
        }
        let server = server.context("Missing --server")?;
        let relay = match relay {
            Some(relay) => relay,
            None => {
                let (host, port) = address(&server)?;
                format!("{host}:{}", port.checked_add(1).context("Specify --relay")?)
            }
        };
        Ok(Self {
            id: thread_rng()
                .gen_range(100_000_000..1_000_000_000)
                .to_string(),
            uuid: Uuid::new_v4().as_bytes().to_vec(),
            identity: sign::gen_keypair().1,
            server,
            relay,
            direct_udp: direct_udp.unwrap_or(true),
            key: key.context("Missing --key")?,
            salt: Uuid::new_v4().simple().to_string(),
            password_h1: [0; 32],
            file_root,
            terminal,
            forward,
            forward_udp,
            kvm,
            kvm_input,
        })
    }

    fn validate(&self, dir: &Path) -> ResultType<()> {
        address(&self.server)?;
        address(&self.relay)?;
        let seed = sign::Seed::from_slice(&self.identity.0[..sign::SEEDBYTES])
            .context("Invalid host identity")?;
        ensure!(
            self.id.len() == 9
                && self.id.bytes().all(|b| b.is_ascii_digit())
                && self.uuid.len() == 16
                && self.key != [0; 32]
                && sign::keypair_from_seed(&seed).1 == self.identity
                && self.salt.len() == 32,
            "Invalid host identity or server key"
        );
        ensure!(!self.kvm_input || self.kvm, "--kvm-input requires --kvm");
        ensure!(
            !self.kvm || cfg!(all(feature = "kvm", target_os = "linux")),
            "This host was built without hardware KVM support"
        );
        ensure!(
            self.terminal
                || self.file_root.is_some()
                || !self.forward.is_empty()
                || !self.forward_udp.is_empty()
                || self.kvm,
            "Enable at least one service. See tcdesk-host --help"
        );
        ensure!(
            self.forward
                .iter()
                .chain(&self.forward_udp)
                .all(|a| a.ip().is_loopback() && a.port() != 0),
            "Use a loopback IP address and a nonzero port for --forward and --forward-udp"
        );
        if let Some(root) = &self.file_root {
            // A file upload could create a trusted profile before KVM is enabled.
            ensure!(
                !Path::new("/etc/tcdesk/hardware-kvm.toml").starts_with(root),
                "Choose a file directory outside the hardware KVM configuration"
            );
            if unsafe { libc::geteuid() } == 0 {
                check_root_tree(root, false)?;
            }
            let meta = root
                .symlink_metadata()
                .context("Create a dedicated file directory first")?;
            ensure!(
                root.is_absolute()
                    && root.canonicalize()? == *root
                    && meta.is_dir()
                    && private(&meta)
                    && root.parent().is_some()
                    && !dir.starts_with(root)
                    && !root.starts_with(dir),
                "Use a dedicated, private, absolute file directory outside the host configuration"
            );
        }
        Ok(())
    }

    fn set_password(&mut self) -> ResultType<()> {
        let password = if io::stdin().is_terminal() {
            rpassword::read_password_from_tty(Some("New host password: "))?
        } else {
            let mut line = String::new();
            io::stdin().lock().take(131).read_line(&mut line)?;
            if line.ends_with('\n') {
                line.pop();
                if line.ends_with('\r') {
                    line.pop();
                }
            }
            line
        };
        ensure!(
            (16..=128).contains(&password.len())
                && !password.trim().is_empty()
                && !password.chars().any(char::is_control),
            "Use a random password of 16 to 128 bytes"
        );
        self.salt = Uuid::new_v4().simple().to_string();
        self.password_h1 = compute_permanent_password_h1(&password, &self.salt);
        memzero(&mut password.into_bytes());
        Ok(())
    }

    fn save(&self, path: &Path, initial: bool) -> ResultType<()> {
        let temp = path.with_extension(Uuid::new_v4().simple().to_string());
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&temp)?;
        let result = (|| -> ResultType<()> {
            file.write_all(
                toml::to_string(self)
                    .map_err(|_| anyhow!("Cannot serialize host settings"))?
                    .as_bytes(),
            )?;
            file.sync_all()?;
            if initial {
                fs::hard_link(&temp, path)?;
            } else {
                fs::rename(&temp, path)?;
            }
            Ok(())
        })();
        if initial || result.is_err() {
            fs::remove_file(temp)?;
        }
        result?;
        File::open(path.parent().context("Missing host directory")?)?.sync_all()?;
        Ok(())
    }
}

#[cfg(test)]
pub fn test_settings() -> Settings {
    hbb_common::sodiumoxide::init().unwrap();
    let mut settings = Settings::new(
        [
            "--server".into(),
            "127.0.0.1:21116".into(),
            "--key".into(),
            STANDARD.encode(sign::gen_keypair().0),
            "--terminal".into(),
        ]
        .into_iter(),
    )
    .unwrap();
    settings.password_h1 = compute_permanent_password_h1("local test password", &settings.salt);
    settings
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn restart_preserves_identity_and_enabled_services() {
        let settings = test_settings();
        let saved = toml::to_string(&settings).unwrap();
        let loaded: Settings = toml::from_str(&saved).unwrap();
        loaded.validate(Path::new("/unused")).unwrap();
        assert_eq!(loaded.id, settings.id);
        assert_eq!(loaded.identity.public_key(), settings.identity.public_key());
        assert_eq!(loaded.password_h1, settings.password_h1);
        assert_eq!(loaded.relay, "127.0.0.1:21117");
        assert!(loaded.terminal && loaded.file_root.is_none() && loaded.forward.is_empty());
        assert!(loaded.forward_udp.is_empty());
        assert!(loaded.direct_udp);
        assert!(!loaded.kvm && !loaded.kvm_input);
    }

    #[test]
    fn relay_only_survives_restart_and_excludes_other_transport_flags() {
        let key = STANDARD.encode(test_settings().key);
        let parse = |flags: &[&str]| {
            let args = ["--server", "127.0.0.1:21116", "--key", &key, "--terminal"];
            Settings::new(args.iter().chain(flags).map(|s| s.to_string()))
        };
        let settings = parse(&["--relay-only"]).unwrap();
        let saved = toml::to_string(&settings).unwrap();
        let loaded: Settings = toml::from_str(&saved).unwrap();
        assert!(!loaded.direct_udp);
        for first in ["--relay-only", "--direct-udp"] {
            for second in ["--relay-only", "--direct-udp"] {
                assert!(parse(&[first, second]).is_err());
            }
        }
    }

    #[test]
    fn udp_only_hosts_require_explicit_loopback_destinations() {
        let key = STANDARD.encode(test_settings().key);
        let settings = Settings::new(
            [
                "--server",
                "127.0.0.1:21116",
                "--key",
                &key,
                "--direct-udp",
                "--forward-udp",
                "127.0.0.1:53",
                "--forward-udp",
                "[::1]:123",
            ]
            .into_iter()
            .map(String::from),
        )
        .unwrap();
        let mut loaded: Settings = toml::from_str(&toml::to_string(&settings).unwrap()).unwrap();
        loaded.validate(Path::new("/unused")).unwrap();
        assert!(loaded.forward.is_empty());
        assert!(loaded.direct_udp);
        assert_eq!(loaded.forward_udp.len(), 2);
        for invalid in ["0.0.0.0:53", "[::1]:0"] {
            loaded.forward_udp[0] = invalid.parse().unwrap();
            assert!(loaded.validate(Path::new("/unused")).is_err());
        }
    }

    #[test]
    fn file_transfer_cannot_expose_or_create_the_hardware_kvm_profile() {
        let mut settings = test_settings();
        settings.file_root = Some("/etc/tcdesk".into());
        let err = settings.validate(Path::new("/unused")).unwrap_err();
        assert!(err.to_string().contains("hardware KVM configuration"));
    }

    #[test]
    fn hardware_kvm_requires_separate_view_and_input_opt_ins() {
        let key = STANDARD.encode(test_settings().key);
        let parse = |flags: &[&str]| -> ResultType<Settings> {
            let args = ["--server", "127.0.0.1:21116", "--key", &key];
            let settings = Settings::new(args.iter().chain(flags).map(|s| s.to_string()))?;
            settings.validate(Path::new("/unused"))?;
            Ok(settings)
        };
        assert!(parse(&["--terminal", "--kvm-input"]).is_err());
        if cfg!(all(feature = "kvm", target_os = "linux")) {
            assert!(!parse(&["--kvm"]).unwrap().kvm_input);
            let enabled = parse(&["--kvm", "--kvm-input"]).unwrap();
            let loaded: Settings = toml::from_str(&toml::to_string(&enabled).unwrap()).unwrap();
            assert!(loaded.kvm && loaded.kvm_input);
        } else {
            assert!(parse(&["--kvm"]).is_err());
        }
    }
}
