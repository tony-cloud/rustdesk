use super::{
    commands::Command,
    credentials::{self, Credential, Mode},
    files, forward, media, receive, secure_lan, two_factor_code, Cli, Client, Interface,
    LoginConfigHandler, Trust,
};
use crate::{
    client::{hc_connection, PortForwardMode, LOGIN_MSG_NO_PASSWORD_ACCESS, REQUIRE_2FA},
    remembered::controller::{ManagedAccount, DENIED},
};
use base::message_proto::{
    login_response, message, Auth2FA, Message, Misc, PeerInfo, PortForwardTarget,
};
use hbb_common::{
    anyhow::Context,
    bail,
    config::{LocalConfig, READ_TIMEOUT},
    rendezvous_proto::ConnType,
    tokio, ResultType, Stream,
};
use std::{
    future::Future,
    io,
    sync::{Arc, RwLock},
};

#[cfg(unix)]
pub(super) async fn terminated() -> io::Result<()> {
    use tokio::signal::unix::{signal, SignalKind};
    let mut term = signal(SignalKind::terminate())?;
    let mut hup = signal(SignalKind::hangup())?;
    tokio::select! {
        _ = term.recv() => Ok(()),
        _ = hup.recv() => Ok(()),
        result = tokio::signal::ctrl_c() => result,
    }
}

#[cfg(windows)]
pub(super) async fn terminated() -> io::Result<()> {
    tokio::signal::ctrl_c().await
}

pub(super) fn interruptible<T>(
    job: impl Future<Output = ResultType<T>>,
) -> impl Future<Output = ResultType<T>> {
    // Box before the async block captures the session. Keeping it inline in
    // the dispatcher and select! can overflow the Windows main thread stack.
    let job = Box::pin(job);
    async move {
        tokio::select! {
            biased;
            result = terminated() => {
                result?;
                bail!("Interrupted");
            }
            result = job => result,
        }
    }
}

fn login_config(id: &str, command: &Command) -> ResultType<LoginConfigHandler> {
    let kind = match command {
        Command::Terminal => return Ok(super::login_config(id, false)),
        Command::Files(_) => ConnType::FILE_TRANSFER,
        Command::Forward(_) => ConnType::PORT_FORWARD,
        Command::Media(_) => ConnType::VIEW_CAMERA,
    };
    let mut login = LoginConfigHandler::default();
    login.initialize(id.to_owned(), kind, None, false, None, None, None, "");
    match command {
        Command::Terminal | Command::Files(_) => {}
        Command::Forward(rules) => {
            let mappings = &rules.mappings;
            login.port_forward_transport = rules.transport.clone();
            let first = mappings.first().context("Missing forwarding target")?;
            login.port_forward = (first.host.clone(), first.port);
            login.port_forward_mode = if mappings.len() > 1 || first.udp {
                for mapping in mappings {
                    let target = PortForwardTarget {
                        host: mapping.host.clone(),
                        port: mapping.port,
                        udp: mapping.udp,
                        ..Default::default()
                    };
                    if !login.port_forward_targets.contains(&target) {
                        login.port_forward_targets.push(target);
                    }
                }
                PortForwardMode::MultiTarget
            } else {
                PortForwardMode::Multiplex
            };
        }
        Command::Media(mode) => mode.prepare(&mut login)?,
    }
    Ok(login)
}

fn login_message(login: &LoginConfigHandler, response: Vec<u8>, mode: Mode) -> Message {
    // Keep the KVM target and the trust preference for a possible manual login.
    let mut message = login.create_login_msg(String::new(), String::new(), response);
    if message.login_request().password.is_empty() || mode == Mode::Saved {
        message.mut_login_request().hwid.clear();
    }
    // Client::start may reload the GUI's saved directory while updating direct failures.
    match login.conn_type {
        ConnType::FILE_TRANSFER => {
            let transfer = message.mut_login_request().mut_file_transfer();
            transfer.dir.clear();
            transfer.show_hidden = true;
        }
        ConnType::VIEW_CAMERA => media::configure(message.mut_login_request()),
        _ => {}
    }
    message
}

enum Login {
    Managed(ManagedAccount),
    Credential(Credential),
    Lan,
}

