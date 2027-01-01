use crate::lan::{read, Host};
use base::message_proto::{
    login_response, message, misc, usb_bootstrap::Kind, video_frame, LoginRequest, Message, Misc,
    UsbBootstrap, VideoFrame,
};
use hbb_common::{
    anyhow::{ensure, Context},
    bail,
    bytes::Bytes,
    sodiumoxide, toml, ResultType, Stream,
};
use rand::{rngs::OsRng, Rng};
use sha2::{Digest, Sha256};
use std::{
    env,
    io::{self, BufRead, IsTerminal, Read},
    net::SocketAddr,
    sync::Arc,
    time::Duration,
};
use tcdesk_usb::{
    headless::{viewer_export, HeadlessParent},
    Grant,
};
use tokio::{
    sync::mpsc,
    time::{timeout_at, Instant},
};

const USAGE: &str =
    "Usage: tcdesk-usb-share --peer IP:PORT --vid HEX --pid HEX --timeout SECONDS [--reconnect]";

struct Options {
    endpoint: SocketAddr,
    vid: u16,
    pid: u16,
    deadline: Instant,
    reconnect: bool,
}

fn options() -> Option<Options> {
    let mut args = env::args().skip(1);
    let mut value = |flag: &str| (args.next()? == flag).then(|| args.next()).flatten();
    let endpoint = value("--peer")?.parse().ok()?;
    let vid = u16::from_str_radix(&value("--vid")?, 16).ok()?;
    let pid = u16::from_str_radix(&value("--pid")?, 16).ok()?;
    let seconds = value("--timeout")?.parse().ok()?;
    let reconnect = match args.next().as_deref() {
        None => false,
        Some("--reconnect") if args.next().is_none() => true,
        _ => return None,
    };
    if seconds == 0 {
        return None;
    }
    Some(Options {
        endpoint,
        vid,
        pid,
        deadline: Instant::now().checked_add(Duration::from_secs(seconds))?,
        reconnect,
    })
}

fn version() -> ResultType<String> {
    let manifest: toml::Value = toml::from_str(include_str!("../../../../../Cargo.toml"))?;
    let package = manifest
        .get("package")
        .or_else(|| manifest.get("workspace")?.get("package"));
    Ok(package
        .and_then(|p| p.get("version"))
        .and_then(|v| v.as_str())
        .context("Missing application version")?
        .to_owned())
}

// A pending Tokio stdin read would keep the runtime alive past the session deadline.
fn input() -> mpsc::Receiver<String> {
    let (tx, rx) = mpsc::channel(6);
    std::thread::spawn(move || {
        let stdin = io::stdin();
        let mut reader = stdin.lock();
        for _ in 0..6 {
            let mut line = String::new();
            if reader.by_ref().take(8192).read_line(&mut line).is_err() || !line.ends_with('\n') {
                break;
            }
            line.pop();
            if line.ends_with('\r') {
                line.pop();
            }
            if line.is_empty() || tx.blocking_send(line).is_err() {
                break;
            }
        }
    });
    rx
}

async fn line(
    input: &mut mpsc::Receiver<String>,
    deadline: Instant,
) -> Result<String, &'static str> {
    timeout_at(deadline, input.recv())
        .await
        .ok()
        .flatten()
        .ok_or("Missing private input")
}

async fn desktop(stream: &mut Stream) -> ResultType<message::Union> {
    loop {
        match read(stream).await?.union {
            Some(message::Union::TestDelay(t)) if !t.from_client => {
                let mut echo = Message::new();
                echo.set_test_delay(t);
                stream.send(&echo).await?;
            }
            Some(message::Union::Misc(m))
                if matches!(m.union, Some(misc::Union::CloseReason(_))) =>
            {
                bail!("Desktop closed")
            }
            Some(record) => return Ok(record),
            None => {}
        }
    }
}

#[derive(Default)]
struct Video {
    previous: Option<Bytes>,
    changes: u64,
}

impl Video {
    fn receive(&mut self, frame: VideoFrame) {
        use video_frame::Union::*;
        let Some(Vp8s(batch) | Vp9s(batch) | Av1s(batch) | H264s(batch) | H265s(batch)) =
            frame.union
        else {
            return;
        };
        for encoded in batch.frames {
            if encoded.data.is_empty() || (self.previous.is_none() && !encoded.key) {
                continue;
            }
            if self
                .previous
                .as_ref()
                .is_some_and(|prev| prev != &encoded.data)
            {
                self.changes += 1;
            }
            self.previous = Some(encoded.data);
        }
    }
}

async fn login(
    stream: &mut Stream,
    host: &Host,
    viewer: &str,
    password: String,
) -> ResultType<Video> {
    let message::Union::Hash(hash) = desktop(stream).await? else {
        bail!("Missing desktop login challenge")
    };
    let verifier = Sha256::new()
        .chain_update(password)
        .chain_update(hash.salt)
        .finalize();
    let answer = Sha256::new()
        .chain_update(verifier)
        .chain_update(hash.challenge)
        .finalize();
    let mut request = Message::new();
    request.set_login_request(LoginRequest {
        username: host.id.clone(),
        my_id: viewer.to_owned(),
        my_name: "TcDesk USB".into(),
        my_platform: "Windows".into(),
        password: answer.to_vec().into(),
        session_id: OsRng.gen_range(1..=u64::MAX),
        version: version()?,
        ..Default::default()
    });
    stream.send(&request).await?;
    let mut authorized = false;
    let mut video = Video::default();
    loop {
        match desktop(stream).await? {
            message::Union::LoginResponse(response) if !authorized => {
                let Some(login_response::Union::PeerInfo(info)) = response.union else {
                    bail!("Desktop login refused");
                };
                ensure!(
                    !info.displays.is_empty() && info.features.usb_tunnel == 1,
                    "USB unavailable"
                );
                authorized = true;
            }
            message::Union::LoginResponse(_)
            | message::Union::Hash(_)
            | message::Union::UsbBootstrap(_) => {
                bail!("Unexpected desktop login record")
            }
            message::Union::VideoFrame(frame) if authorized => {
                video.receive(frame);
                if video.previous.is_some() {
                    return Ok(video);
                }
            }
            _ => {}
        }
    }
}

