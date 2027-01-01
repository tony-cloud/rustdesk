//! One X11 desktop and USB import. Only the supervisor owns VHCI.
use crate::{client::secure_lan::is_lan_ip, server};
use base::message_proto::{message, misc, usb_bootstrap::Kind, Message};
use hbb_common::{
    anyhow::{bail, ensure, Context},
    base64::{engine::general_purpose::STANDARD, Engine},
    config::Config,
    libc, password_security,
    rendezvous_proto::ControlPermissions,
    sodiumoxide::randombytes,
    tokio::{
        self,
        net::{TcpListener, TcpStream, UnixStream},
        process::Command,
        signal::unix::{signal, SignalKind},
        sync::oneshot,
        task::JoinSet,
        time::timeout,
    },
    ResultType, Stream,
};
use std::{
    cell::RefCell,
    fs::{self, File, OpenOptions},
    io::{self, Write},
    net::SocketAddr,
    os::{
        fd::{AsFd, AsRawFd, OwnedFd},
        unix::{fs::OpenOptionsExt, net::UnixStream as LeaseSocket},
    },
    path::Path,
    process::Stdio,
    sync::Arc,
    time::Duration,
};
use tcdesk_usb::{
    headless::{self, HeadlessParent},
    Grant,
};

const STARTUP: Duration = Duration::from_secs(120);
const USAGE: &str = "Usage: tcdesk-usb-host --listen IP:PORT --vid HEX --pid HEX --uid UID --gid GID --display :N --xauthority PATH --credentials NEW_FILE [--reconnect]";

struct Offer {
    socket: LeaseSocket,
    vid: u16,
    pid: u16,
    reconnect: bool,
    owner: oneshot::Sender<(HeadlessParent, oneshot::Receiver<()>)>,
}

enum Role {
    Desktop {
        id: String,
        offer: RefCell<Option<Offer>>,
    },
    Redemption,
}

// create_tcp_connection awaits Connection::start inline. Spawned workers and
// the regular desktop listener never inherit this authorization.
tokio::task_local! { static ROLE: Role; }

pub(crate) fn scoped() -> bool {
    ROLE.try_with(|_| ()).is_ok()
}

pub(crate) fn allows(msg: &Message, authorized: bool, tried_login: bool) -> bool {
    ROLE.try_with(|role| match role {
        Role::Redemption => {
            !authorized && msg.usb_bootstrap().kind.enum_value() == Ok(Kind::Redeem)
        }
        Role::Desktop { id, .. } => match msg.union.as_ref() {
            Some(message::Union::LoginRequest(lr)) => {
                !authorized
                    && !tried_login
                    && &lr.username == id
                    && crate::is_valid_untrusted_peer_id(&lr.my_id)
                    && lr.session_id != 0
                    && lr.password.len() == 32
                    && lr.union.is_none()
                    && lr.option.is_none()
                    && lr.os_login.is_none()
                    && lr.hwid.is_empty()
                    && lr.remember_v2.is_empty()
                    && !lr.trusted_device_v2_supported
                    && lr.trusted_device_v2_token.is_empty()
            }
            Some(message::Union::TestDelay(_)) => true,
            Some(message::Union::UsbBootstrap(record)) => {
                authorized && record.kind.enum_value() == Ok(Kind::Request)
            }
            Some(message::Union::Misc(m)) => {
                authorized
                    && matches!(
                        m.union.as_ref(),
                        Some(misc::Union::VideoReceived(_) | misc::Union::CloseReason(_))
                    )
            }
            _ => false,
        },
    })
    .unwrap_or(true)
}

pub(crate) fn import(
    peer: String,
    publish: Arc<dyn Fn(Grant) -> io::Result<()> + Send + Sync>,
) -> Result<oneshot::Sender<()>, String> {
    let offer = ROLE
        .with(|role| match role {
            Role::Desktop { offer, .. } => offer.borrow_mut().take(),
            Role::Redemption => None,
        })
        .ok_or("USB import unavailable")?;
    let parent = headless::host_import(
        peer,
        publish,
        offer.vid,
        offer.pid,
        offer.socket,
        offer.reconnect,
    )?;
    let (guard, revoked) = oneshot::channel();
    offer
        .owner
        .send((parent, revoked))
        .map_err(|_| "Desktop closed")?;
    eprintln!("usb_control");
    Ok(guard)
}

