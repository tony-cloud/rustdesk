use super::{Connection, HardwareKvmRequest, KvmStatus, Message, OptionMessage};

pub(super) struct StatusUpdate {
    pub status: KvmStatus,
    pub closed: bool,
}

#[derive(Default)]
pub(super) struct KvmConnection {
    #[cfg(target_os = "linux")]
    target: Option<(crate::server::hardware_kvm::Target, bool)>,
    #[cfg(target_os = "linux")]
    session: Option<crate::server::hardware_kvm::Session>,
    #[cfg(target_os = "linux")]
    frame_sent: bool,
}

impl KvmConnection {
    pub fn requested(&self) -> bool {
        #[cfg(target_os = "linux")]
        return self.target.is_some();
        #[cfg(not(target_os = "linux"))]
        false
    }

    pub async fn bind(&mut self, request: &HardwareKvmRequest) -> bool {
        #[cfg(target_os = "linux")]
        {
            if request.version != crate::server::hardware_kvm::VERSION {
                return false;
            }
            let Some(target) = load_target().await else {
                return false;
            };
            if let Some((latched, control)) = &self.target {
                return *control == request.request_input && latched.same_profile(&target);
            }
            self.target = Some((target, request.request_input));
            return true;
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = request;
            false
        }
    }

    pub async fn profile_unchanged(&self) -> bool {
        #[cfg(target_os = "linux")]
        if let Some((bound, _)) = &self.target {
            return load_target()
                .await
                .is_some_and(|target| bound.same_profile(&target));
        }
        false
    }

    #[cfg(target_os = "linux")]
    pub fn consent(&self) -> Option<crate::ipc::HardwareKvmConsent> {
        self.target
            .as_ref()
            .map(|(target, input)| target.consent(*input, self.session.as_ref()))
    }

    pub fn end(&mut self) {
        #[cfg(target_os = "linux")]
        self.session.take();
    }

    pub fn revoke(&self) {
        #[cfg(target_os = "linux")]
        if let Some(session) = &self.session {
            session.revoke();
        }
    }

    pub async fn changed(&mut self) -> StatusUpdate {
        #[cfg(target_os = "linux")]
        if let (Some((target, _)), Some(session)) = (&self.target, &mut self.session) {
            let status = session.changed().await;
            return StatusUpdate {
                status: status.protocol(target.label()),
                closed: status.is_closed(),
            };
        }
        std::future::pending().await
    }

    pub fn frame_ready(&mut self) -> bool {
        #[cfg(target_os = "linux")]
        if let Some(session) = &self.session {
            return session.accepts_frames();
        }
        false
    }

    pub fn frame_key(&self) -> Option<usize> {
        #[cfg(target_os = "linux")]
        return self
            .session
            .as_ref()
            .map(|session| host::frame_key(session.generation()));
        #[cfg(not(target_os = "linux"))]
        None
    }

    pub fn mark_frame_sent(&mut self) {
        #[cfg(target_os = "linux")]
        {
            self.frame_sent = true;
        }
    }
}

