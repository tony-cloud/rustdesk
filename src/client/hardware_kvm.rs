use super::LoginConfigHandler;
use base::message_proto::{
    hardware_kvm_input, kvm_status, message, misc, HardwareKvmInput, HardwareKvmKey,
    HardwareKvmRequest, KvmStatus, Message, MouseEvent, OptionMessage, PeerInfo, ViewCamera,
};
use std::collections::HashMap;

pub(crate) mod native;

const VERSION: u32 = 1;
pub(crate) const VIEW: &str = "hardware-kvm-view";
pub(crate) const CONTROL: &str = "hardware-kvm-control";

impl LoginConfigHandler {
    pub(super) fn camera_request(&self) -> ViewCamera {
        ViewCamera {
            hardware_kvm: self
                .request_kvm_input()
                .map(|request_input| HardwareKvmRequest {
                    version: VERSION,
                    request_input,
                    ..Default::default()
                })
                .into(),
            ..Default::default()
        }
    }
}

pub(super) fn video_option(option: &OptionMessage) -> OptionMessage {
    OptionMessage {
        image_quality: option.image_quality,
        custom_image_quality: option.custom_image_quality,
        custom_fps: option.custom_fps,
        supported_decoding: option.supported_decoding.clone(),
        ..Default::default()
    }
}

pub(crate) fn input_message(values: &HashMap<String, String>) -> Option<Message> {
    use hardware_kvm_input::Union;
    let value = |key| values.get(key).map(String::as_str);
    let input = match value("hardware_kvm")? {
        "key" => {
            let usage: u32 = value("usage")?.parse().ok()?;
            if usage >> 16 != 0x07 {
                return None;
            }
            let down = match value("down")? {
                "1" => true,
                "0" => false,
                _ => return None,
            };
            Union::Key(HardwareKvmKey {
                usage,
                down,
                ..Default::default()
            })
        }
        "mouse" => Union::Mouse(MouseEvent {
            mask: value("mask")?.parse().ok()?,
            x: value("x")?.parse().ok()?,
            y: value("y")?.parse().ok()?,
            ..Default::default()
        }),
        "release_all" => Union::ReleaseAll(true),
        _ => return None,
    };
    Some(Message {
        union: Some(message::Union::HardwareKvmInput(HardwareKvmInput {
            union: Some(input),
            ..Default::default()
        })),
        ..Default::default()
    })
}

pub(super) struct Round {
    request_input: Option<bool>,
    status: Option<KvmStatus>,
}

impl Round {
    pub fn new(request_input: Option<bool>) -> Self {
        Self {
            request_input,
            status: None,
        }
    }

    pub fn requested(&self) -> bool {
        self.request_input.is_some()
    }

    pub fn acknowledge(&mut self, peer: &PeerInfo) -> Option<&KvmStatus> {
        if self.status.is_some() {
            return None;
        }
        let status = peer.hardware_kvm.as_ref()?;
        if !Self::valid(status) {
            return None;
        }
        self.status = Some(status.clone());
        self.status.as_ref()
    }

    pub fn update(&mut self, status: KvmStatus) -> bool {
        if !Self::valid(&status)
            || !self
                .status
                .as_ref()
                .is_some_and(|previous| previous.target == status.target)
        {
            return false;
        }
        self.status = Some(status);
        true
    }

    pub fn is_live(&self) -> bool {
        self.status.as_ref().is_some_and(Self::capture_live)
    }

    pub fn has_control(&self) -> bool {
        self.request_input == Some(true)
            && self.is_live()
            && self.status.as_ref().is_some_and(|status| {
                status.input.enum_value() == Ok(kvm_status::Input::Controlling)
            })
    }

    pub fn disconnected_status(&self) -> Option<KvmStatus> {
        let mut status = self.status.as_ref()?.clone();
        if !Self::capture_live(&status) {
            return None;
        }
        status.capture = kvm_status::Capture::Offline.into();
        status.input = kvm_status::Input::Unavailable.into();
        Some(status)
    }

    pub fn capture_live(status: &KvmStatus) -> bool {
        matches!(
            status.capture.enum_value(),
            Ok(kvm_status::Capture::Streaming | kvm_status::Capture::SignalLocked)
        )
    }

    pub fn allow_incoming(msg: &Message) -> bool {
        use message::Union;
        match msg.union.as_ref() {
            Some(
                Union::VideoFrame(_)
                | Union::Hash(_)
                | Union::LoginResponse(_)
                | Union::TestDelay(_)
                | Union::HardwareKvmStatus(_)
                | Union::MessageBox(_),
            ) => true,
            Some(Union::Misc(m)) => matches!(m.union.as_ref(), Some(misc::Union::CloseReason(_))),
            _ => false,
        }
    }

    pub fn allow_outgoing(&self, msg: &mut Message, received_frame: bool) -> bool {
        use message::Union;
        match msg.union.as_mut() {
            Some(Union::Auth2fa(_)) => true,
            Some(Union::HardwareKvmInput(_)) => {
                received_frame && self.has_control()
            }
            Some(Union::Misc(m)) if self.is_live() => match m.union.as_mut() {
                Some(misc::Union::Option(option)) => {
                    *option = video_option(option);
                    true
                }
                Some(
                    misc::Union::RefreshVideo(_)
                    | misc::Union::RefreshVideoDisplay(0)
                    | misc::Union::VideoReceived(_)
                    | misc::Union::CloseReason(_),
                ) => true,
                _ => false,
            },
            _ => false,
        }
    }

    fn valid(status: &KvmStatus) -> bool {
        status.version == VERSION
            && !status.target.is_empty()
            && status.target.len() <= 128
            && !status.target.chars().any(char::is_control)
            && status.capture.enum_value().is_ok()
            && status.input.enum_value().is_ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn old_camera_reply_cannot_activate_kvm_controls() {
        let mut round = Round::new(Some(true));
        let mut input = input_message(&HashMap::from([(
            "hardware_kvm".into(),
            "release_all".into(),
        )]))
        .unwrap();
        assert!(round.acknowledge(&PeerInfo::new()).is_none());
        assert!(!round.allow_outgoing(&mut input, true));

        assert!(round
            .acknowledge(&PeerInfo {
                hardware_kvm: Some(KvmStatus {
                    version: VERSION,
                    target: "Target".into(),
                    capture: kvm_status::Capture::Streaming.into(),
                    input: kvm_status::Input::Controlling.into(),
                    ..Default::default()
                })
                .into(),
                ..Default::default()
            })
            .is_some());
        assert!(!round.allow_outgoing(&mut input, false));
        assert!(round.allow_outgoing(&mut input, true));
    }
}
