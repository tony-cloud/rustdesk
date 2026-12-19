use std::sync::{Arc, RwLock, Weak};

use crate::{
    client::*,
    port_forward_mux::{Claim, Tunnel, TunnelHandle, UdpMapping, CHANNEL_WINDOW},
    ui_session_interface::valid_forward_rule,
};
use hbb_common::{
    allow_err, bail,
    bytes::Bytes,
    config::READ_TIMEOUT,
    futures::{SinkExt, StreamExt},
    log,
    protobuf::Message as _,
    rendezvous_proto::ConnType,
    tcp, timeout,
    tokio::{
        self,
        net::{TcpStream, UdpSocket},
        sync::{mpsc, Semaphore, SemaphorePermit},
    },
    tokio_util::codec::{BytesCodec, Framed},
    ResultType, Stream,
};
use base::{message_proto::*, port_forward::{valid_host, MAX_DATAGRAM, MAX_TARGETS}};

fn run_rdp(port: u16, name: &str) {
    std::process::Command::new("cmdkey")
        .arg("/delete:localhost")
        .output()
        .ok();
    let username = std::env::var("rdp_username").unwrap_or_default();
    let password = std::env::var("rdp_password").unwrap_or_default();
    if !username.is_empty() || !password.is_empty() {
        let mut args = vec!["/generic:localhost".to_owned()];
        if !username.is_empty() {
            args.push(format!("/user:{}", username));
        }
        if !password.is_empty() {
            args.push(format!("/pass:{}", password));
        }
        std::process::Command::new("cmdkey")
            .args(&args)
            .output()
            .ok();
    }
    // Keep using /v instead of a generated .rdp file: mstsc then preserves the
    // user's Default.rdp settings and avoids unsigned-file warnings or policies.
    match std::process::Command::new("mstsc")
        .arg(format!("/v:localhost:{}", port))
        .spawn()
    {
        Ok(child) => {
            #[cfg(windows)]
            crate::platform::set_rdp_window_title(child, name.to_owned());
            #[cfg(not(windows))]
            let _ = (child, name);
        }
        Err(err) => log::warn!("Failed to launch mstsc: {}", err),
    }
}

// Show the peer identity with its hostname, using the ID when no alias exists.
fn rdp_display_name(lc: &Arc<RwLock<LoginConfigHandler>>, id: &str) -> String {
    let lc = lc.read().unwrap();
    let alias = lc
        .options
        .get("alias")
        .map(|s| s.trim())
        .unwrap_or_default();
    let hostname = lc.info.hostname.trim();
    let identity = if !alias.is_empty() { alias } else { id };
    if hostname.is_empty() || hostname == identity {
        identity.to_owned()
    } else {
        format!("{} ({})", identity, hostname)
    }
}

/// The window keeps a weak reference so its last listener ends the tunnel.
pub(crate) struct TunnelPool {
    tunnel: Tunnel,
    negotiate: Semaphore,
    targets: RwLock<Vec<PortForwardTarget>>,
}

impl TunnelPool {
    pub fn join(window: &mut Weak<Self>) -> Arc<Self> {
        window.upgrade().unwrap_or_else(|| {
            let pool = Arc::new(Self {
                tunnel: Tunnel::new(),
                negotiate: Semaphore::new(1),
                targets: RwLock::default(),
            });
            *window = Arc::downgrade(&pool);
            pool
        })
    }

    async fn claim(&self) -> (Claim, Option<SemaphorePermit<'_>>) {
        match self.tunnel.claim() {
            Claim::Claimed => {
                let Ok(permit) = self.negotiate.acquire().await else {
                    return (Claim::Legacy, None);
                };
                // A previous login may have published a tunnel or ruled out sharing.
                match self.tunnel.claim() {
                    Claim::Claimed => (Claim::Claimed, Some(permit)),
                    ready => (ready, None),
                }
            }
            ready => (ready, None),
        }
    }
}

fn target_host(host: &str) -> &str {
    if host.is_empty() { "localhost" } else { host }
}

fn has_udp_rule(rules: &[(i32, String, i32)]) -> bool {
    rules.iter().any(|(local, host, port)| *local < 0 && valid_forward_rule(*local, host, *port))
}

fn login_targets(
    host: &str,
    port: i32,
    udp: bool,
    rules: &[(i32, String, i32)],
) -> ResultType<Vec<PortForwardTarget>> {
    let mut targets = Vec::new();
    let first = (target_host(host), port, udp);
    let others = rules.iter().filter_map(|(local, host, port)| {
        valid_forward_rule(*local, host, *port).then_some((target_host(host), *port, *local < 0))
    });
    for (host, port, udp) in std::iter::once(first).chain(others) {
        if !valid_host(host) || !(1..=65535).contains(&port) {
            bail!("Invalid port forwarding target");
        }
        let target = PortForwardTarget { host: host.to_owned(), port, udp, ..Default::default() };
        if !targets.contains(&target) {
            if targets.len() >= MAX_TARGETS {
                bail!("Too many port forwarding targets");
            }
            targets.push(target);
        }
    }
    Ok(targets)
}

fn shared_login(
    host: &str,
    port: i32,
    udp: bool,
    rules: &[(i32, String, i32)],
) -> ResultType<(PortForwardMode, Vec<PortForwardTarget>)> {
    match login_targets(host, port, udp, rules) {
        Ok(targets) => Ok((PortForwardMode::MultiTarget, targets)),
        // Legacy TCP rules can contain scoped IPv6 addresses outside the typed format.
        Err(err) if !udp && !has_udp_rule(rules) => {
            log::trace!("Using a single TCP target: {}", err);
            Ok((PortForwardMode::Multiplex, Vec::new()))
        }
        Err(err) => Err(err),
    }
}