fn grant(reply: UsbBootstrap, viewer: &str) -> ResultType<Grant> {
    ensure!(
        reply.version == 1 && reply.kind.enum_value() == Ok(Kind::Grant) && reply.peer_id == viewer,
        "Unexpected USB grant"
    );
    let grant = Grant {
        ticket: reply
            .ticket
            .as_ref()
            .try_into()
            .context("Invalid USB ticket")?,
        peer_id: reply.peer_id,
        device_id: reply.device,
        generation: reply.generation,
    };
    ensure!(
        grant.valid() && reply.role == grant.role() && reply.direction == grant.direction(),
        "Invalid USB grant scope"
    );
    Ok(grant)
}

async fn share(
    stream: &mut Stream,
    parent: &HeadlessParent,
    viewer: &str,
    video: &mut Video,
    input: &mut mpsc::Receiver<String>,
) -> ResultType<()> {
    let mut request = Message::new();
    request.set_usb_bootstrap(UsbBootstrap {
        version: 1,
        kind: Kind::Request.into(),
        ..Default::default()
    });
    stream.send(&request).await?;
    let ready = parent.wait_active(Duration::from_secs(60));
    tokio::pin!(ready);
    let ended = parent.ended();
    tokio::pin!(ended);
    let mut active = false;
    loop {
        tokio::select! {
            biased;
            _ = &mut ended => bail!("USB session ended"),
            result = &mut ready, if !active => {
                ensure!(result.is_ok(), "USB activation failed");
                video.changes = 0;
                active = true;
                println!("usb_active");
            }
            command = input.recv() => {
                ensure!(active && command.as_deref() == Some("stop"), "Control channel closed");
                println!("video_frames_during_usb={}", video.changes);
                // Notify the desktop before closing the USB streams so the host can revoke its lease.
                let mut misc = Misc::new();
                misc.set_close_reason("USB sharing stopped".into());
                let mut close = Message::new();
                close.set_misc(misc);
                return stream.send(&close).await;
            }
            record = read(stream) => match record?.union {
                Some(message::Union::TestDelay(t)) if !t.from_client => {
                    let mut echo = Message::new();
                    echo.set_test_delay(t);
                    stream.send(&echo).await?;
                }
                Some(message::Union::Misc(m)) if matches!(m.union, Some(misc::Union::CloseReason(_))) => {
                    bail!("Desktop closed")
                }
                Some(message::Union::UsbBootstrap(reply)) => parent.grant(grant(reply, viewer)?)?,
                Some(message::Union::VideoFrame(frame)) => video.receive(frame),
                Some(message::Union::LoginResponse(_) | message::Union::Hash(_)) => bail!("Desktop restarted"),
                _ => {}
            }
        }
    }
}

pub async fn run() -> Result<(), &'static str> {
    let opts = options().ok_or(USAGE)?;
    if io::stdin().is_terminal() {
        return Err("Provide credentials and the device selector through a private pipe.");
    }
    sodiumoxide::init().map_err(|_| "Cannot initialize encryption")?;
    let mut input = input();
    let id = line(&mut input, opts.deadline).await?;
    let pin = line(&mut input, opts.deadline).await?;
    let host = Arc::new(Host::new(opts.endpoint, id, &pin).map_err(|_| "Invalid host or pin")?);
    let password = line(&mut input, opts.deadline).await?;
    let instance = line(&mut input, opts.deadline).await?;
    let port = line(&mut input, opts.deadline).await?;
    let viewer = OsRng.gen_range(100_000_000..1_000_000_000u32).to_string();
    let mut stream = timeout_at(opts.deadline, host.connect())
        .await
        .map_err(|_| "Desktop connection timed out")?
        .map_err(|_| "Pinned LAN connection failed")?;
    let mut video = timeout_at(opts.deadline, login(&mut stream, &host, &viewer, password))
        .await
        .map_err(|_| "Desktop login or keyframe timed out")?
        .map_err(|_| "Desktop login or video failed")?;
    println!("desktop_ready");
    let mut parent = viewer_export(
        host.id.clone(),
        host,
        instance,
        port,
        opts.vid,
        opts.pid,
        opts.reconnect,
    )
    .map_err(|_| "USB export unavailable")?;
    let result = timeout_at(
        opts.deadline,
        share(&mut stream, &parent, &viewer, &mut video, &mut input),
    )
    .await;
    if matches!(result, Ok(Ok(()))) {
        parent.finish_after_close().await
    } else {
        parent.shutdown().await
    }
    .map_err(|error| {
        // Session errors can contain peer text or local device identifiers.
        if error.starts_with("USB capture denied by local policy:") {
            return "USB policy requires a different device or interactive approval";
        }
        [
            "Selected USB device unavailable",
            "USB selection is ambiguous or the instance or location changed",
            "USB device changed, select it again",
            "USB operation outside the authorized desktop session",
            "USB replacement window expired",
            "USB device setup timed out",
            "USB device detached",
            "USB policy blocked sharing because network checks were incomplete",
            "USB policy requires a different device or interactive approval",
        ]
        .into_iter()
        .find(|reason| *reason == error.as_str())
        .unwrap_or("USB shutdown failed")
    })?;
    println!("usb_stopped");
    result
        .map_err(|_| "USB sharing timed out")?
        .map_err(|_| "USB sharing failed")
}
