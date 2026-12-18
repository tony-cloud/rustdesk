use super::{Client, Data, Interface, LoginConfigHandler};
use crate::trusted_devices::client::Session as Trust;
use async_trait::async_trait;
use base::{
    config::keys,
    message_proto::{terminal_action::Union as Action, terminal_response::Union as Response, *},
};
use hbb_common::{
    anyhow::Context,
    bail, compress,
    config::{Config, LocalConfig, READ_TIMEOUT},
    protobuf::Message as _,
    rendezvous_proto::ConnType,
    tokio::{
        self,
        io::AsyncWriteExt,
        time::{self, Duration, Instant},
    },
    ResultType, Stream,
};
use std::{
    net::SocketAddr,
    sync::{Arc, RwLock},
};

mod tty;

#[derive(Clone)]
struct Cli(Arc<RwLock<LoginConfigHandler>>);

#[async_trait]
impl Interface for Cli {
    fn get_lch(&self) -> Arc<RwLock<LoginConfigHandler>> {
        self.0.clone()
    }

    fn msgbox(&self, _: &str, title: &str, text: &str, _: &str) {
        eprintln!("{title}: {text}");
    }

    async fn handle_hash(
        &self,
        pass: &str,
        hash: Hash,
        trust: &mut Trust,
        peer: &mut Stream,
    ) -> bool {
        super::handle_hash(self.get_lch(), pass, hash, self, trust, peer).await
    }

    async fn handle_test_delay(&self, delay: TestDelay, peer: &mut Stream) {
        super::handle_test_delay(delay, peer).await;
    }

    // Client::start needs an Interface, but the CLI has no UI event loop.
    fn send(&self, _: Data) {}
    fn handle_login_error(&self, _: &str) -> bool {
        false
    }
    fn handle_peer_info(&self, _: PeerInfo) {}
    fn set_multiple_windows_session(&self, _: Vec<WindowsSession>) {}
    async fn handle_login_from_ui(
        &self,
        _: String,
        _: String,
        _: String,
        _: bool,
        _: &mut Trust,
        _: &mut Stream,
    ) {
    }
}

fn login_config(id: &str, approval: bool) -> LoginConfigHandler {
    let mut login = LoginConfigHandler::default();
    login.initialize(
        id.to_owned(),
        ConnType::TERMINAL,
        None,
        false,
        None,
        None,
        None,
        if approval { "request-approval" } else { "" },
    );
    login.is_terminal_admin = false;
    login
}

fn prepare_login(
    login: &mut LoginConfigHandler,
    local: bool,
    pk: Option<&[u8]>,
) -> ResultType<Trust> {
    // Do not resume a GUI shell or leave a new shell behind on disconnect.
    let service_key = login.get_key_terminal_service_id();
    login.config.options.remove(service_key);
    login.config.terminal_persistent.v = false;
    if login.get_toggle_option(keys::OPTION_TERMINAL_PERSISTENT) {
        bail!("The profile requires persistent terminals. Use the RustDesk app");
    }
    if local || login.skips_saved_password() {
        login.config.options.remove("trust-this-device");
        Ok(Trust::default())
    } else {
        Trust::new(login, true, pk)
    }
}

pub async fn run_terminal_cli(id: &str) -> ResultType<u8> {
    if id.contains('@') {
        bail!("Use a plain RustDesk ID. Configure the server in RustDesk first");
    }
    tty::size()?;
    crate::load_custom_client();
    crate::managed_policy::overlay::initialize();
    #[cfg(unix)]
    let terminated = async {
        use tokio::signal::unix::{signal, SignalKind};
        let mut term = signal(SignalKind::terminate())?;
        let mut hup = signal(SignalKind::hangup())?;
        tokio::select! {
            _ = term.recv() => Ok(()),
            _ = hup.recv() => Ok(()),
            result = tokio::signal::ctrl_c() => result,
        }
    };
    #[cfg(windows)]
    let terminated = tokio::signal::ctrl_c();
    tokio::select! {
        biased;
        result = terminated => {
            result?;
            bail!("Interrupted");
        }
        result = connect(id) => result,
    }
}