pub(crate) async fn listen(
    id: String,
    password: String,
    port: i32,
    interface: impl Interface,
    ui_receiver: mpsc::UnboundedReceiver<Data>,
    key: &str,
    token: &str,
    lc: Arc<RwLock<LoginConfigHandler>>,
    remote_host: String,
    remote_port: i32,
    shared: Option<Arc<TunnelPool>>,
) -> ResultType<()> {
    if port < 0 {
        if !valid_forward_rule(port, &remote_host, remote_port) {
            bail!("Invalid UDP forwarding rule");
        }
        if shared.is_none() || !lc.read().unwrap().port_forward_mux {
            bail!("Enable multiplexing to forward UDP");
        }
        let socket = Arc::new(UdpSocket::bind(("127.0.0.1", port.unsigned_abs() as u16)).await?);
        let mut buf = vec![0; MAX_DATAGRAM];
        let mut mapping = UdpMapping::new();
        let tunnel = Tunnel::new();
        let mut ui_receiver = ui_receiver;
        loop {
            tokio::select! {
                res = socket.recv_from(&mut buf) => {
                    let (len, addr) = res?;
                    let forward = LocalForward::Udp {
                        socket: &socket,
                        mapping: &mut mapping,
                        bytes: Bytes::copy_from_slice(&buf[..len]),
                    };
                    if establish_tunnel(&tunnel, shared.as_deref(), &id, &password, &mut ui_receiver,
                        &interface, forward, addr, key, token, false, &remote_host, remote_port).await {
                        return Ok(());
                    }
                }
                d = ui_receiver.recv() => {
                    if matches!(d, Some(Data::Close) | None) {
                        return Ok(());
                    }
                }
            }
        }
    }
    let listener = tcp::new_listener(format!("127.0.0.1:{}", port), true).await?;
    let addr = listener.local_addr()?;
    log::info!("listening on port {:?}", addr);
    let is_rdp = port == 0;
    if is_rdp {
        run_rdp(addr.port(), &rdp_display_name(&lc, &id));
    }
    let mut ui_receiver = ui_receiver;
    // Also owns this listener's channel lifetime when using a shared tunnel.
    let tunnel = Tunnel::new();
    loop {
        tokio::select! {
            Ok((forward, addr)) = listener.accept() => {
                log::info!("new connection from {:?}", addr);
                // A multiplexed window takes the connection on the mapping's
                // tunnel, or probes for one on its first accept. Everything
                // else, the setting off or a peer without the feature, is the
                // raw pipe below, as it always was.
                let claim = if lc.read().unwrap().port_forward_mux { tunnel.claim() } else { Claim::Legacy };
                match claim {
                    Claim::Muxed(handle) => {
                        if let Err(e) = handle.open(&remote_host, remote_port, forward, Vec::new()) {
                            log::debug!("cannot open channel for {:?}: {}", addr, e);
                        }
                        continue;
                    }
                    Claim::Claimed => {
                        let forward = LocalForward::Tcp(Framed::new(forward, BytesCodec::new()));
                        if establish_tunnel(&tunnel, shared.as_deref(), &id, &password, &mut ui_receiver, &interface, forward, addr, key, token, is_rdp, &remote_host, remote_port).await {
                            break;
                        }
                        continue;
                    }
                    Claim::Legacy => {}
                }
                let id = id.clone();
                let password = password.clone();
                let mut forward = Framed::new(forward, BytesCodec::new());
                let mut close_port_forward = false;
                match connect_and_login(&id, &password, &mut ui_receiver, interface.clone(), &mut forward, key, token, is_rdp, &mut close_port_forward, &remote_host, remote_port).await {
                    Ok(Some((stream, kcp))) => {
                        let interface = interface.clone();
                        tokio::spawn(async move {
                            let _kcp = kcp;
                            if let Err(err) = run_forward(forward, stream).await {
                                interface.msgbox("error", "Error", &err.to_string(), "");
                            }
                            log::info!("connection from {:?} closed", addr);
                       });
                    }
                    _ if close_port_forward => {
                        break;
                    }
                    Err(err) => {
                        interface.on_establish_connection_error(err.to_string());
                    }
                    _ => {}
                }
            }
            d = ui_receiver.recv() => {
                match d {
                    Some(Data::Close) | None => {
                        break;
                    }
                    Some(Data::NewRDP) => {
                        println!("receive run_rdp from ui_receiver");
                        run_rdp(addr.port(), &rdp_display_name(&lc, &id));
                    }
                    _ => {}
                }
            }
        }
    }
    Ok(())
}

