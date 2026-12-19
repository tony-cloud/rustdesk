#[path = "../../../src/server/hardware_kvm/capture.rs"]
mod capture;
#[path = "../../../src/server/hardware_kvm/ch9329.rs"]
mod ch9329;
#[path = "../../../src/server/hardware_kvm/config.rs"]
mod config;
mod encoder;
#[path = "../../../src/server/hardware_kvm/input.rs"]
mod input;
#[path = "../../../src/server/hardware_kvm/lease.rs"]
mod lease;
#[path = "../../../src/server/hardware_kvm/owner.rs"]
mod owner;
#[path = "../../../src/server/hardware_kvm/serial.rs"]
mod serial;
mod video;

pub(crate) use owner::{shutdown, VERSION};

use crate::{session, Settings};
use base::{
    config::keys,
    message_proto::{
        message, misc, DisplayInfo, LoginRequest, LoginResponse, Message, Misc, PeerInfo,
        Resolution, SupportedEncoding, TestDelay,
    },
};
use hbb_common::{
    anyhow::{ensure, Context},
    bail,
    protobuf::Message as _,
    rendezvous_proto::{control_permissions::Permission, ControlPermissions},
    ResultType, Stream,
};
use owner::{Session, Status, Target};
use std::{
    sync::atomic::{AtomicI32, Ordering},
    time::{Duration, Instant},
};
use tokio::{task, time};

const FRAME_KEY_FLAG: usize = 1 << (usize::BITS - 1);

// Wire values from src/common.rs. The host has no desktop input backend.
mod mouse {
    pub const MOUSE_TYPE_MOVE: i32 = 0;
    pub const MOUSE_TYPE_DOWN: i32 = 1;
    pub const MOUSE_TYPE_UP: i32 = 2;
    pub const MOUSE_TYPE_WHEEL: i32 = 3;
    pub const MOUSE_TYPE_MOVE_RELATIVE: i32 = 5;
    pub const MOUSE_TYPE_MASK: i32 = 7;
    pub const MOUSE_BUTTON_LEFT: i32 = 1;
    pub const MOUSE_BUTTON_RIGHT: i32 = 2;
    pub const MOUSE_BUTTON_WHEEL: i32 = 4;
}

fn blocked_switches() -> (bool, bool) {
    // Service settings are fixed at startup. Only the desktop has managed switches.
    (false, false)
}

fn permission(key: &str, role: &Option<ControlPermissions>) -> bool {
    match key {
        keys::OPTION_ENABLE_CAMERA => session::permitted(role.as_ref(), Permission::camera),
        keys::OPTION_ENABLE_KEYBOARD => session::permitted(role.as_ref(), Permission::keyboard),
        _ => false,
    }
}

fn login_response(label: &str, status: Status, encoding: SupportedEncoding) -> LoginResponse {
    let mut info = PeerInfo {
        hostname: label.to_owned(),
        version: env!("CARGO_PKG_VERSION").to_owned(),
        platform: "Linux".to_owned(),
        hardware_kvm: Some(status.protocol(label)).into(),
        encoding: Some(encoding).into(),
        ..Default::default()
    };
    if let Some((width, height)) = status.frame_size() {
        info.displays.push(DisplayInfo {
            width: width as i32,
            height: height as i32,
            name: label.to_owned(),
            online: true,
            cursor_embedded: true,
            scale: 1.0,
            original_resolution: Some(Resolution {
                width: width as i32,
                height: height as i32,
                ..Default::default()
            })
            .into(),
            ..Default::default()
        });
    }
    let mut response = LoginResponse::new();
    response.set_peer_info(info);
    response
}