async fn connect(id: &str) -> ResultType<u8> {
    let local = crate::common::is_direct_ip_access(id);
    if local {
        let loopback = crate::check_port(id, crate::common::DEFAULT_DIRECT_ACCESS_PORT)
            .parse::<SocketAddr>()
            .is_ok_and(|addr| addr.ip().is_loopback());
        if !loopback || Config::get_socks().is_some() {
            bail!("Direct IP connections are unencrypted. Connect with the host's RustDesk ID instead");
        }
        if tty::prompt("Unencrypted loopback connection. Type yes to continue: ").await? != "yes" {
            bail!("Connection cancelled");
        }
    }
    let password = tty::prompt("RustDesk password (Enter to request approval): ").await?;
    let cli = Cli(Arc::new(RwLock::new(login_config(id, password.is_empty()))));
    let (key, token) = if local {
        Default::default()
    } else {
        (
            crate::get_key(false).await,
            LocalConfig::get_option("access_token"),
        )
    };
    let ((mut peer, direct, pk, _kcp, _), (feedback, server)) =
        Client::start(id, &key, &token, ConnType::TERMINAL, cli.clone()).await?;
    if !local && (!peer.is_secured() || pk.is_none()) {
        bail!("Could not establish a verified encrypted connection to the host");
    }
    cli.update_direct(Some(direct));
    let _heartbeat = super::hc_connection(feedback, server, &token).await;
    peer.set_send_timeout(READ_TIMEOUT);
    let mut trust = prepare_login(&mut cli.0.write().unwrap(), local, pk.as_deref())?;
    let mut password = Some(password);
    loop {
        match receive(&mut peer).await? {
            Some(message::Union::Hash(hash)) => {
                let password = password.take().context("Repeated login challenge")?;
                if !cli
                    .handle_hash(&password, hash, &mut trust, &mut peer)
                    .await
                {
                    bail!("Could not send terminal login");
                }
            }
            Some(message::Union::LoginResponse(response)) if password.is_none() => {
                match trust.respond(response, &cli).await.union {
                    Some(login_response::Union::PeerInfo(info)) => {
                        if !info.features.terminal {
                            bail!("The host does not support terminals. Use RustDesk 1.4.1 or later with terminal access enabled");
                        }
                        break;
                    }
                    Some(login_response::Union::Error(error)) => match error.as_str() {
                        super::LOGIN_MSG_NO_PASSWORD_ACCESS => {
                            eprintln!("Waiting for host approval...")
                        }
                        super::REQUIRE_2FA => {
                            let code = two_factor_code(&mut peer).await?;
                            let mut msg = Message::new();
                            msg.set_auth_2fa(Auth2FA {
                                code,
                                ..Default::default()
                            });
                            peer.send(&trust.outgoing(msg)).await?;
                        }
                        _ => bail!("Login failed: {error:?}"),
                    },
                    _ => bail!("Invalid login response"),
                }
            }
            _ => {}
        }
    }
    shell(&mut peer).await
}

async fn receive(peer: &mut Stream) -> ResultType<Option<message::Union>> {
    let bytes = peer
        .next_timeout(READ_TIMEOUT)
        .await
        .context("Host disconnected or timed out")??;
    handle_message(peer, &bytes).await
}

async fn two_factor_code(peer: &mut Stream) -> ResultType<String> {
    let prompt = tty::prompt("Two-factor code: ");
    tokio::pin!(prompt);
    loop {
        tokio::select! {
            code = &mut prompt => return code,
            bytes = peer.next_timeout(READ_TIMEOUT) => {
                let bytes = bytes.context("Host disconnected or timed out")??;
                if let Some(message::Union::LoginResponse(response)) = handle_message(peer, &bytes).await? {
                    if response.has_peer_info() {
                        // The pending password reader still owns stdin.
                        bail!("The host approved the session during the two-factor prompt. Reconnect and press Enter at the password prompt");
                    }
                    bail!("Host ended the two-factor challenge: {:?}", response.error());
                }
            }
        }
    }
}