async fn connect_and_login(
    id: &str,
    password: &str,
    ui_receiver: &mut mpsc::UnboundedReceiver<Data>,
    interface: impl Interface,
    forward: &mut Framed<TcpStream, BytesCodec>,
    key: &str,
    token: &str,
    is_rdp: bool,
    close_port_forward: &mut bool,
    remote_host: &str,
    remote_port: i32,
) -> ResultType<Option<(Stream, Option<crate::kcp_stream::KcpStream>)>> {
    let conn_type = if is_rdp {
        ConnType::RDP
    } else {
        ConnType::PORT_FORWARD
    };
    let ((mut stream, direct, pk, kcp, _stream_type), (feedback, rendezvous_server)) =
        Client::start(id, key, token, conn_type, interface.clone()).await?;
    let mut trust = crate::trusted_devices::client::Session::new(
        &interface.get_lch().read().unwrap(), stream.is_secured(), pk.as_deref())?;
    interface.update_direct(Some(direct));
    if !stream.is_secured() && !crate::common::is_direct_ip_access(id) {
        if !confirm_insecure_connection(&interface, ui_receiver).await {
            *close_port_forward = true;
            return Ok(None);
        }
    }
    let mut buffer = Vec::new();
    let mut received = false;
    let mut challenge = None;
    let mut pending_login = None;

    let _keep_it = hc_connection(feedback, rendezvous_server, token).await;

    loop {
        tokio::select! {
            res = timeout(READ_TIMEOUT, stream.next()) => match res {
                Err(_) => {
                    bail!("Timeout");
                }
                Ok(Some(Ok(bytes))) => {
                    if !received {
                        received = true;
                        interface.update_received(true);
                    }
                    let msg_in = Message::parse_from_bytes(&bytes)?;
                    match msg_in.union {
                        Some(message::Union::Hash(hash)) => {
                            challenge = Some(hash.clone());
                            if !hash_arrived(&interface, password, hash, pending_login.take(), remote_host, remote_port, PortForwardMode::Raw, &[], &mut trust, &mut stream).await {
                                return Ok(None);
                            }
                        }
                        Some(message::Union::LoginResponse(lr)) => match trust.respond(lr, &interface).await.union {
                            Some(login_response::Union::Error(err)) => {
                                if !interface.handle_login_error(&err) {
                                    return Ok(None);
                                }
                            }
                            Some(login_response::Union::PeerInfo(pi)) => {
                                interface.handle_peer_info(pi);
                                break;
                            }
                            _ => {}
                        }
                        Some(message::Union::TestDelay(t)) => {
                            interface.handle_test_delay(t, &mut stream).await;
                        }
                        _ => {}
                    }
                }
                Ok(Some(Err(err))) => {
                    bail!("Connection closed: {}", err);
                }
                _ => {
                    bail!("Reset by the peer");
                }
            },
            d = ui_receiver.recv() => {
                match d {
                    Some(Data::Login(login)) => match &challenge {
                        Some(hash) => login_from_ui(&interface, hash, login, remote_host, remote_port, PortForwardMode::Raw, &[], &mut trust, &mut stream).await,
                        None => pending_login = Some(login),
                    },
                    // The Close is the listener's, which never sees it once the login has
                    // taken it: end the login and have the listener stop.
                    Some(Data::Close) => {
                        *close_port_forward = true;
                        return Ok(None);
                    }
                    Some(Data::Message(msg)) => {
                        let msg = trust.outgoing(msg);
                        allow_err!(stream.send(&msg).await);
                    }
                    _ => {}
                }
            },
            res = forward.next() => {
                if let Some(Ok(bytes)) = res {
                    buffer.extend(bytes);
                } else {
                    return Ok(None);
                }
            },
        }
    }
    stream.set_raw();
    if !buffer.is_empty() {
        allow_err!(stream.send_bytes(buffer.into()).await);
    }
    Ok(Some((stream, kcp)))
}


/// A mapping's login is built from the window's shared handler:
/// `create_login_msg` reads `port_forward` and `port_forward_mode`,
/// `handle_login_from_ui` reads `hash`. Mappings log in concurrently, so each
/// fills them and sends under the window's turn lock, or one login carried
/// another mapping's target or answered another's challenge.
async fn login_with_hash(
    interface: &impl Interface,
    password: &str,
    hash: Hash,
    remote_host: &str,
    remote_port: i32,
    mode: PortForwardMode,
    targets: &[PortForwardTarget],
    trust: &mut crate::trusted_devices::client::Session,
    stream: &mut Stream,
) -> bool {
    let lc = interface.get_lch();
    let turn = lc.read().unwrap().port_forward_login_turn.clone();
    let _turn = turn.lock().await;
    {
        let mut lc = lc.write().unwrap();
        lc.port_forward = (remote_host.to_owned(), remote_port);
        lc.port_forward_mode = mode;
        lc.port_forward_targets = targets.to_vec();
    }
    interface.handle_hash(password, hash, trust, stream).await
}

type UiLogin = (String, String, String, bool);

/// This connection's `Hash`. The window's password prompt is broadcast to
/// every mapping and can reach this one first, so a password typed while
/// the `Hash` was on its way is kept and answers it now, rather than being
/// dropped in the hope that the mapping which prompted has already stored
/// it in the shared handler.
async fn hash_arrived(
    interface: &impl Interface,
    password: &str,
    hash: Hash,
    pending_login: Option<UiLogin>,
    remote_host: &str,
    remote_port: i32,
    mode: PortForwardMode,
    targets: &[PortForwardTarget],
    trust: &mut crate::trusted_devices::client::Session,
    stream: &mut Stream,
) -> bool {
    match pending_login {
        Some(login) => {
            login_from_ui(interface, &hash, login, remote_host, remote_port, mode, targets, trust, stream).await;
            true
        }
        None => login_with_hash(interface, password, hash, remote_host, remote_port, mode, targets, trust, stream).await,
    }
}

/// The window's password prompt is broadcast to every mapping; this one
/// answers it with its own challenge.
async fn login_from_ui(
    interface: &impl Interface,
    hash: &Hash,
    login: UiLogin,
    remote_host: &str,
    remote_port: i32,
    mode: PortForwardMode,
    targets: &[PortForwardTarget],
    trust: &mut crate::trusted_devices::client::Session,
    stream: &mut Stream,
) {
    let lc = interface.get_lch();
    let turn = lc.read().unwrap().port_forward_login_turn.clone();
    let _turn = turn.lock().await;
    {
        let mut lc = lc.write().unwrap();
        lc.port_forward = (remote_host.to_owned(), remote_port);
        lc.port_forward_mode = mode;
        lc.port_forward_targets = targets.to_vec();
        lc.set_hash(hash.clone());
    }
    let (os_username, os_password, password, remember) = login;
    interface
        .handle_login_from_ui(os_username, os_password, password, remember, trust, stream)
        .await;
}

enum LocalForward<'a> {
    Tcp(Framed<TcpStream, BytesCodec>),
    Udp {
        socket: &'a Arc<UdpSocket>,
        mapping: &'a mut UdpMapping,
        bytes: Bytes,
    },
}