async fn connection(
    role: Role,
    server: server::ServerPtr,
    stream: TcpStream,
    peer: SocketAddr,
) -> ResultType<()> {
    stream.set_nodelay(true)?;
    let local = stream.local_addr()?;
    let meta = server::ConnectionMeta {
        secure_lan: true,
        control_permissions: Some(ControlPermissions {
            // Each two-bit permission uses 01 for disabled and 00 for inherited.
            permissions: 0x5555_5555_5555_5555,
            ..Default::default()
        }),
        ..Default::default()
    };
    ROLE.scope(
        role,
        server::create_tcp_connection(server, Stream::from(stream, local), peer, true, meta),
    )
    .await
}

async fn desktop(addr: SocketAddr, vid: u16, pid: u16, reconnect: bool) -> ResultType<()> {
    ensure!(
        unsafe {
            libc::geteuid() != 0
                && libc::getegid() != 0
                && libc::getgroups(0, std::ptr::null_mut()) == 0
        },
        "Desktop requires an unprivileged user with no supplementary groups"
    );
    let socket = LeaseSocket::from(io::stdin().as_fd().try_clone_to_owned()?);
    let mut credentials = File::from(io::stdout().as_fd().try_clone_to_owned()?);
    let null = OpenOptions::new()
        .read(true)
        .write(true)
        .open("/dev/null")?;
    for fd in [0, 1] {
        if unsafe { libc::dup2(null.as_raw_fd(), fd) } < 0 {
            return Err(io::Error::last_os_error().into());
        }
    }
    ensure!(
        UnixStream::from_std(socket.try_clone()?)?
            .peer_cred()?
            .uid()
            == 0,
        "Desktop requires the supervisor socket"
    );
    ensure!(
        hbb_common::sodiumoxide::init().is_ok(),
        "Cannot initialize encrypted LAN"
    );
    let listener = TcpListener::bind(addr).await?;
    let id = uuid::Uuid::new_v4().simple().to_string();
    Config::set_id(&id);
    Config::set_option(
        "verification-method".into(),
        "use-temporary-password".into(),
    );
    Config::set_option("approve-mode".into(), "password".into());
    let public = STANDARD.encode(Config::get_key_pair().1);
    let password = STANDARD.encode(randombytes::randombytes(32));
    *password_security::TEMPORARY_PASSWORD.write().unwrap() = password.clone();
    let server = server::new();
    writeln!(credentials, "{id}\n{public}\n{password}")?;
    drop(credentials);
    eprintln!("host_ready");

    let (stream, peer) = timeout(STARTUP, listener.accept()).await??;
    ensure!(is_lan_ip(peer.ip()), "Expected a LAN viewer");
    let (owner, ready) = oneshot::channel();
    let offer = Offer {
        socket,
        vid,
        pid,
        reconnect,
        owner,
    };
    let desktop = connection(
        Role::Desktop {
            id,
            offer: RefCell::new(Some(offer)),
        },
        server.clone(),
        stream,
        peer,
    );
    tokio::pin!(desktop);
    let (mut parent, mut revoked) = tokio::select! {
        result = &mut desktop => {
            result?;
            bail!("Desktop ended before USB import");
        }
        result = timeout(STARTUP, ready) => result??,
    };
    let mut children = JoinSet::new();
    let result = {
        let lifecycle = async {
            parent
                .wait_active(STARTUP)
                .await
                .map_err(|e| hbb_common::anyhow::anyhow!(e))?;
            eprintln!("usb_active");
            parent
                .ended()
                .await
                .map_err(|e| hbb_common::anyhow::anyhow!(e))
        };
        tokio::pin!(lifecycle);
        loop {
            tokio::select! {
                result = &mut desktop => {
                    result?;
                    break revoked.try_recv().context("Desktop disconnected during USB sharing");
                }
                result = &mut revoked => break result.context("Desktop disconnected during USB sharing"),
                result = &mut lifecycle => break result,
                incoming = listener.accept(), if children.len() < 8 => {
                    let (stream, addr) = incoming?;
                    if addr.ip() == peer.ip() {
                        children.spawn(connection(Role::Redemption, server.clone(), stream, addr));
                    }
                }
                Some(done) = children.join_next() => {
                    if done?.is_err() {
                        hbb_common::log::trace!("USB redemption connection closed");
                    }
                }
            }
        }
    };
    parent
        .shutdown()
        .await
        .map_err(|e| hbb_common::anyhow::anyhow!(e))?;
    children.shutdown().await;
    result
}

