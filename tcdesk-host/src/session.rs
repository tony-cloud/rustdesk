use crate::{files, forward, terminal, Settings};
use base::message_proto::{
    login_request, message, Features, Hash, LoginRequest, LoginResponse, Message, PeerInfo,
    TestDelay,
};
use hbb_common::{
    anyhow::{ensure, Context},
    bail,
    protobuf::Message as _,
    rendezvous_proto::{control_permissions::Permission, ControlPermissions},
    sha2::{Digest, Sha256},
    sodiumoxide::utils::memcmp,
    uuid::Uuid,
    ResultType, Stream,
};
use std::{
    net::SocketAddr,
    sync::Mutex,
    time::{Duration, Instant},
};
use tokio::time::timeout;

pub async fn next(stream: &mut Stream) -> ResultType<Message> {
    loop {
        // The viewer expects traffic within 18 seconds, even at a password prompt.
        let bytes = match timeout(Duration::from_secs(5), stream.next()).await {
            Ok(data) => data.context("Peer disconnected")??,
            Err(_) => {
                let mut ping = Message::new();
                ping.set_test_delay(TestDelay::new());
                stream.send(&ping).await?;
                stream
                    .next_timeout(115_000)
                    .await
                    .context("Peer disconnected or timed out")??
            }
        };
        if bytes.is_empty() {
            continue;
        }
        let msg = Message::parse_from_bytes(&bytes)?;
        if let Some(message::Union::TestDelay(delay)) = &msg.union {
            if delay.from_client {
                stream.send(&msg).await?;
            }
            continue;
        }
        return Ok(msg);
    }
}

pub(crate) async fn respond(stream: &mut Stream, response: LoginResponse) -> ResultType<()> {
    let mut msg = Message::new();
    msg.set_login_response(response);
    stream.send(&msg).await
}

pub(crate) async fn deny(stream: &mut Stream, reason: &str) -> ResultType<()> {
    let mut response = LoginResponse::new();
    response.set_error(reason.to_owned());
    respond(stream, response).await
}

pub(crate) fn permitted(permissions: Option<&ControlPermissions>, mode: Permission) -> bool {
    // An unset role inherits the local choice. A role cannot enable a disabled service.
    permissions.map_or(true, |p| {
        matches!((p.permissions >> (2 * mode as u32)) & 3, 0 | 2)
    })
}

fn mode_for(
    login: &LoginRequest,
    permissions: Option<&ControlPermissions>,
    settings: &Settings,
) -> Option<Permission> {
    if login.username != settings.id
        || login.my_id.trim().is_empty()
        || !login.os_login.username.is_empty()
        || !login.os_login.password.is_empty()
    {
        return None;
    }
    let mode = match login.union.as_ref()? {
        login_request::Union::FileTransfer(_) if settings.file_root.is_some() => Permission::file,
        login_request::Union::Terminal(_) if settings.terminal => Permission::terminal,
        login_request::Union::PortForward(pf)
            if pf.multiplex
                && (!settings.forward.is_empty() || !settings.forward_udp.is_empty()) =>
        {
            Permission::tunnel
        }
        #[cfg(all(feature = "kvm", target_os = "linux"))]
        login_request::Union::ViewCamera(camera)
            if settings.kvm
                && camera
                    .hardware_kvm
                    .as_ref()
                    .is_some_and(|request| request.version == crate::kvm::VERSION) =>
        {
            Permission::camera
        }
        _ => return None,
    };
    permitted(permissions, mode).then_some(mode)
}

fn check_password(expected: &[u8], received: &[u8]) -> Option<bool> {
    // A single budget covers both relay slots and survives reconnects and address changes.
    static FAILURES: Mutex<Option<(Instant, u8)>> = Mutex::new(None);
    let mut failures = FAILURES.lock().unwrap();
    let (start, count) = failures.get_or_insert_with(|| (Instant::now(), 0));
    if start.elapsed() >= Duration::from_secs(60) {
        *start = Instant::now();
        *count = 0;
    }
    if *count >= 6 {
        return None;
    }
    let valid = received.len() == expected.len() && memcmp(received, expected);
    if !valid {
        *count += 1;
    }
    Some(valid)
}