impl LocalForward<'_> {
    fn open(
        self,
        handle: &Arc<TunnelHandle>,
        host: &str,
        port: i32,
        addr: std::net::SocketAddr,
        prebuf: Vec<u8>,
        listener: Option<&Tunnel>,
    ) {
        let result = match self {
            Self::Tcp(forward) => {
                let (socket, prebuf) = take_socket(forward, prebuf);
                handle.open_for(host, port, socket, prebuf, listener)
            }
            Self::Udp { socket, mapping, bytes } => {
                mapping.forward(handle, socket, addr, host, port, bytes, listener)
            }
        };
        if let Err(e) = result {
            log::trace!("cannot open channel for {:?}: {}", addr, e);
        }
    }
}

const UDP_UNSUPPORTED: &str = "The peer did not negotiate UDP port forwarding";

/// Join a negotiated tunnel or log in once to probe for one. A peer without
/// multi-target support keeps the original per-listener mux or raw pipe.
/// Returns `true` when the listener should stop.
async fn establish_tunnel(
    tunnel: &Tunnel,
    shared: Option<&TunnelPool>,
    id: &str,
    password: &str,
    ui_receiver: &mut mpsc::UnboundedReceiver<Data>,
    interface: &impl Interface,
    mut forward: LocalForward<'_>,
    addr: std::net::SocketAddr,
    key: &str,
    token: &str,
    is_rdp: bool,
    remote_host: &str,
    remote_port: i32,
) -> bool {
    let udp = matches!(forward, LocalForward::Udp { .. });
    let mut pending_login = None;
    let mut negotiation = None;
    if let Some(pool) = shared {
        let claim = pool.claim();
        tokio::pin!(claim);
        loop {
            tokio::select! {
                d = ui_receiver.recv() => match d {
                    Some(Data::Close) | None => return true,
                    Some(Data::Login(login)) => pending_login = Some(login),
                    _ => {}
                },
                (claim, permit) = &mut claim => {
                    if let Claim::Muxed(handle) = claim {
                        let host = target_host(remote_host);
                        if !pool.targets.read().unwrap().iter().any(|t| {
                            t.host == host && t.port == remote_port && t.udp == udp
                        }) {
                            interface.msgbox("error", "Error", "Reopen the port forwarding window to authorize this target", "");
                            return true;
                        }
                        if udp && !handle.supports_udp() {
                            interface.msgbox("error", "Error", UDP_UNSUPPORTED, "");
                            return true;
                        }
                        forward.open(&handle, host, remote_port, addr, Vec::new(), Some(tunnel));
                        return false;
                    }
                    if udp && permit.is_none() {
                        interface.msgbox("error", "Error", UDP_UNSUPPORTED, "");
                        return true;
                    }
                    negotiation = permit;
                    break;
                }
            }
        }
    }
    let mut close_port_forward = false;
    let outcome = connect_and_login_mux(id, password, ui_receiver, interface.clone(), &mut forward, key, token, is_rdp, &mut close_port_forward, remote_host, remote_port, pending_login, negotiation.is_some()).await;
    let mut owner = tunnel;
    let mut listener = None;
    if let (Some(pool), Some(_), Ok(Some(login))) = (shared, &negotiation, &outcome) {
        if login.multi_target {
            owner = &pool.tunnel;
            listener = Some(tunnel);
        } else {
            pool.tunnel.set_legacy();
        }
    }
    match outcome {
        Ok(Some(outcome)) if outcome.mux => {
            let mut host = remote_host;
            if let Some(pool) = shared.filter(|_| outcome.multi_target) {
                *pool.targets.write().unwrap() = outcome.targets;
                host = target_host(host);
            }
            let handle = if outcome.udp {
                owner.set_muxed_udp(outcome.stream, outcome.kcp, interface.clone())
            } else {
                owner.set_muxed(outcome.stream, outcome.kcp, interface.clone())
            };
            if !outcome.local_eof {
                forward.open(&handle, host, remote_port, addr, outcome.prebuf, listener);
            }
        }
        Ok(Some(outcome)) => {
            let LocalForward::Tcp(forward) = forward else {
                interface.msgbox("error", "Error", UDP_UNSUPPORTED, "");
                return true;
            };
            tunnel.set_legacy();
            if outcome.local_eof {
                log::debug!("legacy peer and local {:?} already gone", addr);
            } else {
                run_legacy(outcome, forward, addr, interface.clone());
            }
        }
        _ if close_port_forward => {
            tunnel.set_failed();
            return true;
        }
        Err(err) => {
            tunnel.set_failed();
            interface.on_establish_connection_error(err.to_string());
            return udp;
        }
        _ => {
            tunnel.set_failed();
            return udp;
        }
    }
    false
}