async fn supervise(
    args: &[String],
    vid: u16,
    pid: u16,
    profile: &Path,
    credentials: File,
    reconnect: bool,
) -> ResultType<()> {
    let uid = args[7].parse::<u32>()?;
    let gid = args[9].parse::<u32>()?;
    ensure!(uid != 0 && gid != 0, "Choose an unprivileged UID and GID");
    ensure!(
        args[11]
            .strip_prefix(':')
            .is_some_and(|n| n.parse::<u16>().is_ok())
            && Path::new(&args[13]).is_absolute(),
        "Expected a local X11 display and absolute authority path"
    );
    std::os::unix::fs::chown(profile, Some(uid), Some(gid))?;
    let (channel, socket) = UnixStream::pair()?;
    let mut term = signal(SignalKind::terminate())?;
    let mut interrupt = signal(SignalKind::interrupt())?;
    let mut command = Command::new("/proc/self/exe");
    command
        .arg("--desktop")
        .args(&args[..6])
        .args(reconnect.then_some("--reconnect"))
        .env_clear()
        .env("HOME", profile)
        .env("XDG_CONFIG_HOME", profile)
        .env("XDG_RUNTIME_DIR", profile)
        .env("PATH", "/usr/bin:/bin")
        .env("DISPLAY", &args[11])
        .env("XAUTHORITY", &args[13])
        .env("XDG_SESSION_TYPE", "x11")
        .env("RUSTDESK_FORCED_DISPLAY_SERVER", "x11")
        .current_dir("/")
        .gid(gid)
        .uid(uid)
        .stdin(Stdio::from(OwnedFd::from(socket.into_std()?)))
        .stdout(Stdio::from(credentials))
        .kill_on_drop(true);
    let supervisor = std::process::id();
    // Command drops supplementary groups with the UID. Prevent any later
    // setuid exec, and close the desktop if its supervisor disappears.
    unsafe {
        command.pre_exec(move || {
            if libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) != 0
                || libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL) != 0
            {
                return Err(io::Error::last_os_error());
            }
            if libc::getppid() as u32 != supervisor {
                return Err(io::ErrorKind::Interrupted.into());
            }
            Ok(())
        });
    }
    let mut child = command.spawn()?;
    drop(command);
    let (exit, exited) = oneshot::channel();
    let lease = headless::lease::serve(channel, vid, pid, exited, reconnect);
    tokio::pin!(lease);
    let status = tokio::select! {
        result = &mut lease => {
            let status = match timeout(Duration::from_secs(5), child.wait()).await {
                Ok(status) => status?,
                Err(_) => {
                    child.kill().await?;
                    result?;
                    bail!("Desktop did not exit after the lease ended");
                }
            };
            result?;
            status
        }
        status = child.wait() => {
            let _ = exit.send(());
            lease.await?;
            status?
        }
        _ = async { tokio::select! { _ = term.recv() => (), _ = interrupt.recv() => () } } => {
            let killed = child.kill().await;
            let _ = exit.send(());
            lease.await?;
            killed?;
            bail!("Host interrupted");
        }
    };
    ensure!(status.success(), "Desktop session failed");
    Ok(())
}

fn parse_args(args: &[String]) -> ResultType<(&[String], bool, bool)> {
    let (desktop_child, args) = match args {
        [flag, rest @ ..] if flag == "--desktop" => (true, rest),
        other => (false, other),
    };
    let (args, reconnect) = match args {
        [rest @ .., flag] if flag == "--reconnect" => (rest, true),
        _ => (args, false),
    };
    let flags = [
        "--listen",
        "--vid",
        "--pid",
        "--uid",
        "--gid",
        "--display",
        "--xauthority",
        "--credentials",
    ];
    let flags = if desktop_child {
        &flags[..3]
    } else {
        &flags[..]
    };
    ensure!(
        args.len() == flags.len() * 2 && args.iter().step_by(2).eq(flags.iter().copied()),
        USAGE
    );
    Ok((args, desktop_child, reconnect))
}