async fn authenticate(
    peer: &mut Stream,
    cli: &Cli,
    mut trust: Trust,
    mode: Mode,
    password: Login,
) -> ResultType<Option<PeerInfo>> {
    let mut password = Some(password);
    let mut managed = false;
    loop {
        match receive(peer).await? {
            Some(message::Union::Hash(hash)) => {
                let pass = match password.take().context("Repeated login challenge")? {
                    Login::Credential(pass) => pass,
                    Login::Lan => credentials::prompt().await?,
                    Login::Managed(account) => {
                        let mut message = login_message(&cli.0.read().unwrap(), Vec::new(), mode);
                        if trust.remembered.managed(account, &hash.challenge, &mut message).await {
                            peer.send(&message).await?;
                            managed = true;
                            continue;
                        }
                        let pass = credentials::prompt().await?;
                        if pass.approval() {
                            trust = Trust::default();
                        }
                        pass
                    }
                };
                let response = pass.answer(&hash);
                let mut message = login_message(&cli.0.read().unwrap(), response, mode);
                if mode != Mode::Interactive {
                    if let Err(error) = trust.remembered.cli(
                        &hash.challenge, &mut message, mode == Mode::Saved,
                    ).await {
                        if mode == Mode::Saved {
                            return Err(error);
                        }
                        eprintln!("Could not remember this connection: {error}");
                    }
                }
                peer.send(&trust.login(message).await?).await?;
            }
            Some(message::Union::LoginResponse(response)) if password.is_none() => {
                // The host closes on admission denial. Never retry after accepting peer info.
                if managed && response.error() == DENIED {
                    return Ok(None);
                }
                match trust.respond(response, cli).await.union {
                    Some(login_response::Union::PeerInfo(info)) => {
                        if mode == Mode::Remember {
                            if let Err(error) = cli.0.read().unwrap().remembered.print_reference() {
                                eprintln!("Could not print the forget reference: {error}");
                            }
                            if let Err(error) = credentials::save_recent(cli.get_id(), &info).await {
                                eprintln!("Could not update recent connections: {error}");
                            }
                        }
                        return Ok(Some(info));
                    }
                    Some(login_response::Union::Error(error)) => match error.as_str() {
                        LOGIN_MSG_NO_PASSWORD_ACCESS if mode == Mode::Interactive => {
                            eprintln!("Waiting for host approval...")
                        }
                        LOGIN_MSG_NO_PASSWORD_ACCESS => bail!("Host approval is required"),
                        REQUIRE_2FA if mode == Mode::Saved => {
                            bail!("Two-factor authentication is required")
                        }
                        REQUIRE_2FA => {
                            let mut message = Message::new();
                            message.set_auth_2fa(Auth2FA {
                                code: two_factor_code(peer).await?,
                                ..Default::default()
                            });
                            peer.send(&trust.outgoing(message)).await?;
                        }
                        _ => bail!("Login failed: {error:?}"),
                    },
                    _ => bail!("Invalid login response"),
                }
            }
            _ => {}
        }
    }
}