/// `connect_and_login` for a mapping that wants the tunnel: the pre-read
/// stops at one window rather than growing without bound, and a local EOF
/// no longer ends the login, since the tunnel may still be wanted. It
/// reports what the peer answered rather than a raw stream, because the
/// caller's next step depends on it. The login itself is the raw pipe's,
/// told to ask for the tunnel.
async fn connect_and_login_mux(
    id: &str,
    password: &str,
    ui_receiver: &mut mpsc::UnboundedReceiver<Data>,
    interface: impl Interface,
    forward: &mut LocalForward<'_>,
    key: &str,
    token: &str,
    is_rdp: bool,
    close_port_forward: &mut bool,
    remote_host: &str,
    remote_port: i32,
    mut pending_login: Option<UiLogin>,
    probe_shared: bool,
) -> ResultType<Option<LoginOutcome>> {
    let conn_type = if is_rdp {
        ConnType::RDP
    } else {
        ConnType::PORT_FORWARD
    };
    let ((mut stream, direct, pk, kcp, _stream_type), (feedback, rendezvous_server)) =
        Client::start(id, key, token, conn_type, interface.clone()).await?;
    let mut trust = crate::trusted_devices::client::Session::new(
        &interface.get_lch().read().unwrap(), stream.is_secured(), pk.as_deref())?;
    interface.update_direct(Some(direct));
    let is_udp = matches!(forward, LocalForward::Udp { .. });
    // Keep the saved rules fixed across password retries.
    let (mode, targets) = if probe_shared && !is_rdp && stream.is_secured() {
        let lc = interface.get_lch();
        let lc = lc.read().unwrap();
        // Auto can select WebSocket or WebRTC even when TCP starts a mixed window.
        if matches!(stream, Stream::Tcp(_)) || is_udp || has_udp_rule(&lc.port_forwards) {
            shared_login(remote_host, remote_port, is_udp, &lc.port_forwards)?
        } else {
            (PortForwardMode::Multiplex, Vec::new())
        }
    } else if is_udp {
        bail!("UDP forwarding requires an encrypted multiplexed tunnel");
    } else {
        (PortForwardMode::Multiplex, Vec::new())
    };
    if !stream.is_secured() && !crate::common::is_direct_ip_access(id) {
        if !confirm_insecure_connection(&interface, ui_receiver).await {
            *close_port_forward = true;
            return Ok(None);
        }
    }
    let mut buffer = Vec::new();
    let mut local_eof = false;
    let mux;
    let multi_target;
    let udp;
    let mut received = false;
    let mut challenge = None;

    let _keep_it = hc_connection(feedback, rendezvous_server, token).await;

    loop {
        tokio::select! {
            res = timeout(READ_TIMEOUT, stream.next()) => match res {
                Err(_) => {
                    bail!("Timeout");
                }
                Ok(Some(Ok(bytes))) => {
                    if !received {
                        received = true;
                        interface.update_received(true);
                    }
                    let msg_in = Message::parse_from_bytes(&bytes)?;
                    match msg_in.union {
                        Some(message::Union::Hash(hash)) => {
                            challenge = Some(hash.clone());
                            if !hash_arrived(&interface, password, hash, pending_login.take(), remote_host, remote_port, mode, &targets, &mut trust, &mut stream).await {
                                return Ok(None);
                            }
                        }
                        Some(message::Union::LoginResponse(lr)) => match trust.respond(lr, &interface).await.union {
                            Some(login_response::Union::Error(err)) => {
                                if !interface.handle_login_error(&err) {
                                    return Ok(None);
                                }
                            }
                            Some(login_response::Union::PeerInfo(pi)) => {
                                mux = peer_supports_mux(&pi);
                                multi_target = mode == PortForwardMode::MultiTarget && peer_supports_multi_target(&pi);
                                udp = multi_target && pi.features.as_ref().is_some_and(|f| f.port_forward_udp);
                                if is_udp && !udp {
                                    bail!("{}", UDP_UNSUPPORTED);
                                }
                                interface.handle_peer_info(pi);
                                break;
                            }
                            _ => {}
                        }
                        Some(message::Union::TestDelay(t)) => {
                            interface.handle_test_delay(t, &mut stream).await;
                        }
                        _ => {}
                    }
                }
                Ok(Some(Err(err))) => {
                    bail!("Connection closed: {}", err);
                }
                _ => {
                    bail!("Reset by the peer");
                }
            },
            d = ui_receiver.recv() => {
                match d {
                    Some(Data::Login(login)) => match &challenge {
                        Some(hash) => login_from_ui(&interface, hash, login, remote_host, remote_port, mode, &targets, &mut trust, &mut stream).await,
                        None => pending_login = Some(login),
                    },
                    // The Close is the listener's, which never sees it once the login has
                    // taken it: end the login and have the listener stop.
                    Some(Data::Close) => {
                        *close_port_forward = true;
                        return Ok(None);
                    }
                    Some(Data::Message(msg)) => {
                        let msg = trust.outgoing(msg);
                        allow_err!(stream.send(&msg).await);
                    }
                    _ => {}
                }
            },
            // Stop pulling once the pre-read buffer is a window deep; the
            // rest waits in the kernel until the channel opens. A local EOF
            // no longer aborts the login: the tunnel may still be wanted.
            res = async {
                match forward {
                    LocalForward::Tcp(socket) => socket.next().await,
                    LocalForward::Udp { .. } => std::future::pending().await,
                }
            }, if !local_eof && buffer.len() < CHANNEL_WINDOW as usize => {
                if let Some(Ok(bytes)) = res {
                    buffer.extend(bytes);
                } else {
                    local_eof = true;
                }
            },
        }
    }
    Ok(Some(LoginOutcome {
        stream,
        kcp,
        mux,
        multi_target,
        udp,
        targets,
        prebuf: buffer,
        local_eof,
    }))
}

/// Today's raw pipe, for peers without multiplexing.
fn run_legacy(
    outcome: LoginOutcome,
    forward: Framed<TcpStream, BytesCodec>,
    addr: std::net::SocketAddr,
    interface: impl Interface,
) {
    let mut stream = outcome.stream;
    let prebuf = outcome.prebuf;
    let kcp = outcome.kcp;
    tokio::spawn(async move {
        let _kcp = kcp;
        stream.set_raw();
        if !prebuf.is_empty() {
            allow_err!(stream.send_bytes(prebuf.into()).await);
        }
        if let Err(err) = run_forward(forward, stream).await {
            interface.msgbox("error", "Error", &err.to_string(), "");
        }
        log::info!("connection from {:?} closed", addr);
    });
}

struct LoginOutcome {
    stream: Stream,
    // Drives a KCP stream's UDP I/O; dropping it kills the stream.
    kcp: Option<crate::kcp_stream::KcpStream>,
    mux: bool,
    multi_target: bool,
    udp: bool,
    targets: Vec<PortForwardTarget>,
    prebuf: Vec<u8>,
    local_eof: bool,
}