async fn handle_message(peer: &mut Stream, bytes: &[u8]) -> ResultType<Option<message::Union>> {
    match Message::parse_from_bytes(bytes)?.union {
        Some(message::Union::TestDelay(delay)) => {
            super::handle_test_delay(delay, peer).await;
            Ok(None)
        }
        Some(message::Union::Misc(misc)) if misc.has_close_reason() => {
            bail!("Host closed the session: {:?}", misc.close_reason());
        }
        Some(message::Union::VideoFrame(_) | message::Union::AudioFrame(_)) => {
            bail!("Unexpected media in a terminal session");
        }
        other => Ok(other),
    }
}

async fn send(peer: &mut Stream, action: Action) -> ResultType<()> {
    let mut msg = Message::new();
    msg.set_terminal_action(TerminalAction {
        union: Some(action),
        ..Default::default()
    });
    peer.send(&msg).await
}

async fn shell(peer: &mut Stream) -> ResultType<u8> {
    let mut size = tty::size()?;
    send(
        peer,
        Action::Open(OpenTerminal {
            rows: size.0,
            cols: size.1,
            ..Default::default()
        }),
    )
    .await?;
    loop {
        if let Some(message::Union::TerminalResponse(response)) = receive(peer).await? {
            match response.union {
                Some(Response::Opened(open)) if open.success && open.terminal_id == 0 => break,
                Some(Response::Opened(open)) => {
                    bail!("Could not open terminal: {:?}", open.message)
                }
                Some(Response::Error(error)) => bail!("Terminal error: {:?}", error.message),
                _ => bail!("Expected a terminal open response"),
            }
        }
    }

    let _raw = tty::Mode::enter(true)?;
    let mut input = tty::input()?;
    let mut output = tokio::io::stdout();
    let mut resize = time::interval(Duration::from_millis(250));
    let timeout = Duration::from_millis(READ_TIMEOUT);
    let mut deadline = Instant::now() + timeout;
    loop {
        tokio::select! {
            chunk = input.recv() => {
                let Some(chunk) = chunk else {
                    send(peer, Action::Close(CloseTerminal::default())).await?;
                    return Ok(0);
                };
                send(peer, Action::Data(TerminalData { data: chunk?.into(), ..Default::default() })).await?;
            }
            _ = resize.tick() => {
                let new_size = tty::size()?;
                if size != new_size {
                    size = new_size;
                    send(peer, Action::Resize(ResizeTerminal { rows: size.0, cols: size.1, ..Default::default() })).await?;
                }
            }
            result = time::timeout_at(deadline, peer.next()) => {
                let bytes = result.context("Host timed out")?.context("Host disconnected")??;
                let msg = handle_message(peer, &bytes).await?;
                deadline = Instant::now() + timeout;
                let Some(message::Union::TerminalResponse(response)) = msg else { continue };
                match response.union {
                    Some(Response::Data(data)) if data.terminal_id == 0 => {
                        if data.compressed {
                            let bytes = compress::decompress(&data.data);
                            if bytes.is_empty() {
                                bail!("Invalid compressed terminal output");
                            }
                            output.write_all(&bytes).await?;
                        } else {
                            output.write_all(&data.data).await?;
                        }
                        output.flush().await?;
                    }
                    Some(Response::Closed(closed)) if closed.terminal_id == 0 => {
                        return Ok(u8::try_from(closed.exit_code).unwrap_or(1));
                    }
                    Some(Response::Error(error)) => bail!("Terminal error: {:?}", error.message),
                    _ => bail!("Unexpected terminal response"),
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cli_login_requests_only_a_terminal_for_the_session_user() {
        let id = format!("terminal-cli-{}", uuid::Uuid::new_v4());
        for approval in [false, true] {
            let mut login = login_config(&id, approval);
            login
                .config
                .options
                .insert("terminal-service-id".into(), "existing".into());
            login.config.terminal_persistent.v = true;
            if approval {
                login
                    .config
                    .options
                    .insert("trust-this-device".into(), "Y".into());
            }
            prepare_login(&mut login, false, None).unwrap();
            let message = login.create_login_msg(String::new(), String::new(), vec![1; 32]);
            let request = message.login_request();
            assert!(request.has_terminal() && request.terminal().service_id.is_empty());
            assert!(request.os_login.username.is_empty() && request.os_login.password.is_empty());
            assert_eq!(request.password.is_empty(), approval);
            assert!(request.hwid.is_empty());
            assert!(request.option.is_none());
        }
    }
}