pub async fn run() -> ResultType<()> {
    use std::os::unix::fs::DirBuilderExt;

    let args: Vec<_> = std::env::args().skip(1).collect();
    if args == ["--help"] {
        println!("{USAGE}");
        return Ok(());
    }
    let (args, desktop_child, reconnect) = parse_args(&args)?;
    let addr = args[1].parse::<SocketAddr>()?;
    ensure!(
        is_lan_ip(addr.ip()) && addr.port() != 0,
        "Choose a LAN address and port"
    );
    ensure!(args[3].len() == 4 && args[5].len() == 4, USAGE);
    let vid = u16::from_str_radix(&args[3], 16)?;
    let pid = u16::from_str_radix(&args[5], 16)?;
    if desktop_child {
        return desktop(addr, vid, pid, reconnect).await;
    }
    ensure!(
        unsafe { libc::geteuid() == 0 },
        "VHCI supervisor requires root"
    );
    let path = Path::new(&args[15]);
    ensure!(path.is_absolute(), "Choose an absolute credentials path");
    let profile = Path::new("/run").join(format!("tcdesk-usb-{}", uuid::Uuid::new_v4()));
    let credentials = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
        .context("Cannot create credentials file")?;
    let result = async {
        fs::DirBuilder::new().mode(0o700).create(&profile)?;
        let result = supervise(args, vid, pid, &profile, credentials, reconnect).await;
        fs::remove_dir_all(&profile)?;
        result
    }
    .await;
    match fs::remove_file(path) {
        Ok(()) => (),
        Err(e) if e.kind() == io::ErrorKind::NotFound => (),
        Err(e) => return Err(e.into()),
    }
    result?;
    eprintln!("host_stopped");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use base::message_proto::LoginRequest;

    #[test]
    fn reconnect_is_an_optional_trailing_flag_for_both_processes() {
        for args in [
            "--listen ip --vid 0001 --pid 0002 --uid 1 --gid 2 --display :0 --xauthority /x --credentials /c",
            "--desktop --listen ip --vid 0001 --pid 0002",
        ] {
            let mut args: Vec<_> = args.split_whitespace().map(String::from).collect();
            assert!(!parse_args(&args).unwrap().2);
            args.push("--reconnect".into());
            assert!(parse_args(&args).unwrap().2);
            args.push("--reconnect".into());
            assert!(parse_args(&args).is_err());
        }
    }

    fn login() -> Message {
        let mut message = Message::new();
        message.set_login_request(LoginRequest {
            username: "host".into(),
            my_id: "viewer".into(),
            password: vec![1; 32].into(),
            session_id: 1,
            ..Default::default()
        });
        message
    }

    #[test]
    fn cli_allows_one_password_login_without_desktop_control() {
        let mut msg = login();
        let role = Role::Desktop {
            id: "host".into(),
            offer: RefCell::new(None),
        };
        ROLE.sync_scope(role, || {
            assert!(allows(&msg, false, false));
            assert!(!allows(&msg, false, true));
            assert!(!allows(&msg, true, true));
            msg.mut_login_request()
                .set_file_transfer(Default::default());
            assert!(!allows(&msg, false, false));
            msg.set_key_event(Default::default());
            assert!(!allows(&msg, true, true));
            msg.mut_misc().set_video_received(true);
            assert!(allows(&msg, true, true));
            msg.mut_usb_bootstrap().kind = Kind::Request.into();
            assert!(!allows(&msg, false, false));
            assert!(allows(&msg, true, true));
        });
    }

    #[test]
    fn only_usb_redemptions_can_follow_the_first_connection() {
        let mut msg = login();
        ROLE.sync_scope(Role::Redemption, || {
            assert!(!allows(&msg, false, false));
            msg.mut_usb_bootstrap().kind = Kind::Request.into();
            assert!(!allows(&msg, false, false));
            msg.mut_usb_bootstrap().kind = Kind::Redeem.into();
            assert!(allows(&msg, false, false));
        });
        assert!(allows(&login(), true, true));
    }
}