async fn attach(
    login: &LoginRequest,
    permissions: Option<ControlPermissions>,
    settings: &Settings,
) -> ResultType<(Target, Session, video::Subscription)> {
    static NEXT_ID: AtomicI32 = AtomicI32::new(1);
    let request = login
        .view_camera()
        .hardware_kvm
        .as_ref()
        .context("Missing hardware KVM request")?;
    ensure!(
        request.version == VERSION
            && settings.kvm
            && permission(keys::OPTION_ENABLE_CAMERA, &permissions),
        "Hardware KVM access denied"
    );
    let target = task::spawn_blocking(Target::load)
        .await??
        .context("No enabled hardware KVM target")?;
    let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
    let keyboard = settings.kvm_input && permission(keys::OPTION_ENABLE_KEYBOARD, &permissions);
    let session = Session::attach(&target, id, request.request_input, keyboard, permissions)?;
    let video = video::subscribe(session.generation(), login)?;
    Ok((target, session, video))
}

pub(crate) async fn run(
    stream: &mut Stream,
    login: &LoginRequest,
    permissions: Option<ControlPermissions>,
    settings: &Settings,
) -> ResultType<()> {
    stream.set_send_timeout(750);
    let (target, mut session, mut video) = match attach(login, permissions, settings).await {
        Ok(attached) => attached,
        Err(err) => {
            session::deny(stream, "Hardware KVM is unavailable").await?;
            return Err(err);
        }
    };
    let first = time::timeout(Duration::from_secs(3), async {
        loop {
            tokio::select! {
                status = session.changed() => ensure!(!status.is_closed(), "Hardware KVM capture stopped"),
                frame = video.next() => return frame,
            }
        }
    })
    .await
    .context("Hardware KVM capture timed out")
    .and_then(|frame| frame);
    let status = session.status();
    let first = match first {
        Ok(frame) if !status.is_starting() && !status.is_closed() => frame,
        result => {
            session.revoke();
            session::deny(stream, "Hardware KVM capture is unavailable").await?;
            result?;
            bail!("Hardware KVM capture stopped");
        }
    };
    let mut encoding = SupportedEncoding {
        h264: first.video_frame().has_h264s(),
        h265: first.video_frame().has_h265s(),
        ..Default::default()
    };
    let label = target.label();
    session::respond(stream, login_response(label, status, encoding.clone())).await?;
    ensure!(session.accepts_frames(), "Hardware KVM target changed");
    stream.send(first.as_ref()).await?;
    drop(first);

    let mut heartbeat = time::interval(Duration::from_secs(5));
    let mut last_received = Instant::now();
    loop {
        tokio::select! {
            status = session.changed() => {
                let mut message = Message::new();
                message.set_hardware_kvm_status(status.protocol(label));
                stream.send(&message).await?;
                if status.is_closed() {
                    return Ok(());
                }
            }
            frame = video.next() => {
                let frame = frame?;
                if session.accepts_frames() {
                    stream.send(frame.as_ref()).await?;
                    encoding.h264 = frame.video_frame().has_h264s();
                    encoding.h265 = frame.video_frame().has_h265s();
                }
            }
            _ = heartbeat.tick() => {
                ensure!(last_received.elapsed() < Duration::from_secs(15), "Hardware KVM peer timed out");
                let mut ping = Message::new();
                ping.set_test_delay(TestDelay::new());
                stream.send(&ping).await?;
            }
            packet = stream.next() => {
                let Some(bytes) = packet else { return Ok(()) };
                let bytes = bytes?;
                if bytes.is_empty() {
                    continue;
                }
                let message = Message::parse_from_bytes(&bytes)?;
                last_received = Instant::now();
                match message.union {
                    Some(message::Union::HardwareKvmInput(input)) => {
                        session.input(input);
                    }
                    Some(message::Union::TestDelay(ref delay)) => {
                        if delay.from_client {
                            stream.send(&message).await?;
                        }
                    }
                    Some(message::Union::Misc(Misc {union: Some(option), ..})) => match option {
                        misc::Union::CloseReason(_) => return Ok(()),
                        misc::Union::RefreshVideo(_) | misc::Union::RefreshVideoDisplay(0) => video.refresh(),
                        misc::Union::VideoReceived(_) => {}
                        misc::Union::Option(option) => {
                            if let Some(decoding) = option.supported_decoding.as_ref() {
                                if !video.update_decoding(decoding, &encoding) {
                                    session.revoke();
                                    let mut reason = Misc::new();
                                    reason.set_close_reason("Viewer cannot decode the active KVM video codec".into());
                                    let mut close = Message::new();
                                    close.set_misc(reason);
                                    return stream.send(&close).await;
                                }
                            }
                        }
                        _ => bail!("Unexpected hardware KVM command"),
                    },
                    _ => bail!("Unexpected hardware KVM message"),
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::settings::test_settings;
    use base::message_proto::{
        kvm_status, HardwareKvmRequest, OptionMessage, SupportedDecoding, ViewCamera,
    };
    use hbb_common::{
        sha2::{Digest, Sha256},
        sodiumoxide::crypto::secretbox,
    };
    use tokio::net::{TcpListener, TcpStream};

    #[tokio::test]
    #[ignore = "requires the root-owned tcdesk-test profile and Linux vivid virtual camera"]
    async fn encrypted_viewer() {
        let target = Target::load().unwrap().unwrap();
        assert_eq!(target.label(), "Vivid KVM");
        let device = target.profile.select_video().unwrap();
        let name = device.node.file_name().unwrap();
        let card = std::fs::read_to_string(
            std::path::Path::new("/sys/class/video4linux")
                .join(name)
                .join("name"),
        )
        .unwrap();
        assert!(card.to_lowercase().contains("vivid"));

        let mut settings = test_settings();
        settings.kvm = true;
        settings.kvm_input = false;
        let server = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = server.local_addr().unwrap();
        let mut viewer = Stream::from(TcpStream::connect(addr).await.unwrap(), addr);
        let (socket, peer) = server.accept().await.unwrap();
        let mut host = Stream::from(socket, addr);
        let key = secretbox::gen_key();
        viewer.set_key(key.clone());
        host.set_key(key);
        let client = async {
            let challenge = session::next(&mut viewer).await.unwrap();
            let mut login = LoginRequest {
                username: settings.id.clone(),
                my_id: "123456789".to_owned(),
                password: Sha256::new()
                    .chain_update(settings.password_h1)
                    .chain_update(&challenge.hash().challenge)
                    .finalize()
                    .to_vec()
                    .into(),
                ..Default::default()
            };
            login.set_view_camera(ViewCamera {
                hardware_kvm: Some(HardwareKvmRequest {
                    version: VERSION,
                    request_input: true,
                    ..Default::default()
                })
                .into(),
                ..Default::default()
            });
            let mut msg = Message::new();
            msg.set_login_request(login);
            viewer.send(&msg).await.unwrap();
            let reply = session::next(&mut viewer).await.unwrap();
            let info = reply.login_response().peer_info();
            assert_eq!(info.hardware_kvm.target, target.label());
            assert_eq!(
                info.hardware_kvm.capture.enum_value(),
                Ok(kvm_status::Capture::Streaming)
            );
            assert_eq!(
                info.hardware_kvm.input.enum_value(),
                Ok(kvm_status::Input::Denied)
            );
            assert_eq!(info.displays.len(), 1);
            assert_eq!(
                (info.displays[0].width, info.displays[0].height),
                (640, 360)
            );
            let first = session::next(&mut viewer).await.unwrap();
            let video = first.video_frame();
            assert_eq!(video.display, 0);
            assert!(video.vp9s().frames[0].key);
            assert!(!video.vp9s().frames[0].data.is_empty());
            let mut update = Misc::new();
            update.set_option(OptionMessage {
                supported_decoding: Some(SupportedDecoding {
                    ability_h264: 1,
                    ..Default::default()
                })
                .into(),
                ..Default::default()
            });
            msg.set_misc(update);
            viewer.send(&msg).await.unwrap();
            loop {
                let reply = session::next(&mut viewer).await.unwrap();
                if !reply.has_video_frame() {
                    assert!(reply.misc().close_reason().contains("cannot decode"));
                    break;
                }
            }
        };
        time::timeout(Duration::from_secs(10), async {
            let (result, ()) =
                tokio::join!(session::serve(&mut host, peer, None, &settings), client);
            result.unwrap();
        })
        .await
        .unwrap();
    }
}