impl Connection<'_> {
    pub(super) async fn send_hardware_kvm_status(&mut self, update: StatusUpdate) -> bool {
        #[cfg(target_os = "linux")]
        self.send_kvm_status_to_cm(&update.status);
        if update.closed {
            self.kvm.end();
        }
        self.send(Message {
            union: Some(super::message::Union::HardwareKvmStatus(update.status)),
            ..Default::default()
        })
        .await;
        if update.closed {
            self.send_close_reason_no_retry("Hardware KVM is unavailable")
                .await;
            self.on_close("Hardware KVM target unavailable", false)
                .await;
        }
        !update.closed
    }

    pub(super) fn kvm_video_option(option: &OptionMessage) -> OptionMessage {
        OptionMessage {
            image_quality: option.image_quality,
            custom_image_quality: option.custom_image_quality,
            custom_fps: option.custom_fps,
            supported_decoding: option.supported_decoding.clone(),
            ..Default::default()
        }
    }

    pub(super) fn is_kvm_message(msg: &Message) -> bool {
        use super::{message::Union, misc};
        match msg.union.as_ref() {
            Some(Union::HardwareKvmInput(_)) => true,
            Some(Union::Misc(m)) => match m.union.as_ref() {
                Some(misc::Union::VideoReceived(_)) | Some(misc::Union::RefreshVideo(_)) => true,
                Some(misc::Union::RefreshVideoDisplay(display)) => *display == 0,
                Some(misc::Union::Option(option)) => &Self::kvm_video_option(option) == option,
                _ => false,
            },
            _ => false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::{
        message, AuthConnType, HardwareKvmInput, HardwareKvmRequest, LoginRequest, Message,
        MouseEvent, ViewCamera,
    };
    use super::Connection;

    #[test]
    fn keeps_kvm_input_within_its_authenticated_scope() {
        let input = Message {
            union: Some(message::Union::HardwareKvmInput(HardwareKvmInput::default())),
            ..Default::default()
        };
        for scope in [
            AuthConnType::Remote,
            AuthConnType::ViewCamera,
            AuthConnType::Terminal,
            AuthConnType::FileTransfer,
            AuthConnType::PortForward,
        ] {
            assert!(Connection::authorized_message_scope_violation(scope, &input).is_some());
        }
        assert!(
            Connection::authorized_message_scope_violation(AuthConnType::HardwareKvm, &input)
                .is_none()
        );
        let ordinary_input = Message {
            union: Some(message::Union::MouseEvent(MouseEvent::default())),
            ..Default::default()
        };
        assert!(Connection::authorized_message_scope_violation(
            AuthConnType::HardwareKvm,
            &ordinary_input
        )
        .is_some());
    }

    #[test]
    fn binds_the_requested_kvm_role_and_version_before_approval() {
        let mut login = LoginRequest::new();
        login.set_view_camera(ViewCamera::new());
        let camera = Connection::login_scope_digest(&login);
        let mut digest = |version, request_input| {
            login.set_view_camera(ViewCamera {
                hardware_kvm: Some(HardwareKvmRequest {
                    version,
                    request_input,
                    ..Default::default()
                })
                .into(),
                ..Default::default()
            });
            Connection::login_scope_digest(&login)
        };
        let view = digest(1, false);
        let control = digest(1, true);
        assert_ne!(camera, view);
        assert_ne!(view, control);
        assert_ne!(control, digest(2, true));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn separates_capture_generation_names_and_feedback() {
        use crate::server::video_service::{get_service_name, VideoSource};

        let source = VideoSource::HardwareKvm;
        assert_ne!(get_service_name(source, 1), get_service_name(source, 2));
        assert_ne!(source.frame_feedback_key(1), source.frame_feedback_key(2));
        assert_ne!(
            source.frame_feedback_key(1),
            VideoSource::Monitor.frame_feedback_key(0)
        );
        assert_eq!(VideoSource::Camera.frame_feedback_key(0), 0);
    }
}

#[cfg(target_os = "linux")]
use crate::server::{hardware_kvm as host, service::Subscriber};

#[cfg(target_os = "linux")]
async fn load_target() -> Option<host::Target> {
    use hbb_common::{throttled_log, tokio};
    use std::time::Duration;

    match tokio::task::spawn_blocking(host::Target::load).await {
        Ok(Ok(target)) => target,
        Ok(Err(error)) => {
            throttled_log!(
                Duration::from_secs(5),
                warn,
                "Hardware KVM profile unavailable: {error:#}"
            );
            None
        }
        Err(error) => {
            throttled_log!(
                Duration::from_secs(5),
                error,
                "Hardware KVM profile task failed: {error:#}"
            );
            None
        }
    }
}

#[cfg(target_os = "linux")]
impl Connection<'_> {
    fn send_kvm_status_to_cm(&mut self, status: &KvmStatus) {
        self.send_to_cm(crate::ipc::Data::HardwareKvmStatus {
            capture: status.capture.value(),
            input: status.input.value(),
        });
    }

    pub(super) async fn respond_to_kvm_login(&mut self) -> bool {
        use super::{DisplayInfo, LoginResponse, PeerInfo, Resolution};
        use hbb_common::{log, tokio::time};
        use std::time::Duration;

        let Some((target, request_input)) = self.kvm.target.as_ref() else {
            return false;
        };
        let label = target.label().to_owned();
        let supported_encoding = scrap::codec::Encoder::supported_encoding();
        self.last_supported_encoding = Some(supported_encoding.clone());
        let mut session = match host::Session::attach(
            target,
            self.inner.id(),
            *request_input,
            self.peer_keyboard_enabled(),
            self.control_permissions.clone(),
        ) {
            Ok(session) => session,
            Err(error) => {
                log::warn!("Could not attach hardware KVM session: {error:#}");
                self.send_login_error("Hardware KVM is unavailable").await;
                return false;
            }
        };
        let Some(server) = self.server.upgrade() else {
            return false;
        };
        self.video_ack_required = false;
        self.stream.set_send_timeout(750);
        self.update_codec_on_login();
        server
            .write()
            .unwrap()
            .add_hardware_kvm_connection(self.inner.clone(), session.generation());

        let mut status = session.status();
        if status.is_starting() {
            if let Ok(ready) = time::timeout(Duration::from_secs(3), session.changed()).await {
                status = ready;
            }
        }
        let protocol_status = status.protocol(&label);
        let mut pi = PeerInfo {
            hostname: label.clone(),
            version: super::VERSION.to_owned(),
            platform: "Linux".to_owned(),
            hardware_kvm: Some(protocol_status.clone()).into(),
            encoding: Some(supported_encoding).into(),
            ..Default::default()
        };
        if let Some((width, height)) = status.frame_size() {
            pi.displays.push(DisplayInfo {
                width: width as i32,
                height: height as i32,
                name: label,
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
        response.set_peer_info(pi);
        if !self.finish_admission(&mut response).await {
            return false;
        }
        if !self.enroll_trusted_device(&mut response).await {
            return false;
        }
        let mut message = Message::new();
        message.set_login_response(response);
        self.send(message).await;
        if status.is_closed() || status.frame_size().is_none() {
            self.send_close_reason_no_retry("Hardware KVM capture is unavailable")
                .await;
            return false;
        }
        self.kvm.session = Some(session);
        self.send_kvm_status_to_cm(&protocol_status);
        self.update_scoped_login_options().await;
        true
    }

    pub(super) async fn dispatch_kvm_message(&mut self, msg: Message) -> bool {
        use super::{message, misc, Misc};

        match msg.union {
            Some(message::Union::HardwareKvmInput(input)) => {
                if self.peer_keyboard_enabled() && self.kvm.frame_sent {
                    if let Some(session) = &self.kvm.session {
                        session.input(input);
                    }
                }
            }
            Some(message::Union::Misc(Misc {
                union: Some(misc), ..
            })) => match misc {
                misc::Union::RefreshVideo(_) | misc::Union::RefreshVideoDisplay(0) => {
                    if let (Some(server), Some(session)) =
                        (self.server.upgrade(), &self.kvm.session)
                    {
                        server.read().unwrap().set_video_service_opt(
                            Some((super::VideoSource::HardwareKvm, session.generation())),
                            super::video_service::OPTION_REFRESH,
                            crate::server::service::SERVICE_OPTION_VALUE_TRUE,
                        );
                    }
                }
                misc::Union::Option(option) => {
                    self.update_options(&Self::kvm_video_option(&option)).await
                }
                _ => {}
            },
            _ => {}
        }
        true
    }
}
