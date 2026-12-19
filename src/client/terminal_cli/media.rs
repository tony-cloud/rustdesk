use crate::client::{
    handle_test_delay,
    hardware_kvm::{self, native::release_all, Round},
    LoginConfigHandler,
};
use base::message_proto::{
    kvm_status::Input, message::Union, option_message::BoolOption, KvmStatus, LoginRequest,
    Message, PeerInfo,
};
use hbb_common::{
    anyhow::Context,
    bail,
    config::READ_TIMEOUT,
    protobuf::Message as _,
    tokio::{
        self,
        time::{self, Duration, Instant},
    },
    ResultType, Stream,
};

mod input;
mod video;

pub(super) enum Media {
    Kvm { input: bool },
    Camera,
}

impl Media {
    pub(super) fn prepare(&self, login: &mut LoginConfigHandler) -> ResultType<()> {
        if let Self::Kvm { input } = self {
            let method = if *input {
                hardware_kvm::CONTROL
            } else {
                hardware_kvm::VIEW
            };
            if !login.set_login_method(method) {
                bail!("Invalid KVM connection type");
            }
            login.capture_peer_display();
        }
        Ok(())
    }
}

pub(super) fn configure(request: &mut LoginRequest) {
    let mut option = hardware_kvm::video_option(&request.option);
    if request.view_camera().hardware_kvm.is_none() {
        option.disable_audio = BoolOption::Yes.into();
    }
    // The consumer of stdout decodes the stream, even on a machine without a GPU.
    let codecs = option.supported_decoding.mut_or_insert_default();
    codecs.ability_vp8 = 1;
    codecs.ability_vp9 = 1;
    codecs.ability_h264 = 1;
    codecs.ability_h265 = 1;
    codecs.ability_av1 = 0;
    request.option = Some(option).into();
}

fn status_changed(status: &KvmStatus, input: bool) -> ResultType<()> {
    eprintln!(
        "KVM {:?}, capture {:?}, input {:?}",
        status.target, status.capture, status.input
    );
    if !Round::capture_live(status) {
        bail!("KVM capture is unavailable");
    }
    if input
        && !matches!(
            status.input.enum_value(),
            Ok(Input::Waiting | Input::Controlling)
        )
    {
        bail!("KVM input is unavailable. Reconnect without --input to view only");
    }
    Ok(())
}

pub(super) async fn run(peer: &mut Stream, info: &PeerInfo, mode: Media) -> ResultType<()> {
    let input = match mode {
        Media::Kvm { input } => Some(input),
        Media::Camera => None,
    };
    let mut round = Round::new(input);
    if let Some(input) = input {
        let status = round
            .acknowledge(info)
            .context("Host did not acknowledge KVM")?;
        status_changed(status, input)?;
        if info.current_display != 0 || info.displays.len() != 1 {
            bail!("Invalid KVM display");
        }
    } else if info.hardware_kvm.is_some()
        || serde_json::from_str::<serde_json::Value>(&info.platform_additions)
            .ok()
            .and_then(|v| v.get("support_view_camera")?.as_bool())
            != Some(true)
    {
        bail!("Host does not support camera viewing");
    }
    let display = info
        .displays
        .get(info.current_display as usize)
        .context("No video source")?;
    let width = u16::try_from(display.width).context("Invalid video width")?;
    let height = u16::try_from(display.height).context("Invalid video height")?;
    if width == 0 || height == 0 {
        bail!("Invalid video dimensions");
    }
    let mut output = video::Output::new(width, height)?;
    let mut commands = None;
    let result = async {
        let timeout = Duration::from_millis(READ_TIMEOUT);
        let mut deadline = Instant::now() + timeout;
        let terminated = super::session::terminated();
        tokio::pin!(terminated);
        loop {
            if commands.is_none() && round.has_control() && output.started() {
                commands = Some(input::commands(width, height)?);
                eprintln!("KVM input ready. Type quit to disconnect");
            }
            tokio::select! {
                signal = &mut terminated => return Ok(signal?),
                command = input::next(&mut commands) => {
                    let Some(mut message) = command? else { return Ok(()) };
                    if !round.allow_outgoing(&mut message, output.started()) {
                        bail!("KVM control was revoked");
                    }
                    peer.send(&message).await?;
                }
                result = time::timeout_at(deadline, peer.next()) => {
                    let bytes = result.context("Host timed out")?.context("Host disconnected")??;
                    match Message::parse_from_bytes(&bytes)?.union {
                        Some(Union::VideoFrame(frame)) => {
                            if frame.display != info.current_display {
                                bail!("Unexpected video source");
                            }
                            output.write(frame).await?;
                        }
                        Some(Union::HardwareKvmStatus(status)) => {
                            if !round.update(status.clone()) {
                                bail!("Invalid KVM status update");
                            }
                            status_changed(&status, input == Some(true))?;
                            if commands.is_some() && !round.has_control() {
                                bail!("KVM control was revoked");
                            }
                        }
                        Some(Union::TestDelay(delay)) => handle_test_delay(delay, peer).await,
                        Some(Union::Misc(misc)) if misc.has_close_reason() => {
                            bail!("Host closed the session: {:?}", misc.close_reason());
                        }
                        Some(Union::Hash(_) | Union::LoginResponse(_)) => {
                            bail!("Unexpected login during video streaming");
                        }
                        _ => {}
                    }
                    // Keepalives cannot substitute for the initial keyframe or input grant.
                    if output.started() && (input != Some(true) || round.has_control()) {
                        deadline = Instant::now() + timeout;
                    }
                }
            }
        }
    }
    .await;
    if commands.is_some() && round.has_control() {
        if let Err(error) = peer.send(&release_all()).await {
            eprintln!("Could not release KVM input: {error}");
            result?;
            return Err(error);
        }
    }
    result
}