pub(super) async fn run(id: &str, command: Command, mode: Mode) -> ResultType<u8> {
    let lan = secure_lan::is_lan_target(id);
    let account = if !lan && mode == Mode::Interactive {
        ManagedAccount::current()
    } else {
        None
    };
    let connect = |account: Option<ManagedAccount>| interruptible(async {
        if mode != Mode::Interactive {
            let id = id.to_owned();
            tokio::task::spawn_blocking(move || credentials::check_record(&id)).await??;
        }
        let login = login_config(id, &command)?;
        let password = match account {
            Some(account) => Login::Managed(account),
            None if lan => Login::Lan,
            None => Login::Credential(mode.credential(&login).await?),
        };
        let kind = login.conn_type;
        let cli = Cli(Arc::new(RwLock::new(login)));
        let (key, token) = if lan {
            Default::default()
        } else {
            (crate::get_key(false).await, LocalConfig::get_option("access_token"))
        };
        let ((mut peer, direct, pk, kcp, transport), (feedback, server)) =
            Client::start(id, &key, &token, kind, cli.clone()).await?;
        if !peer.is_secured() || pk.is_none() {
            bail!("Could not establish a verified encrypted connection to the host");
        }
        if matches!(command, Command::Forward(_)) {
            eprintln!("Forward transport: {transport}");
        }
        cli.update_direct(Some(direct));
        let heartbeat = hc_connection(feedback, server, &token).await;
        peer.set_send_timeout(READ_TIMEOUT);
        let mut trust = if matches!(command, Command::Terminal) {
            super::prepare_login(
                &mut cli.0.write().unwrap(),
                lan || mode == Mode::Saved,
                pk.as_deref(),
            )?
        } else if lan
            || mode == Mode::Saved
            || matches!(&password, Login::Credential(pass) if pass.approval())
        {
            Trust::default()
        } else {
            Trust::new(&cli.0.read().unwrap(), true, pk.as_deref())?
        };
        if mode != Mode::Interactive {
            trust.remembered = crate::remembered::controller::Session::authenticated(
                id, pk.as_deref().context("Missing host key")?,
            );
        }
        let Some(info) = authenticate(&mut peer, &cli, trust, mode, password).await? else {
            return Ok(None);
        };
        if matches!(
            &command,
            Command::Files(_) | Command::Media(media::Media::Camera)
        ) && !info.windows_sessions.sessions.is_empty()
        {
            // The Windows host waits for confirmation before sending files or camera frames.
            let mut misc = Misc::new();
            misc.set_selected_sid(info.windows_sessions.current_sid);
            let mut message = Message::new();
            message.set_misc(misc);
            peer.send(&message).await?;
        }
        Ok(Some((peer, info, cli, kcp, heartbeat)))
    });
    let (mut peer, info, cli, kcp, _heartbeat) = match connect(account).await? {
        Some(session) => session,
        None => connect(None).await?.context(DENIED)?,
    };

    match command {
        Command::Terminal => {
            if !info.features.terminal {
                bail!("The host does not support terminals. Use RustDesk 1.4.1 or later with terminal access enabled");
            }
            return interruptible(super::shell(&mut peer)).await;
        }
        Command::Files(command) => interruptible(files::run(&mut peer, &info, command)).await,
        Command::Forward(rules) => interruptible(forward::run(peer, kcp, &info, rules, cli)).await,
        Command::Media(mode) => media::run(&mut peer, &info, mode).await,
    }?;
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn legacy_hosts_accept_manual_passwords_without_saving_or_reusing_them() {
        use base::message_proto::{Hash, LoginResponse};
        use hbb_common::{
            config::{Config, PeerConfig},
            protobuf::Message as _,
            sha2::{Digest, Sha256},
            tcp::FramedStream,
        };
        use std::{env, fs, path::PathBuf, process};

        // Profile selection and config caches are process-wide.
        const TEMP: &str = "RUSTDESK_CLI_TEST_HOME";
        let Some(dir) = env::var_os(TEMP).map(PathBuf::from) else {
            let test = std::thread::current().name().unwrap().to_owned();
            tokio::task::spawn_blocking(move || {
                let dir = env::temp_dir().join(uuid::Uuid::new_v4().to_string());
                fs::create_dir(&dir).unwrap();
                let result = process::Command::new(env::current_exe().unwrap())
                    .args(["--exact", &test])
                    .env(TEMP, &dir)
                    .env("HOME", &dir)
                    .env("XDG_CONFIG_HOME", &dir)
                    .status();
                fs::remove_dir_all(dir).unwrap();
                assert!(result.unwrap().success());
            })
            .await
            .unwrap();
            return;
        };
        #[cfg(windows)]
        {
            *hbb_common::config::APP_NAME.write().unwrap() =
                dir.join("desktop").to_string_lossy().into_owned();
        }
        assert!(Config::path("peers").starts_with(&dir));
        crate::common::init_sodium();
        let id = "123456789";
        let login = || login_config(id, &Command::Terminal).unwrap();
        credentials::check_record(id).unwrap();
        let mut gui = PeerConfig::default();
        gui.password = vec![9; 32];
        gui.options.insert("trust-this-device".into(), "Y".into());
        gui.view_style = "adaptive".into();
        gui.store(id);
        PeerConfig::set_trusted_device_v2(id, "opaque".into(), Default::default()).unwrap();
        for (mode, error) in [
            (Mode::Remember, LOGIN_MSG_NO_PASSWORD_ACCESS),
            (Mode::Remember, "Wrong Password"),
            (Mode::Remember, ""),
            (Mode::Saved, ""),
        ] {
            let login = login();
            let password = match mode {
                Mode::Saved => mode.credential(&login).await.unwrap(),
                _ => Credential::Prompted("synthetic".into()),
            };
            let cli = Cli(Arc::new(RwLock::new(login)));
            let (a, b) = tokio::io::duplex(8192);
            let addr = "127.0.0.1:0".parse().unwrap();
            let mut peer = Stream::Tcp(FramedStream::from(a, addr));
            let mut host = FramedStream::from(b, addr);
            let challenge = uuid::Uuid::new_v4().to_string();
            let mut packet = Message::new();
            packet.set_hash(Hash {
                salt: "salt".into(),
                challenge: challenge.clone(),
                ..Default::default()
            });
            host.send(&packet).await.unwrap();
            let mut response = LoginResponse::new();
            if !error.is_empty() {
                response.set_error(error.into());
                packet.set_login_response(response.clone());
                host.send(&packet).await.unwrap();
            }
            response.set_peer_info(PeerInfo {
                platform: "Linux".into(),
                ..Default::default()
            });
            packet.set_login_response(response);
            host.send(&packet).await.unwrap();
            let result = authenticate(&mut peer, &cli, Trust::default(), mode, Login::Credential(password)).await;
            if mode == Mode::Saved {
                assert!(result.unwrap_err().to_string().contains("does not support"));
                assert!(host.next_timeout(50).await.is_none());
                continue;
            }
            assert_eq!(result.is_ok(), error.is_empty());
            let bytes = host.next_timeout(3000).await.unwrap().unwrap();
            let request = Message::parse_from_bytes(&bytes).unwrap();
            let request = request.login_request();
            let entered = Sha256::digest(b"syntheticsalt").to_vec();
            let expected = Sha256::new()
                .chain_update(&entered)
                .chain_update(challenge)
                .finalize();
            assert!(request.password.as_ref() == &expected[..]);
            assert!(request.remember_v2.is_empty());
            let stored = PeerConfig::load(id);
            assert_eq!(stored.password, gui.password);
            assert_eq!(stored.view_style, "adaptive");
            assert!(PeerConfig::get_trusted_device_v2(id).unwrap() == "opaque");
        }
        assert_eq!(PeerConfig::peers(Some(vec![id.into()])).len(), 1);
        let peers = Config::path("peers");
        fs::write(peers.join("Mixed.toml"), "").unwrap();
        assert_eq!(
            credentials::check_record("mixed").is_err(),
            peers.join("mixed.toml").exists()
        );
        fs::write(peers.join("broken.toml"), "trusted_device_v2 = 1").unwrap();
        assert!(credentials::check_record("broken").is_err());
        #[cfg(unix)]
        crate::cli_admin::init_cli_profile("isolated", &[]).unwrap();
        #[cfg(windows)]
        {
            *hbb_common::config::APP_NAME.write().unwrap() =
                dir.join("isolated").to_string_lossy().into_owned();
        }
        assert!(Config::path("peers").starts_with(&dir));
        assert!(login().config.password.is_empty());
    }

    #[test]
    fn file_and_forward_logins_request_only_the_selected_service() {
        let id = format!("cli-{}", uuid::Uuid::new_v4());
        let files = Command::Files(files::Command::List(String::new()));
        let mut login = login_config(&id, &files).unwrap();
        login.config.info.username = "user".into();
        login
            .config
            .options
            .insert("remote_dir".into(), r#"{"user":"/saved"}"#.into());
        login.config.options.remove("remote_show_hidden");
        let message = login_message(&mut login, vec![1; 32], Mode::Interactive);
        let request = message.login_request();
        assert!(request.has_file_transfer() && request.file_transfer().dir.is_empty());
        assert!(request.file_transfer().show_hidden && request.option.is_none());
        assert_eq!(request.password.len(), 32);

        let mappings = ["10001", "localhost", "22", "10002", "localhost", "80"];
        let command = Command::Forward(forward::parse(&mappings.map(String::from)).unwrap());
        let mut login = login_config(&id, &command).unwrap();
        let message = login_message(&mut login, Vec::new(), Mode::Interactive);
        let request = message.login_request();
        assert!(request.has_port_forward() && request.password.is_empty());
        let target = request.port_forward();
        assert_eq!((target.host.as_str(), target.port), ("localhost", 22));
        assert!(target.multiplex && target.multi_target);
    }

    #[test]
    fn mixed_forward_login_keeps_protocols_distinct_and_disables_legacy_tcp_fallback() {
        let args = [
            "--transport",
            "tcp",
            "8053/udp",
            "localhost",
            "53",
            "8053/tcp",
            "localhost",
            "53",
            "8054",
            "localhost",
            "53",
        ]
        .map(String::from);
        let command = Command::Forward(forward::parse(&args).unwrap());
        let id = format!("cli-{}", uuid::Uuid::new_v4());
        let mut login = login_config(&id, &command).unwrap();
        assert_eq!(login.port_forward_transport, "tcp");
        let message = login_message(&mut login, Vec::new(), Mode::Interactive);
        let request = message.login_request().port_forward();
        assert_eq!((request.host.as_str(), request.port), ("127.0.0.1", -1));
        assert!(request.multiplex && request.multi_target);
        assert_eq!(request.targets.len(), 2);
        assert!(request.targets[0].udp && !request.targets[1].udp);
        for target in &request.targets {
            assert_eq!((target.host.as_str(), target.port), ("localhost", 53));
        }
    }

    #[test]
    fn approval_preserves_the_kvm_target_without_sending_saved_credentials() {
        let id = format!("cli-{}", uuid::Uuid::new_v4());
        for input in [false, true] {
            let command = Command::Media(media::Media::Kvm { input });
            let mut login = login_config(&id, &command).unwrap();
            login
                .config
                .options
                .insert("trust-this-device".into(), "Y".into());
            login.config.password = vec![1; 32];
            let message = login_message(&mut login, Vec::new(), Mode::Interactive);
            let request = message.login_request();
            assert!(request.has_view_camera());
            let kvm = request.view_camera().hardware_kvm.as_ref().unwrap();
            assert_eq!(kvm.version, 1);
            assert_eq!(kvm.request_input, input);
            assert!(request.password.is_empty() && request.hwid.is_empty());
            assert_eq!(request.option.supported_decoding.ability_h264, 1);
            assert_eq!(request.option.supported_decoding.ability_av1, 0);
        }
    }
}