fn peer_supports_mux(pi: &PeerInfo) -> bool {
    pi.features.as_ref().map(|f| f.port_forward_mux).unwrap_or(false)
}

fn peer_supports_multi_target(pi: &PeerInfo) -> bool {
    pi.features.as_ref().is_some_and(|f| f.port_forward_mux && f.port_forward_multi_target)
}

/// `into_inner()` would drop bytes the codec pulled but never yielded.
fn take_socket(forward: Framed<TcpStream, BytesCodec>, mut prebuf: Vec<u8>) -> (TcpStream, Vec<u8>) {
    let parts = forward.into_parts();
    prebuf.extend_from_slice(&parts.read_buf);
    (parts.io, prebuf)
}

/// The controlling side's `enable-port-forward-mux`: on unless set to `N`.
pub fn mux_enabled() -> bool {
    use hbb_common::config::{option2bool, LocalConfig};
    use base::config::keys;
    option2bool(
        keys::OPTION_ENABLE_PORT_FORWARD_MUX,
        &LocalConfig::get_option(keys::OPTION_ENABLE_PORT_FORWARD_MUX),
    )
}

/// The port-forward window's last step, called right before its io_loop
/// returns (`ui_session_interface.rs`).
///
/// Why wait 100ms: that io_loop runs on a current_thread runtime that is
/// dropped the moment it returns, and every task still on it (the mappings,
/// their tunnels) is dropped with it, never polled again. A KCP tunnel tells
/// its peer it is closing from its own task,
/// `port_forward_mux::send_kcp_close_reason`: a send bounded by 30ms, then a
/// 30ms flush, because KCP only queues the message and its FIN dies with the
/// KCP handle. Without this wait that never runs, and the peer holds the
/// connection until its own timeout. 100ms is those 60ms plus room for the
/// listeners to act on the Close; it is a bound, not a measurement, and
/// missing it is no worse than not waiting. Which mappings ran over KCP is
/// not known there, so every port-forward window waits; waiting on the tasks
/// themselves instead would mean keeping all their handles.
pub async fn wait_for_tunnel_close_reasons() {
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
}

async fn run_forward(forward: Framed<TcpStream, BytesCodec>, stream: Stream) -> ResultType<()> {
    log::info!("new port forwarding connection started");
    let mut forward = forward;
    let mut stream = stream;
    loop {
        tokio::select! {
            res = forward.next() => {
                if let Some(Ok(bytes)) = res {
                    allow_err!(stream.send_bytes(bytes.into()).await);
                } else {
                    break;
                }
            },
            res = stream.next() => {
                if let Some(Ok(bytes)) = res {
                    allow_err!(forward.send(bytes).await);
                } else {
                    break;
                }
            },
        }
    }
    Ok(())
}

#[cfg(test)]
mod login_tests {
    use super::*;
    use async_trait::async_trait;
    use hbb_common::{
        sodiumoxide::crypto::secretbox,
        tcp::FramedStream,
        tokio::{io::{AsyncReadExt, AsyncWriteExt}, time::{sleep, Duration}},
    };
    use sha2::{Digest, Sha256};

    /// A window's interface over its shared handler. `handle_hash` can pause
    /// before building the login, where the real one looks passwords up.
    #[derive(Clone)]
    struct Ui {
        lc: Arc<RwLock<LoginConfigHandler>>,
        pause: Duration,
    }

    #[async_trait]
    impl Interface for Ui {
        fn send(&self, _data: Data) {}
        fn msgbox(&self, _msgtype: &str, _title: &str, _text: &str, _link: &str) {}
        fn handle_login_error(&self, _err: &str) -> bool {
            false
        }
        fn handle_peer_info(&self, _pi: PeerInfo) {}
        fn set_multiple_windows_session(&self, _sessions: Vec<WindowsSession>) {}
        async fn handle_hash(&self, pass: &str, hash: Hash, trust: &mut crate::trusted_devices::client::Session, peer: &mut Stream) -> bool {
            sleep(self.pause).await;
            crate::client::handle_hash(self.lc.clone(), pass, hash, self, trust, peer).await
        }
        async fn handle_login_from_ui(
            &self,
            os_username: String,
            os_password: String,
            password: String,
            remember: bool,
            trust: &mut crate::trusted_devices::client::Session,
            peer: &mut Stream,
        ) {
            crate::client::handle_login_from_ui(
                self.lc.clone(),
                os_username,
                os_password,
                password,
                remember,
                trust,
                peer,
            )
            .await.unwrap();
        }
        async fn handle_test_delay(&self, _t: TestDelay, _peer: &mut Stream) {}
        fn get_lch(&self) -> Arc<RwLock<LoginConfigHandler>> {
            self.lc.clone()
        }
    }

    fn window() -> Ui {
        let mut lc = LoginConfigHandler::default();
        lc.conn_type = ConnType::PORT_FORWARD;
        Ui {
            lc: Arc::new(RwLock::new(lc)),
            pause: Duration::ZERO,
        }
    }

    /// (our end, the peer's end) of one connection.
    async fn loopback() -> (Stream, Stream) {
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = l.local_addr().unwrap();
        let client = tokio::net::TcpStream::connect(addr).await.unwrap();
        let (server, _) = l.accept().await.unwrap();
        (
            Stream::Tcp(FramedStream::from(client, addr)),
            Stream::Tcp(FramedStream::from(server, addr)),
        )
    }

    async fn login_at(peer: &mut Stream) -> LoginRequest {
        let bytes = peer.next().await.unwrap().unwrap();
        Message::parse_from_bytes(&bytes)
            .unwrap()
            .login_request()
            .clone()
    }