async fn authenticate(
    stream: &mut Stream,
    permissions: Option<&ControlPermissions>,
    settings: &Settings,
) -> ResultType<(Permission, LoginRequest)> {
    let challenge = Uuid::new_v4().simple().to_string();
    let expected = Sha256::new()
        .chain_update(settings.password_h1)
        .chain_update(challenge.as_bytes())
        .finalize();
    let mut msg = Message::new();
    msg.set_hash(Hash {
        salt: settings.salt.clone(),
        challenge,
        ..Default::default()
    });
    stream.send(&msg).await?;
    loop {
        let Some(message::Union::LoginRequest(login)) = next(stream).await?.union else {
            bail!("Expected a login request");
        };
        let Some(mode) = mode_for(&login, permissions, settings) else {
            deny(stream, "No permission for this connection").await?;
            bail!("Connection refused");
        };
        // The viewer sends an empty request while it prompts for a password.
        if login.password.is_empty() {
            continue;
        }
        match check_password(&expected, &login.password) {
            Some(true) => return Ok((mode, login)),
            Some(false) => deny(stream, "Wrong Password").await?,
            None => {
                deny(stream, "Too many attempts. Try again in a minute.").await?;
                bail!("Login rate limit reached");
            }
        }
    }
}

pub async fn serve(
    stream: &mut Stream,
    peer: SocketAddr,
    permissions: Option<ControlPermissions>,
    settings: &Settings,
) -> ResultType<()> {
    ensure!(stream.is_secured(), "Encrypted sessions required");
    ensure!(
        !peer.ip().is_unspecified() && peer.port() != 0,
        "Invalid peer"
    );
    stream.set_send_timeout(15_000);
    let (mode, request) = timeout(
        Duration::from_secs(90),
        authenticate(stream, permissions.as_ref(), settings),
    )
    .await??;
    #[cfg(all(feature = "kvm", target_os = "linux"))]
    if mode == Permission::camera {
        stream.set_max_packet_length(1024 * 1024);
        return crate::kvm::run(stream, &request, permissions, settings).await;
    }
    if mode == Permission::tunnel && forward::validate(&request, settings).is_err() {
        deny(stream, "No permission for this tunnel destination").await?;
        bail!("Tunnel refused");
    }
    let mut response = LoginResponse::new();
    response.set_peer_info(PeerInfo {
        username: hbb_common::whoami::username(),
        hostname: "tcdesk-host".to_owned(),
        platform: "Linux".to_owned(),
        version: env!("CARGO_PKG_VERSION").to_owned(),
        features: Some(Features {
            terminal: mode == Permission::terminal,
            port_forward_mux: mode == Permission::tunnel,
            port_forward_multi_target: mode == Permission::tunnel
                && request.port_forward().multi_target,
            port_forward_udp: mode == Permission::tunnel
                && request.port_forward().targets.iter().any(|t| t.udp),
            ..Default::default()
        })
        .into(),
        ..Default::default()
    });
    stream.set_max_packet_length(1024 * 1024);
    respond(stream, response).await?;
    match mode {
        Permission::file => files::run(stream, &request, settings).await,
        Permission::terminal => terminal::run(stream, &request, settings).await,
        Permission::tunnel => forward::run(stream, &request, settings).await,
        _ => bail!("Unsupported mode"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::settings::test_settings;
    use base::message_proto::{PortForward, PortForwardTarget, Terminal};
    use hbb_common::sodiumoxide::crypto::secretbox;
    use tokio::net::{TcpListener, TcpStream};

    #[tokio::test]
    async fn encrypted_logins_negotiate_only_the_requested_features() {
        check_login(login_request::Union::Terminal(Terminal::new())).await;
        for multi_target in [false, true] {
            check_login(login_request::Union::PortForward(PortForward {
                host: "127.0.0.1".into(),
                port: 8080,
                multiplex: true,
                multi_target,
                ..Default::default()
            }))
            .await;
        }
        check_login(login_request::Union::PortForward(PortForward {
            host: "127.0.0.1".into(),
            port: -1,
            multiplex: true,
            multi_target: true,
            targets: vec![PortForwardTarget {
                host: "127.0.0.1".into(),
                port: 8080,
                udp: true,
                ..Default::default()
            }],
            ..Default::default()
        }))
        .await;
    }

    async fn check_login(mode: login_request::Union) {
        let mut settings = test_settings();
        let udp = matches!(&mode, login_request::Union::PortForward(pf) if !pf.targets.is_empty());
        let addr = "127.0.0.1:8080".parse().unwrap();
        if udp {
            settings.forward_udp.push(addr);
        } else {
            settings.forward.push(addr);
        }
        let server = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = server.local_addr().unwrap();
        let mut viewer = Stream::from(TcpStream::connect(addr).await.unwrap(), addr);
        let (socket, peer) = server.accept().await.unwrap();
        let mut host = Stream::from(socket, addr);
        assert!(serve(&mut host, peer, None, &settings).await.is_err());
        let key = secretbox::gen_key();
        viewer.set_key(key.clone());
        host.set_key(key);
        let client = async {
            let msg = next(&mut viewer).await.unwrap();
            let hash = msg.hash();
            let mut login = LoginRequest {
                username: settings.id.clone(),
                my_id: "123456789".into(),
                ..Default::default()
            };
            login.union = Some(mode);
            let mut request = Message::new();
            request.set_login_request(login.clone());
            viewer.send(&request).await.unwrap();
            login.password = vec![0; 32].into();
            request.set_login_request(login.clone());
            viewer.send(&request).await.unwrap();
            let refused = next(&mut viewer).await.unwrap();
            assert_eq!(refused.login_response().error(), "Wrong Password");
            let first = Sha256::new()
                .chain_update(b"local test password")
                .chain_update(&hash.salt)
                .finalize();
            login.password = Sha256::new()
                .chain_update(first)
                .chain_update(&hash.challenge)
                .finalize()
                .to_vec()
                .into();
            let is_terminal = login.has_terminal();
            let multi_target = login.port_forward().multi_target;
            request.set_login_request(login);
            viewer.send(&request).await.unwrap();
            let response = next(&mut viewer).await.unwrap();
            let features = &response.login_response().peer_info().features;
            assert_eq!(features.terminal, is_terminal);
            assert_eq!(features.port_forward_mux, !is_terminal);
            assert_eq!(features.port_forward_multi_target, multi_target);
            assert_eq!(features.port_forward_udp, udp);
            drop(viewer);
        };
        timeout(Duration::from_secs(5), async {
            let _ = tokio::join!(serve(&mut host, peer, None, &settings), client);
        })
        .await
        .unwrap();
    }

    #[test]
    #[cfg(all(feature = "kvm", target_os = "linux"))]
    fn only_versioned_hardware_kvm_logins_with_camera_permission_are_allowed() {
        use base::message_proto::{HardwareKvmRequest, ViewCamera};

        let mut settings = test_settings();
        settings.kvm = true;
        let mut login = LoginRequest {
            username: settings.id.clone(),
            my_id: "123456789".into(),
            ..Default::default()
        };
        login.set_view_camera(ViewCamera::new());
        assert!(mode_for(&login, None, &settings).is_none());
        login.mut_view_camera().hardware_kvm = Some(HardwareKvmRequest::new()).into();
        assert!(mode_for(&login, None, &settings).is_none());
        login
            .mut_view_camera()
            .hardware_kvm
            .mut_or_insert_default()
            .version = crate::kvm::VERSION;
        assert_eq!(mode_for(&login, None, &settings), Some(Permission::camera));
        let mut policy = ControlPermissions::new();
        policy.permissions = 1 << (2 * Permission::camera as u32);
        assert!(mode_for(&login, Some(&policy), &settings).is_none());
        settings.kvm = false;
        assert!(mode_for(&login, None, &settings).is_none());
    }

    #[test]
    fn desktop_and_disabled_modes_stay_unavailable() {
        let mut settings = test_settings();
        let mut login = LoginRequest {
            username: settings.id.clone(),
            my_id: "123456789".into(),
            ..Default::default()
        };
        assert!(mode_for(&login, None, &settings).is_none());
        login.set_terminal(Terminal::new());
        let mut policy = ControlPermissions::new();
        policy.permissions = 1 << (2 * Permission::terminal as u32);
        assert!(mode_for(&login, Some(&policy), &settings).is_none());
        login.set_file_transfer(Default::default());
        policy.permissions = 2 << (2 * Permission::file as u32);
        assert!(mode_for(&login, Some(&policy), &settings).is_none());
        settings.terminal = false;
        settings.file_root = Some("/srv/files".into());
        login.set_terminal(Terminal::new());
        policy.permissions = 2 << (2 * Permission::terminal as u32);
        assert!(mode_for(&login, Some(&policy), &settings).is_none());
    }
}
