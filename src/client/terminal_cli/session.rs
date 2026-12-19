use super::{
    commands::Command, files, forward, media, receive, tty, two_factor_code, Cli, Client,
    Interface, LoginConfigHandler, Trust,
};
use crate::client::{hc_connection, PortForwardMode, LOGIN_MSG_NO_PASSWORD_ACCESS, REQUIRE_2FA};
use base::message_proto::{login_response, message, Auth2FA, Hash, Message, Misc, PeerInfo};
use hbb_common::{
    anyhow::Context,
    bail,
    config::{LocalConfig, READ_TIMEOUT},
    rendezvous_proto::ConnType,
    sha2::{Digest, Sha256},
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

pub(super) async fn interruptible<T>(job: impl Future<Output = ResultType<T>>) -> ResultType<T> {
    tokio::select! {
        biased;
        result = terminated() => {
            result?;
            bail!("Interrupted");
        }
        result = job => result,
    }
}

fn login_config(id: &str, command: &Command, approval: bool) -> ResultType<LoginConfigHandler> {
    let kind = match command {
        Command::Files(_) => ConnType::FILE_TRANSFER,
        Command::Forward(_) => ConnType::PORT_FORWARD,
        Command::Media(_) => ConnType::VIEW_CAMERA,
    };
    let mut login = LoginConfigHandler::default();
    login.initialize(id.to_owned(), kind, None, false, None, None, None, "");
    if approval {
        login.config.options.remove("trust-this-device");
    }
    match command {
        Command::Files(_) => {
            login.config.options.remove("remote_dir");
            login
                .config
                .options
                .insert("remote_show_hidden".into(), "Y".into());
        }
        Command::Forward(mappings) => {
            let first = mappings.first().context("Missing forwarding target")?;
            login.port_forward = (first.host.clone(), first.port);
            login.port_forward_mode = if mappings.len() > 1 {
                PortForwardMode::MultiTarget
            } else {
                PortForwardMode::Multiplex
            };
        }
        Command::Media(mode) => mode.prepare(&mut login)?,
    }
    Ok(login)
}

fn login_message(login: &LoginConfigHandler, password: &str, hash: Hash) -> Message {
    // KVM uses the login method to select the hardware target. Approval must keep
    // that method and must never fall back to a saved password.
    let response = if password.is_empty() {
        Vec::new()
    } else {
        let salted = Sha256::new()
            .chain_update(password)
            .chain_update(hash.salt)
            .finalize();
        Sha256::new()
            .chain_update(salted)
            .chain_update(hash.challenge)
            .finalize()
            .to_vec()
    };
    let mut message = login.create_login_msg(String::new(), String::new(), response);
    if login.conn_type == ConnType::VIEW_CAMERA {
        media::configure(message.mut_login_request());
    }
    message
}

async fn authenticate(
    peer: &mut Stream,
    cli: &Cli,
    mut trust: Trust,
    password: String,
) -> ResultType<PeerInfo> {
    let mut password = Some(password);
    loop {
        match receive(peer).await? {
            Some(message::Union::Hash(hash)) => {
                let pass = password.take().context("Repeated login challenge")?;
                let message = login_message(&cli.0.read().unwrap(), &pass, hash);
                peer.send(&trust.login(message).await?).await?;
            }
            Some(message::Union::LoginResponse(response)) if password.is_none() => {
                match trust.respond(response, cli).await.union {
                    Some(login_response::Union::PeerInfo(info)) => return Ok(info),
                    Some(login_response::Union::Error(error)) => match error.as_str() {
                        LOGIN_MSG_NO_PASSWORD_ACCESS => eprintln!("Waiting for host approval..."),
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

pub(super) async fn run(id: &str, command: Command) -> ResultType<()> {
    let (mut peer, info, cli, _kcp, _heartbeat) = interruptible(async {
        let password = tty::prompt("RustDesk password (Enter to request approval): ").await?;
        let login = login_config(id, &command, password.is_empty())?;
        let kind = login.conn_type;
        let cli = Cli(Arc::new(RwLock::new(login)));
        let key = crate::get_key(false).await;
        let token = LocalConfig::get_option("access_token");
        let ((mut peer, direct, pk, kcp, _), (feedback, server)) =
            Client::start(id, &key, &token, kind, cli.clone()).await?;
        if !peer.is_secured() || pk.is_none() {
            bail!("Could not establish a verified encrypted connection to the host");
        }
        cli.update_direct(Some(direct));
        let heartbeat = hc_connection(feedback, server, &token).await;
        peer.set_send_timeout(READ_TIMEOUT);
        let trust = if password.is_empty() {
            Trust::default()
        } else {
            Trust::new(&cli.0.read().unwrap(), true, pk.as_deref())?
        };
        let info = authenticate(&mut peer, &cli, trust, password).await?;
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
        Ok((peer, info, cli, kcp, heartbeat))
    })
    .await?;

    match command {
        Command::Files(command) => interruptible(files::run(&mut peer, &info, command)).await,
        Command::Forward(mappings) => interruptible(forward::run(peer, &info, mappings, cli)).await,
        Command::Media(mode) => media::run(&mut peer, &info, mode).await,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn file_and_forward_logins_request_only_the_selected_service() {
        let id = format!("cli-{}", uuid::Uuid::new_v4());
        let files = Command::Files(files::Command::List(String::new()));
        let login = login_config(&id, &files, false).unwrap();
        let message = login_message(&login, "test", Hash::new());
        let request = message.login_request();
        assert!(request.has_file_transfer() && request.file_transfer().dir.is_empty());
        assert!(request.file_transfer().show_hidden && request.option.is_none());
        assert_eq!(request.password.len(), 32);

        let mappings = ["10001", "localhost", "22", "10002", "localhost", "80"];
        let command = Command::Forward(forward::parse(&mappings.map(String::from)).unwrap());
        let login = login_config(&id, &command, true).unwrap();
        let message = login_message(&login, "", Hash::new());
        let request = message.login_request();
        assert!(request.has_port_forward() && request.password.is_empty());
        let target = request.port_forward();
        assert_eq!((target.host.as_str(), target.port), ("localhost", 22));
        assert!(target.multiplex && target.multi_target);
    }

    #[test]
    fn approval_preserves_the_kvm_target_without_sending_saved_credentials() {
        let id = format!("cli-{}", uuid::Uuid::new_v4());
        for input in [false, true] {
            let command = Command::Media(media::Media::Kvm { input });
            let mut login = login_config(&id, &command, true).unwrap();
            login.config.password = vec![1; 32];
            let message = login_message(&login, "", Hash::new());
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