    fn target(lr: &LoginRequest) -> (String, i32) {
        (lr.port_forward().host.clone(), lr.port_forward().port)
    }

    fn hash(challenge: &str) -> Hash {
        Hash {
            salt: "salt".to_owned(),
            challenge: challenge.to_owned(),
            ..Default::default()
        }
    }

    /// What the peer expects for password `pw` under `hash(challenge)`.
    fn digest(challenge: &str) -> Vec<u8> {
        let mut h = Sha256::new();
        h.update("pw");
        h.update("salt");
        let salted = h.finalize();
        let mut h2 = Sha256::new();
        h2.update(&salted[..]);
        h2.update(challenge);
        h2.finalize()[..].to_vec()
    }

    #[test]
    fn mappings_logging_in_at_once_each_carry_their_own_target() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            let mut ui = window();
            ui.pause = Duration::from_millis(50);
            let (mut a, mut a_peer) = loopback().await;
            let (mut b, mut b_peer) = loopback().await;
            let (mut a_trust, mut b_trust) = Default::default();
            tokio::join!(
                login_with_hash(&ui, "pw", hash("a"), "a", 1, PortForwardMode::Raw, &[], &mut a_trust, &mut a),
                login_with_hash(&ui, "pw", hash("b"), "b", 2, PortForwardMode::Raw, &[], &mut b_trust, &mut b),
            );
            assert_eq!(target(&login_at(&mut a_peer).await), ("a".to_owned(), 1));
            assert_eq!(target(&login_at(&mut b_peer).await), ("b".to_owned(), 2));
        });
    }

    #[test]
    fn a_mapping_answers_the_prompt_with_its_own_challenge() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            let ui = window();
            let (mut a, mut a_peer) = loopback().await;
            let (mut b, mut b_peer) = loopback().await;
            // A's hash arrived last, so it is the one the handler holds.
            assert!(login_with_hash(&ui, "pw", hash("a"), "a", 1, PortForwardMode::Raw, &[], &mut Default::default(), &mut a).await);
            login_at(&mut a_peer).await;
            let typed = (String::new(), String::new(), "pw".to_owned(), false);
            login_from_ui(&ui, &hash("b"), typed, "b", 2, PortForwardMode::Raw, &[], &mut Default::default(), &mut b).await;
            let lr = login_at(&mut b_peer).await;
            assert_eq!(lr.password, digest("b"));
            assert_eq!(target(&lr), ("b".to_owned(), 2));
        });
    }

    #[test]
    fn a_probing_login_asks_for_the_tunnel() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            let ui = window();
            let (mut a, mut a_peer) = loopback().await;
            assert!(login_with_hash(&ui, "pw", hash("a"), "a", 1, PortForwardMode::MultiTarget, &[], &mut Default::default(), &mut a).await);
            let login = login_at(&mut a_peer).await;
            assert!(login.port_forward().multiplex && login.port_forward().multi_target);
            assert!(login_with_hash(&ui, "pw", hash("a"), "a", 1, PortForwardMode::Multiplex, &[], &mut Default::default(), &mut a).await);
            let login = login_at(&mut a_peer).await;
            assert!(login.port_forward().multiplex && !login.port_forward().multi_target);
            ui.lc.write().unwrap().conn_type = ConnType::RDP;
            assert!(login_with_hash(&ui, "pw", hash("b"), "", 3389, PortForwardMode::MultiTarget, &[], &mut Default::default(), &mut a).await);
            assert!(!login_at(&mut a_peer).await.port_forward().multi_target);
        });
    }

    #[test]
    fn old_mux_peers_keep_separate_tunnels() {
        let mut peer = PeerInfo::new();
        peer.features = Some(Features {
            port_forward_mux: true,
            port_forward_multi_target: true,
            ..Default::default()
        }).into();
        assert!(peer_supports_multi_target(&peer));
        peer.features.as_mut().unwrap().port_forward_multi_target = false;
        assert!(peer_supports_mux(&peer) && !peer_supports_multi_target(&peer));
    }

    #[tokio::test]
    async fn legacy_tcp_rule_keeps_other_tcp_listeners_single_target() {
        let mut rules = vec![(8080, "[fe80::1%3]".to_owned(), 80)];
        let (mode, targets) = shared_login("localhost", 443, false, &rules).unwrap();
        let ui = window();
        let (mut client, mut peer) = loopback().await;
        assert!(login_with_hash(&ui, "pw", hash("a"), "localhost", 443, mode, &targets,
            &mut Default::default(), &mut client).await);
        let login = login_at(&mut peer).await;
        assert_eq!(target(&login), ("localhost".into(), 443));
        let pf = login.port_forward();
        assert!(pf.multiplex && !pf.multi_target && pf.targets.is_empty());
        rules.push((-5300, "localhost".to_owned(), 53));
        assert!(shared_login("localhost", 443, false, &rules).is_err());
        assert!(shared_login("localhost", 53, true, &rules).is_err());
    }

    #[tokio::test]
    async fn udp_login_and_password_retry_keep_the_same_mixed_targets() {
        let ui = window();
        let rules = vec![
            (5300, String::new(), 53),
            (-5300, String::new(), 53),
            (-5301, "bad host".into(), 53),
        ];
        let targets = login_targets("", 53, true, &rules).unwrap();
        let (mut client, mut peer) = loopback().await;
        let mut trust = Default::default();
        let mode = PortForwardMode::MultiTarget;
        assert!(login_with_hash(&ui, "pw", hash("a"), "", 53, mode, &targets, &mut trust, &mut client).await);
        let login = login_at(&mut peer).await;
        assert_eq!(target(&login), ("127.0.0.1".into(), -1));
        let pf = login.port_forward();
        assert!(base::port_forward::valid_targets(pf));
        assert_eq!(pf.targets.len(), 2);
        assert!(pf.targets[0].udp && !pf.targets[1].udp);
        assert!(pf.targets.iter().all(|t| t.host == "localhost" && t.port == 53));

        let typed = (String::new(), String::new(), "pw".to_owned(), false);
        login_from_ui(&ui, &hash("a"), typed, "", 53, mode, &targets, &mut trust, &mut client).await;
        assert_eq!(login_at(&mut peer).await.port_forward(), pf);
        let targets = login_targets("", 53, false, &rules).unwrap();
        assert!(login_with_hash(&ui, "pw", hash("b"), "", 53, mode, &targets, &mut trust, &mut client).await);
        let login = login_at(&mut peer).await;
        assert_eq!(target(&login), ("localhost".into(), 53));
        assert!(base::port_forward::valid_targets(login.port_forward()));
    }

    #[tokio::test]
    async fn tcp_and_udp_listeners_share_one_encrypted_tunnel_until_the_last_closes() {
        use crate::port_forward_mux::{data_msg, opened_msg};

        async fn frame(peer: &mut Stream) -> PortForwardChannel {
            loop {
                let bytes = peer.next().await.unwrap().unwrap();
                let msg = Message::parse_from_bytes(&bytes).unwrap();
                if !msg.port_forward_channel().has_window_update() {
                    return msg.port_forward_channel().clone();
                }
            }
        }

        timeout(5000, async {
            let ui = window();
            ui.lc.write().unwrap().port_forward_mux = true;
            let mut window = Weak::new();
            let pool = TunnelPool::join(&mut window);
            // Both accepts arrive while the first login is still in flight.
            let (_, permit) = pool.claim().await;
            let mut apps = Vec::new();
            for target in [80, 443] {
                let probe = tcp::new_listener("127.0.0.1:0", false).await.unwrap();
                let addr = probe.local_addr().unwrap();
                drop(probe);
                let (tx, rx) = mpsc::unbounded_channel();
                tokio::spawn(listen(
                    String::new(), String::new(), addr.port().into(), ui.clone(), rx,
                    "", "", ui.lc.clone(), "localhost".into(), target, Some(TunnelPool::join(&mut window)),
                ));
                let app = loop {
                    if let Ok(socket) = TcpStream::connect(addr).await {
                        break socket;
                    }
                    sleep(Duration::from_millis(5)).await;
                };
                apps.push((tx, app));
            }
            let (mut stream, mut peer) = loopback().await;
            let key = secretbox::gen_key();
            stream.set_key(key.clone());
            peer.set_key(key);
            *pool.targets.write().unwrap() = login_targets("", 80, false, &[
                (8443, "localhost".into(), 443), (-8443, "localhost".into(), 443),
            ]).unwrap();
            pool.tunnel.set_muxed_udp(stream, None, ui.clone());
            drop(permit);
            drop(pool);

            let mut ids = std::collections::HashMap::new();
            for _ in 0..2 {
                let msg = frame(&mut peer).await;
                let open = msg.open();
                assert_eq!(open.host, "localhost");
                ids.insert(open.port, open.channel_id);
                peer.send(&opened_msg(open.channel_id, true, "", CHANNEL_WINDOW)).await.unwrap();
            }
            assert_ne!(ids[&80], ids[&443]);
            let probe = UdpSocket::bind("127.0.0.1:0").await.unwrap();
            let addr = probe.local_addr().unwrap();
            let app = UdpSocket::bind("127.0.0.1:0").await.unwrap();
            drop(probe);
            let (tx, rx) = mpsc::unbounded_channel();
            let listener = listen(
                String::new(), String::new(), -i32::from(addr.port()), ui.clone(), rx,
                "", "", ui.lc.clone(), String::new(), 443, Some(TunnelPool::join(&mut window)),
            );
            let id = tokio::select! {
                biased;
                result = listener => panic!("UDP listener stopped: {:?}", result),
                id = async {
                    app.send_to(b"hello", addr).await.unwrap();
                    let msg = frame(&mut peer).await;
                    let open = msg.open();
                    assert!(open.udp && open.host == "localhost" && open.port == 443);
                    assert_ne!(open.channel_id, ids[&443]);
                    peer.send(&opened_msg(open.channel_id, true, "", CHANNEL_WINDOW)).await.unwrap();
                    let data = frame(&mut peer).await;
                    assert_eq!(data.data().channel_id, open.channel_id);
                    assert_eq!(data.data().data.as_ref(), b"hello");
                    peer.send(&data_msg(open.channel_id, Bytes::from_static(b"world"))).await.unwrap();
                    let mut buf = [0; 16];
                    let (n, sender) = app.recv_from(&mut buf).await.unwrap();
                    assert_eq!(sender, addr);
                    assert_eq!(&buf[..n], b"world");
                    open.channel_id
                } => id
            };
            drop(tx);
            assert_eq!(frame(&mut peer).await.close().channel_id, id);
            apps[0].0.send(Data::Close).unwrap();
            assert_eq!(frame(&mut peer).await.close().channel_id, ids[&80]);
            assert_eq!(apps[0].1.read(&mut [0]).await.unwrap(), 0);
            apps[1].1.write_all(b"ping").await.unwrap();
            let reply = frame(&mut peer).await;
            assert_eq!(reply.data().channel_id, ids[&443]);
            assert_eq!(reply.data().data.as_ref(), b"ping");
            peer.send(&data_msg(ids[&443], b"pong".to_vec().into())).await.unwrap();
            let mut buf = [0; 4];
            apps[1].1.read_exact(&mut buf).await.unwrap();
            assert_eq!(&buf, b"pong");
            apps[1].0.send(Data::Close).unwrap();
            while let Some(Ok(_)) = peer.next().await {}
        }).await.unwrap();
    }
}
