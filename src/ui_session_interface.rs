use crate::{
    common::{get_supported_keyboard_modes, is_keyboard_mode_supported},
    input::{
        MOUSE_BUTTON_LEFT, MOUSE_BUTTON_RIGHT, MOUSE_TYPE_DOWN, MOUSE_TYPE_MASK,
        MOUSE_TYPE_TRACKPAD, MOUSE_TYPE_UP, MOUSE_TYPE_WHEEL,
    },
    ui_interface::use_texture_render,
};
use async_trait::async_trait;
#[cfg(all(target_os = "windows", not(feature = "flutter")))]
use base::config::keys;
#[cfg(not(feature = "flutter"))]
use base::fs;
use base::message_proto::*;
#[cfg(feature = "flutter")]
use bytes::Bytes;
#[cfg(any(windows, target_os = "linux", target_os = "macos"))]
use hbb_common::config::PeerDisplayOption;
use hbb_common::{
    allow_err,
    config::{Config, LocalConfig, PeerConfig},
    get_version_number, log,
    rendezvous_proto::ConnType,
    tokio::{
        self,
        sync::mpsc,
        time::{Duration as TokioDuration, Instant},
    },
    whoami, SessionID, Stream,
};
use rdev::{Event, EventType::*, KeyCode};
#[cfg(all(feature = "vram", feature = "flutter"))]
use std::ffi::c_void;
use std::{
    collections::HashMap,
    ops::{Deref, DerefMut},
    str::FromStr,
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc, Mutex, RwLock,
    },
    time::SystemTime,
};
use uuid::Uuid;

use crate::client::io_loop::Remote;
use crate::client::{
    check_if_retry, handle_hash, handle_login_error, handle_login_from_ui, handle_test_delay,
    input_os_password, send_mouse, send_pointer_device_event, FileManager, Key, LoginConfigHandler,
    QualityStatus, KEY_MAP,
};
#[cfg(not(any(target_os = "android", target_os = "ios")))]
use crate::common::GrabState;
use crate::keyboard;
use crate::{client::Data, client::Interface};
#[cfg(feature = "transport-v1")]
use crate::transport_v1::{
    admission::RecoveryHandoff, authority::AuthorityTerminalGuard, policy::Purpose,
};

#[cfg(any(target_os = "android", target_os = "ios", test))]
#[path = "platform/mobile_wheel.rs"]
mod mobile_wheel;

const CHANGE_RESOLUTION_VALID_TIMEOUT_SECS: u64 = 15;

#[cfg(feature = "transport-v1")]
pub use crate::transport_v1::file_ingress::SessionDataSender;
#[cfg(not(feature = "transport-v1"))]
pub type SessionDataSender = mpsc::UnboundedSender<Data>;

#[derive(Clone, Default)]
pub struct Session<T: InvokeUiSession> {
    pub password: String,
    pub args: Vec<String>,
    pub lc: Arc<RwLock<LoginConfigHandler>>,
    pub sender: Arc<RwLock<Option<SessionDataSender>>>,
    pub thread: Arc<Mutex<Option<std::thread::JoinHandle<()>>>>,
    pub ui_handler: T,
    pub server_keyboard_enabled: Arc<RwLock<bool>>,
    pub server_file_transfer_enabled: Arc<RwLock<bool>>,
    pub server_clipboard_enabled: Arc<RwLock<bool>>,
    pub last_change_display: Arc<Mutex<ChangeDisplayRecord>>,
    pub connection_round_state: Arc<Mutex<ConnectionRoundState>>,
    pub(crate) hardware_kvm: Option<Arc<crate::client::hardware_kvm::native::NativeSession>>,
    pub printer_names: Arc<RwLock<HashMap<i32, String>>>,
    // Indicate whether the session is reconnected.
    // Used to auto start file transfer after reconnection.
    pub reconnect_count: Arc<AtomicUsize>,
    pub last_audit_note: Arc<Mutex<String>>,
    pub audit_guid: Arc<Mutex<String>>,
    // Every cursor shape as the peer sent it, compressed, by the id the UI knows it by. The
    // peer sends a shape once, and a window asks for it whenever it has to draw it again.
    #[cfg(feature = "flutter")]
    pub cursor_shapes: Arc<RwLock<HashMap<u64, CursorData>>>,
}

#[derive(Clone)]
pub struct SessionPermissionConfig {
    pub lc: Arc<RwLock<LoginConfigHandler>>,
    pub server_keyboard_enabled: Arc<RwLock<bool>>,
    pub server_file_transfer_enabled: Arc<RwLock<bool>>,
    pub server_clipboard_enabled: Arc<RwLock<bool>>,
}

pub struct ChangeDisplayRecord {
    time: Instant,
    display: i32,
    width: i32,
    height: i32,
}

enum ConnectionState {
    Connecting,
    Connected,
    Disconnected,
}

#[cfg(feature = "transport-v1")]
struct TransportV1RecoverySelection {
    purpose: Purpose,
    _terminal: AuthorityTerminalGuard,
    handoff: Option<RecoveryHandoff>,
}

#[cfg(feature = "transport-v1")]
impl TransportV1RecoverySelection {
    fn take(
        &mut self,
        expected: Purpose,
        stream: &Stream,
    ) -> hbb_common::ResultType<Option<RecoveryHandoff>> {
        hbb_common::anyhow::ensure!(
            self.purpose == expected,
            "Mismatched Transport V1 recovery purpose"
        );
        let selected = self
            .handoff
            .take()
            .ok_or_else(|| hbb_common::anyhow::anyhow!("Missing Transport V1 recovery handoff"))?;
        hbb_common::anyhow::ensure!(
            selected.matches_leg(stream),
            "Stale Transport V1 recovery handoff"
        );
        Ok(Some(selected))
    }
}

/// ConnectionRoundState is used to control the reconnecting logic.
pub struct ConnectionRoundState {
    round: u32,
    state: ConnectionState,
    #[cfg(feature = "transport-v1")]
    transport_v1_closed: tokio::sync::watch::Sender<bool>,
    #[cfg(feature = "transport-v1")]
    transport_v1_round_blocked: bool,
    #[cfg(feature = "transport-v1")]
    transport_v1_files_leg: Option<usize>,
    #[cfg(feature = "transport-v1")]
    transport_v1_recovery: Option<TransportV1RecoverySelection>,
}

impl ConnectionRoundState {
    pub fn new_round(&mut self) -> u32 {
        #[cfg(feature = "transport-v1")]
        {
            // Flutter can close the session before its first I/O thread starts.
            let closed_before_first_round = self.round == 0 && *self.transport_v1_closed.borrow();
            self.transport_v1_closed = tokio::sync::watch::channel(closed_before_first_round).0;
            self.transport_v1_files_leg = None;
            self.transport_v1_recovery = None;
        }
        self.round += 1;
        self.state = ConnectionState::Connecting;
        self.round
    }

    pub fn set_connected(&mut self) {
        self.state = ConnectionState::Connected;
        #[cfg(feature = "transport-v1")]
        if !*self.transport_v1_closed.borrow() {
            self.transport_v1_round_blocked = false;
        }
    }

    pub fn is_round_gt(&self, round: u32) -> bool {
        if round == u32::MAX && self.round == 0 {
            true
        } else {
            round < self.round
        }
    }

    pub fn set_disconnected(&mut self, round: u32) -> bool {
        if self.is_round_gt(round) {
            false
        } else {
            self.state = ConnectionState::Disconnected;
            #[cfg(feature = "transport-v1")]
            {
                self.transport_v1_recovery = None;
            }
            true
        }
    }

    pub fn is_connected(&self) -> bool {
        matches!(self.state, ConnectionState::Connected)
    }

    #[cfg(feature = "transport-v1")]
    pub(crate) fn transport_v1_close_for(
        &self,
        round: u32,
    ) -> Option<tokio::sync::watch::Receiver<bool>> {
        (!self.is_round_gt(round)).then(|| self.transport_v1_closed.subscribe())
    }

    #[cfg(feature = "transport-v1")]
    pub(crate) fn transport_v1_round_blocked(&self) -> bool {
        self.transport_v1_round_blocked
    }

    #[cfg(feature = "transport-v1")]
    pub(crate) fn bind_transport_v1_files_leg(&mut self, round: u32, leg: usize) -> bool {
        if self.round != round
            || !self.transport_v1_round_blocked
            || self.transport_v1_files_leg.is_some()
            || *self.transport_v1_closed.borrow()
        {
            return false;
        }
        self.transport_v1_files_leg = Some(leg);
        true
    }

    #[cfg(feature = "transport-v1")]
    pub(crate) fn matches_transport_v1_files_leg(&self, round: u32, leg: usize) -> bool {
        self.round == round
            && self.transport_v1_files_leg == Some(leg)
            && !matches!(self.state, ConnectionState::Disconnected)
            && !*self.transport_v1_closed.borrow()
    }

    #[cfg(feature = "transport-v1")]
    pub(crate) fn select_transport_v1_recovery(
        &mut self,
        round: u32,
        cancellation: &tokio::sync::watch::Receiver<bool>,
        purpose: Purpose,
        terminal: AuthorityTerminalGuard,
    ) -> bool {
        if self.round != round
            || !matches!(self.state, ConnectionState::Connecting)
            || self.transport_v1_recovery.is_some()
            || *self.transport_v1_closed.borrow()
            || !self
                .transport_v1_closed
                .subscribe()
                .same_channel(cancellation)
        {
            return false;
        }
        self.transport_v1_recovery = Some(TransportV1RecoverySelection {
            purpose,
            _terminal: terminal,
            handoff: None,
        });
        true
    }

    #[cfg(feature = "transport-v1")]
    pub(crate) fn install_transport_v1_recovery(
        &mut self,
        round: u32,
        cancellation: &tokio::sync::watch::Receiver<bool>,
        stream: &Stream,
        recovery: &mut Option<RecoveryHandoff>,
    ) -> bool {
        if self.round != round
            || !self.transport_v1_round_blocked
            || *self.transport_v1_closed.borrow()
            || !self
                .transport_v1_closed
                .subscribe()
                .same_channel(cancellation)
            || !matches!(self.state, ConnectionState::Connecting)
        {
            return false;
        }
        let Some(selection) = &mut self.transport_v1_recovery else {
            return false;
        };
        let Some(proof) = recovery.as_ref() else {
            return false;
        };
        if selection.handoff.is_some()
            || proof.verified.purpose() != selection.purpose
            || !proof.verified.matches_leg(stream)
        {
            return false;
        }
        if selection.purpose == Purpose::Files {
            let Some(leg) = stream.quic_control() else {
                return false;
            };
            if self.transport_v1_files_leg.is_some() {
                return false;
            }
            self.transport_v1_files_leg = Some(leg.stable_id());
        }
        selection.handoff = recovery.take();
        true
    }

    #[cfg(feature = "transport-v1")]
    #[allow(dead_code)]
    pub(crate) fn take_transport_v1_desktop_recovery(
        &mut self,
        round: u32,
        cancellation: &tokio::sync::watch::Receiver<bool>,
        stream: &Stream,
    ) -> hbb_common::ResultType<Option<RecoveryHandoff>> {
        hbb_common::anyhow::ensure!(
            self.round == round
                && self.is_connected()
                && !*self.transport_v1_closed.borrow()
                && self
                    .transport_v1_closed
                    .subscribe()
                    .same_channel(cancellation),
            "Mismatched Transport V1 Desktop round"
        );
        match &mut self.transport_v1_recovery {
            Some(selection) => selection.take(Purpose::Desktop, stream),
            None => Ok(None),
        }
    }

    #[cfg(feature = "transport-v1")]
    #[allow(dead_code)]
    pub(crate) fn take_transport_v1_recovery(
        &mut self,
        round: u32,
        cancellation: &tokio::sync::watch::Receiver<bool>,
        stream: &Stream,
    ) -> hbb_common::ResultType<Option<RecoveryHandoff>> {
        if stream.quic_control().is_none() && self.transport_v1_recovery.is_none() {
            return Ok(None);
        }
        let leg = stream
            .quic_control()
            .ok_or_else(|| hbb_common::anyhow::anyhow!("Missing Transport V1 Files leg"))?;
        hbb_common::anyhow::ensure!(
            self.is_connected()
                && stream.is_secured()
                && !leg.is_closed()
                && self.matches_transport_v1_files_leg(round, leg.stable_id())
                && self
                    .transport_v1_closed
                    .subscribe()
                    .same_channel(cancellation),
            "Mismatched Transport V1 Files round"
        );
        match &mut self.transport_v1_recovery {
            Some(selection) => selection.take(Purpose::Files, stream),
            None => Ok(None),
        }
    }

    #[cfg(feature = "transport-v1")]
    pub(crate) fn try_begin_transport_v1_commit(&mut self, round: u32) -> bool {
        if self.round != round
            || self.transport_v1_round_blocked
            || self.transport_v1_closed.is_closed()
            || *self.transport_v1_closed.borrow()
        {
            return false;
        }
        self.transport_v1_round_blocked = true;
        true
    }

    #[cfg(feature = "transport-v1")]
    fn latch_transport_v1_failure(&mut self, round: u32) -> bool {
        if self.round != round {
            return false;
        }
        self.transport_v1_round_blocked = true;
        true
    }
}

impl Default for ConnectionRoundState {
    fn default() -> Self {
        Self {
            round: 0,
            state: ConnectionState::Connecting,
            #[cfg(feature = "transport-v1")]
            transport_v1_closed: tokio::sync::watch::channel(false).0,
            #[cfg(feature = "transport-v1")]
            transport_v1_round_blocked: false,
            #[cfg(feature = "transport-v1")]
            transport_v1_files_leg: None,
            #[cfg(feature = "transport-v1")]
            transport_v1_recovery: None,
        }
    }
}

#[cfg(all(test, feature = "transport-v1"))]
mod transport_v1 {
    use super::{ConnType, ConnectionRoundState, Session};

    #[cfg(any(feature = "flutter", target_os = "android", target_os = "ios"))]
    type TestHandler = crate::flutter::FlutterHandler;
    #[cfg(not(any(feature = "flutter", target_os = "android", target_os = "ios")))]
    type TestHandler = crate::ui::remote::SciterHandler;

    #[test]
    fn a_commit_claim_blocks_reconnect_through_a_terminal_setup_failure() {
        let session = Session::<TestHandler>::default();
        session.lc.write().unwrap().initialize(
            "127.0.0.1:1".into(),
            ConnType::DEFAULT_CONN,
            None,
            false,
            None,
            None,
            None,
            "",
        );
        let (round, close) = {
            let mut state = session.connection_round_state.lock().unwrap();
            let round = state.new_round();
            let close = state.transport_v1_close_for(round).unwrap();
            assert!(state.try_begin_transport_v1_commit(round));
            assert!(state.transport_v1_round_blocked());
            (round, close)
        };
        session.reconnect(false);
        assert!(matches!(close.has_changed(), Ok(false)));
        {
            let mut state = session.connection_round_state.lock().unwrap();
            assert!(!state.is_round_gt(round));
            assert!(!state.try_begin_transport_v1_commit(round));
            assert!(state.latch_transport_v1_failure(round));
            assert!(state.set_disconnected(round));
        }
        session.reconnect(false);
        assert!(!session
            .connection_round_state
            .lock()
            .unwrap()
            .is_round_gt(round));

        let reopened = Session::<TestHandler>::default();
        assert_eq!(
            reopened.connection_round_state.lock().unwrap().new_round(),
            1
        );
    }

    #[test]
    fn only_a_current_open_round_can_claim_commit() {
        let mut state = ConnectionRoundState::default();
        let first = state.new_round();
        let old_close = state.transport_v1_close_for(first).unwrap();
        let replacement = state.new_round();
        let _close = state.transport_v1_close_for(replacement).unwrap();
        assert!(old_close.has_changed().is_err());
        assert!(!state.try_begin_transport_v1_commit(first));
        assert!(!state.bind_transport_v1_files_leg(first, 1));
        assert!(state.try_begin_transport_v1_commit(replacement));
        assert!(state.bind_transport_v1_files_leg(replacement, 7));
        state.set_connected();
        assert!(!state.transport_v1_round_blocked());
        assert!(state.matches_transport_v1_files_leg(replacement, 7));
        assert!(!state.matches_transport_v1_files_leg(replacement, 1));

        let closing = state.new_round();
        let _close = state.transport_v1_close_for(closing).unwrap();
        assert!(!state.matches_transport_v1_files_leg(closing, 7));
        state.transport_v1_closed.send_replace(true);
        assert!(!state.try_begin_transport_v1_commit(closing));
    }

    #[test]
    fn a_close_during_handoff_keeps_the_claim_blocked() {
        let session = Session::<TestHandler>::default();
        let _close = {
            let mut state = session.connection_round_state.lock().unwrap();
            let round = state.new_round();
            let close = state.transport_v1_close_for(round).unwrap();
            assert!(state.try_begin_transport_v1_commit(round));
            close
        };
        session.close();
        let mut state = session.connection_round_state.lock().unwrap();
        state.set_connected();
        assert!(state.transport_v1_round_blocked());
    }
}

impl Default for ChangeDisplayRecord {
    fn default() -> Self {
        Self {
            time: Instant::now()
                - TokioDuration::from_secs(CHANGE_RESOLUTION_VALID_TIMEOUT_SECS + 1),
            display: 0,
            width: 0,
            height: 0,
        }
    }
}

impl ChangeDisplayRecord {
    fn new(display: i32, width: i32, height: i32) -> Self {
        Self {
            time: Instant::now(),
            display,
            width,
            height,
        }
    }

    pub fn is_the_same_record(&self, display: i32, width: i32, height: i32) -> bool {
        self.time.elapsed().as_secs() < CHANGE_RESOLUTION_VALID_TIMEOUT_SECS
            && self.display == display
            && self.width == width
            && self.height == height
    }
}

#[cfg(not(any(target_os = "android", target_os = "ios")))]
impl SessionPermissionConfig {
    pub fn is_text_clipboard_required(&self) -> bool {
        self.text_clipboard_allowed(&self.lc.read().unwrap())
    }

    fn text_clipboard_allowed(&self, lc: &LoginConfigHandler) -> bool {
        *self.server_clipboard_enabled.read().unwrap()
            && *self.server_keyboard_enabled.read().unwrap()
            && !lc.get_toggle_option("disable-clipboard")
            && !lc.is_view_only()
    }

    pub(crate) fn permits_initial_clipboard(&self) -> bool {
        let lc = self.lc.read().unwrap();
        lc.initial_clipboard_enabled() && self.text_clipboard_allowed(&lc)
    }

    #[cfg(feature = "unix-file-copy-paste")]
    pub fn is_file_clipboard_required(&self) -> bool {
        let lc = self.lc.read().unwrap();
        *self.server_keyboard_enabled.read().unwrap()
            && *self.server_file_transfer_enabled.read().unwrap()
            && lc.get_toggle_option(base::config::keys::OPTION_ENABLE_FILE_COPY_PASTE)
            && !lc.is_view_only()
    }
}

impl<T: InvokeUiSession> Session<T> {
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    pub fn get_permission_config(&self) -> SessionPermissionConfig {
        SessionPermissionConfig {
            lc: self.lc.clone(),
            server_keyboard_enabled: self.server_keyboard_enabled.clone(),
            server_file_transfer_enabled: self.server_file_transfer_enabled.clone(),
            server_clipboard_enabled: self.server_clipboard_enabled.clone(),
        }
    }

    pub fn is_file_transfer(&self) -> bool {
        self.lc
            .read()
            .unwrap()
            .conn_type
            .eq(&ConnType::FILE_TRANSFER)
    }

    pub fn is_default(&self) -> bool {
        self.lc
            .read()
            .unwrap()
            .conn_type
            .eq(&ConnType::DEFAULT_CONN)
    }

    pub fn is_view_camera(&self) -> bool {
        self.lc.read().unwrap().conn_type.eq(&ConnType::VIEW_CAMERA)
    }

    pub fn is_terminal(&self) -> bool {
        self.lc.read().unwrap().conn_type.eq(&ConnType::TERMINAL)
    }

    pub fn is_port_forward(&self) -> bool {
        let conn_type = self.lc.read().unwrap().conn_type;
        conn_type == ConnType::PORT_FORWARD || conn_type == ConnType::RDP
    }

    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    pub fn is_rdp(&self) -> bool {
        self.lc.read().unwrap().conn_type.eq(&ConnType::RDP)
    }

    #[cfg(feature = "flutter")]
    pub fn is_multi_ui_session(&self) -> bool {
        self.ui_handler.is_multi_ui_session()
    }

    pub fn get_view_style(&self) -> String {
        self.lc.read().unwrap().get_view_style()
    }

    pub fn get_scroll_style(&self) -> String {
        let lc = self.lc.read().unwrap();
        #[cfg(any(windows, target_os = "linux", target_os = "macos"))]
        if let Some(value) = lc.peer_display_value(PeerDisplayOption::ScrollStyle) {
            return value.to_owned();
        }
        lc.scroll_style.clone()
    }

    pub fn get_edge_scroll_edge_thickness(&self) -> i32 {
        let lc = self.lc.read().unwrap();
        #[cfg(any(windows, target_os = "linux", target_os = "macos"))]
        if let Some(value) = lc
            .peer_display_value(PeerDisplayOption::EdgeScrollEdgeThickness)
            .and_then(|value| value.parse().ok())
        {
            return value;
        }
        lc.edge_scroll_edge_thickness
    }

    pub fn get_image_quality(&self) -> String {
        self.lc.read().unwrap().get_image_quality()
    }

    pub fn get_custom_image_quality(&self) -> Vec<i32> {
        let lc = self.lc.read().unwrap();
        #[cfg(any(windows, target_os = "linux", target_os = "macos"))]
        if let Some(value) = lc
            .peer_display_value(PeerDisplayOption::CustomImageQuality)
            .and_then(|value| value.parse().ok())
        {
            return vec![value];
        }
        lc.custom_image_quality.clone()
    }

    pub fn get_peer_version(&self) -> i64 {
        self.lc.read().unwrap().version.clone()
    }

    pub fn get_trackpad_speed(&self) -> i32 {
        let lc = self.lc.read().unwrap();
        #[cfg(any(windows, target_os = "linux", target_os = "macos"))]
        if let Some(value) = lc
            .peer_display_value(PeerDisplayOption::TrackpadSpeed)
            .and_then(|value| value.parse().ok())
        {
            return value;
        }
        lc.trackpad_speed
    }

    pub fn fallback_keyboard_mode(&self) -> String {
        let peer_version = self.get_peer_version();
        let platform = self.peer_platform();

        let supported_modes = get_supported_keyboard_modes(peer_version, &platform);
        if let Some(mode) = supported_modes.first() {
            return mode.to_string();
        } else {
            if self.get_peer_version() >= get_version_number("1.2.0") {
                return KeyboardMode::Map.to_string();
            } else {
                return KeyboardMode::Legacy.to_string();
            }
        }
    }

    // Caution: This function must be called after peer info is received.
    pub fn get_keyboard_mode(&self) -> String {
        let mode = self.lc.read().unwrap().keyboard_mode.clone();
        let keyboard_mode = KeyboardMode::from_str(&mode);

        // Note: peer_version is 0 before peer info is received.
        let peer_version = self.get_peer_version();
        let platform = self.peer_platform();

        // Saved keyboard mode still exists in this version.
        if let Ok(mode) = keyboard_mode {
            if is_keyboard_mode_supported(&mode, peer_version, &platform) {
                return mode.to_string();
            }
        }
        self.fallback_keyboard_mode()
    }

    pub fn is_keyboard_mode_supported(&self, mode: String) -> bool {
        if let Ok(mode) = KeyboardMode::from_str(&mode[..]) {
            crate::common::is_keyboard_mode_supported(
                &mode,
                self.get_peer_version(),
                &self.peer_platform(),
            )
        } else {
            false
        }
    }

    pub fn save_keyboard_mode(&self, value: String) {
        self.lc.write().unwrap().save_keyboard_mode(value);
    }

    pub fn get_reverse_mouse_wheel(&self) -> String {
        let lc = self.lc.read().unwrap();
        #[cfg(any(windows, target_os = "linux", target_os = "macos"))]
        if let Some(value) = lc.peer_display_value(PeerDisplayOption::ReverseMouseWheel) {
            return value.to_owned();
        }
        lc.reverse_mouse_wheel.clone()
    }

    pub fn get_displays_as_individual_windows(&self) -> String {
        let lc = self.lc.read().unwrap();
        #[cfg(any(windows, target_os = "linux", target_os = "macos"))]
        if let Some(value) = lc.peer_display_value(PeerDisplayOption::DisplaysAsIndividualWindows) {
            return value.to_owned();
        }
        lc.displays_as_individual_windows.clone()
    }

    pub fn get_use_all_my_displays_for_the_remote_session(&self) -> String {
        let lc = self.lc.read().unwrap();
        #[cfg(any(windows, target_os = "linux", target_os = "macos"))]
        if let Some(value) =
            lc.peer_display_value(PeerDisplayOption::UseAllMyDisplaysForTheRemoteSession)
        {
            return value.to_owned();
        }
        lc.use_all_my_displays_for_the_remote_session.clone()
    }

    pub fn save_reverse_mouse_wheel(&self, value: String) {
        self.lc.write().unwrap().save_reverse_mouse_wheel(value);
    }

    pub fn save_displays_as_individual_windows(&self, value: String) {
        self.lc
            .write()
            .unwrap()
            .save_displays_as_individual_windows(value);
    }

    pub fn save_use_all_my_displays_for_the_remote_session(&self, value: String) {
        self.lc
            .write()
            .unwrap()
            .save_use_all_my_displays_for_the_remote_session(value);
    }

    pub fn save_view_style(&self, value: String) {
        self.lc.write().unwrap().save_view_style(value);
    }

    pub fn save_scroll_style(&self, value: String) {
        self.lc.write().unwrap().save_scroll_style(value);
    }

    pub fn save_edge_scroll_edge_thickness(&self, value: i32) {
        self.lc
            .write()
            .unwrap()
            .save_edge_scroll_edge_thickness(value);
    }

    pub fn save_flutter_option(&self, k: String, v: String) {
        self.lc.write().unwrap().save_ui_flutter(k, v);
    }

    pub fn get_flutter_option(&self, k: String) -> String {
        self.lc.read().unwrap().get_ui_flutter(&k)
    }

    pub fn toggle_option(&self, name: String) {
        let msg = self.lc.write().unwrap().toggle_option(name.clone());
        #[cfg(all(target_os = "windows", not(feature = "flutter")))]
        if name == keys::OPTION_ENABLE_FILE_COPY_PASTE {
            self.send(Data::ToggleClipboardFile);
        }
        if let Some(msg) = msg {
            self.send(Data::Message(msg));
        }
    }

    pub fn toggle_privacy_mode(&self, impl_key: String, on: bool) {
        if on && self.lc.read().unwrap().privacy_entry_denied() {
            return;
        }
        let mut misc = Misc::new();
        misc.set_toggle_privacy_mode(TogglePrivacyMode {
            impl_key,
            on,
            ..Default::default()
        });
        let mut msg_out = Message::new();
        msg_out.set_misc(misc);
        self.send(Data::Message(msg_out));
    }

    pub fn get_toggle_option(&self, name: String) -> bool {
        let lc = self.lc.read().unwrap();
        #[cfg(any(windows, target_os = "linux", target_os = "macos"))]
        if name == "privacy-mode" {
            if let Some(implementation) = lc.protected_privacy_implementation() {
                return !implementation.is_empty();
            }
        }
        lc.get_toggle_option(&name)
    }

    #[cfg(all(
        feature = "flutter",
        any(windows, target_os = "linux", target_os = "macos")
    ))]
    pub(crate) fn sync_managed_follow_options(&self, eligible: bool) {
        let eligible = eligible && !self.is_multi_ui_session();
        let options = {
            let mut lc = self.lc.write().unwrap();
            let eligible = eligible && lc.peer_info.is_some();
            lc.managed_follow_options(eligible, &crate::managed_policy::display::Rules::current())
        };
        if let Some(options) = options {
            let mut misc = Misc::new();
            misc.set_option(options);
            let mut msg = Message::new();
            msg.set_misc(misc);
            self.send(Data::Message(msg));
        }
    }

    #[cfg(not(feature = "flutter"))]
    pub fn is_privacy_mode_supported(&self) -> bool {
        self.lc.read().unwrap().is_privacy_mode_supported()
    }

    #[cfg(not(target_os = "ios"))]
    pub fn is_text_clipboard_required(&self) -> bool {
        let lc = self.lc.read().unwrap();
        *self.server_clipboard_enabled.read().unwrap()
            && *self.server_keyboard_enabled.read().unwrap()
            && !lc.get_toggle_option("disable-clipboard")
            && !lc.is_view_only()
    }

    #[cfg(any(target_os = "windows", feature = "unix-file-copy-paste"))]
    pub fn is_file_clipboard_required(&self) -> bool {
        let lc = self.lc.read().unwrap();
        *self.server_keyboard_enabled.read().unwrap()
            && *self.server_file_transfer_enabled.read().unwrap()
            && lc.get_toggle_option(base::config::keys::OPTION_ENABLE_FILE_COPY_PASTE)
            && !lc.is_view_only()
    }

    #[cfg(feature = "flutter")]
    pub fn refresh_video(&self, display: i32) {
        if crate::common::is_support_multi_ui_session_num(self.lc.read().unwrap().version) {
            self.send(Data::Message(LoginConfigHandler::refresh_display(
                display as _,
            )));
        } else {
            self.send(Data::Message(LoginConfigHandler::refresh()));
        }
    }

    pub fn toggle_virtual_display(&self, index: i32, on: bool) {
        let mut misc = Misc::new();
        misc.set_toggle_virtual_display(ToggleVirtualDisplay {
            display: index,
            on,
            ..Default::default()
        });
        let mut msg_out = Message::new();
        msg_out.set_misc(misc);
        self.send(Data::Message(msg_out));
    }

    #[cfg(not(feature = "flutter"))]
    pub fn refresh_video(&self, _display: i32) {
        self.send(Data::Message(LoginConfigHandler::refresh()));
    }

    pub fn record_screen(&self, start: bool) {
        self.send(Data::RecordScreen(start));
    }

    pub fn is_screenshot_supported(&self) -> bool {
        crate::common::is_support_screenshot_num(self.lc.read().unwrap().version)
    }

    pub fn take_screenshot(&self, display: i32, sid: String) {
        self.send(Data::TakeScreenshot((display, sid)));
    }

    pub fn is_recording(&self) -> bool {
        self.lc.read().unwrap().record_state
    }

    pub fn save_custom_image_quality(&self, custom_image_quality: i32) {
        let msg = self
            .lc
            .write()
            .unwrap()
            .save_custom_image_quality(custom_image_quality);
        if let Some(msg) = msg {
            self.send(Data::Message(msg));
        }
    }

    pub fn save_image_quality(&self, value: String) {
        let (saved, msg) = self.lc.write().unwrap().save_image_quality(value.clone());
        if !saved {
            return;
        }
        if let Some(msg) = msg {
            self.send(Data::Message(msg));
        }
        if value != "custom" {
            let custom_fps = *self.lc.read().unwrap().custom_fps.lock().unwrap();
            if custom_fps.unwrap_or(30) != 30 {
                // non custom quality use 30 fps
                let msg = self.lc.write().unwrap().set_custom_fps(30, false);
                self.send(Data::Message(msg));
            }
        }
    }

    pub fn save_trackpad_speed(&self, trackpad_speed: i32) {
        self.lc.write().unwrap().save_trackpad_speed(trackpad_speed);
    }

    pub fn set_custom_fps(&self, custom_fps: i32) {
        #[cfg(any(windows, target_os = "linux", target_os = "macos"))]
        let msg = self.lc.write().unwrap().save_custom_fps(custom_fps);
        #[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
        let msg = Some(self.lc.write().unwrap().set_custom_fps(custom_fps, true));
        if let Some(msg) = msg {
            self.send(Data::Message(msg));
        }
    }

    pub fn get_remember(&self) -> bool {
        self.lc.read().unwrap().remember
    }

    #[cfg(not(feature = "flutter"))]
    pub fn set_write_override(
        &mut self,
        job_id: i32,
        file_num: i32,
        is_override: bool,
        remember: bool,
        is_upload: bool,
    ) -> bool {
        self.send(Data::SetConfirmOverrideFile((
            job_id,
            file_num,
            is_override,
            remember,
            is_upload,
        )));
        true
    }

    pub fn alternative_codecs(&self) -> (bool, bool, bool, bool) {
        let luid = self.lc.read().unwrap().adapter_luid;
        let mark_unsupported = self.lc.read().unwrap().mark_unsupported.clone();
        let decoder = scrap::codec::Decoder::supported_decodings(
            None,
            use_texture_render(),
            luid,
            &mark_unsupported,
        );
        let mut vp8 = decoder.ability_vp8 > 0;
        let mut av1 = decoder.ability_av1 > 0;
        let mut h264 = decoder.ability_h264 > 0;
        let mut h265 = decoder.ability_h265 > 0;
        let enc = &self.lc.read().unwrap().supported_encoding;
        vp8 = vp8 && enc.vp8;
        av1 = av1 && enc.av1;
        h264 = h264 && enc.h264;
        h265 = h265 && enc.h265;
        (vp8, av1, h264, h265)
    }

    pub fn update_supported_decodings(&self) {
        let msg = self.lc.write().unwrap().update_supported_decodings();
        self.send(Data::Message(msg));
    }

    pub fn use_texture_render_changed(&self) {
        self.send(Data::ResetDecoder(None));
        self.update_supported_decodings();
        self.send(Data::Message(LoginConfigHandler::refresh()));
    }

    pub fn restart_remote_device(&self) {
        let mut lc = self.lc.write().unwrap();
        lc.mark_restarting_remote_device();
        let msg = lc.restart_remote_device();
        self.send(Data::Message(msg));
    }

    pub fn get_audit_server(&self, typ: String) -> String {
        if LocalConfig::get_option("access_token").is_empty() {
            return "".to_owned();
        }
        crate::get_audit_server(
            Config::get_option("api-server"),
            Config::get_option("custom-rendezvous-server"),
            typ,
        )
    }

    pub fn send_note(&self, note: String) {
        let url = self.get_audit_server("conn".to_string());
        let id = self.get_id();
        let session_id = self.lc.read().unwrap().session_id;
        *self.last_audit_note.lock().unwrap() = note.clone();
        std::thread::spawn(move || {
            send_note(url, id, session_id, note);
        });
    }

    #[cfg(not(feature = "flutter"))]
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    pub fn is_xfce(&self) -> bool {
        crate::platform::is_xfce()
    }

    pub fn remove_port_forward(&self, port: i32) {
        let mut config = self.load_config();
        config.port_forwards = config
            .port_forwards
            .drain(..)
            .filter(|x| x.0 != port)
            .collect();
        self.save_config(config);
        self.send(Data::RemovePortForward(port));
    }

    pub fn add_port_forward(&self, port: i32, remote_host: String, remote_port: i32) {
        if !valid_forward_rule(port, &remote_host, remote_port) {
            return;
        }
        let mut config = self.load_config();
        if config
            .port_forwards
            .iter()
            .filter(|x| x.0 == port)
            .next()
            .is_some()
        {
            return;
        }
        let pf = (port, remote_host, remote_port);
        config.port_forwards.push(pf.clone());
        self.save_config(config);
        self.send(Data::AddPortForward(pf));
    }

    pub fn get_option(&self, k: String) -> String {
        let lc = self.lc.read().unwrap();
        if k.eq("remote_dir") {
            return lc.get_remote_dir();
        }
        #[cfg(any(windows, target_os = "linux", target_os = "macos"))]
        if k == "privacy-mode-impl-key" {
            if let Some(implementation) = lc.protected_privacy_implementation() {
                return implementation.to_owned();
            }
        }
        lc.get_option(&k)
    }

    pub fn set_option(&self, k: String, mut v: String) {
        #[cfg(all(feature = "flutter", any(windows, target_os = "linux", target_os = "macos")))]
        if k == base::config::keys::OPTION_CODEC_PREFERENCE {
            let msg = self.lc.write().unwrap().set_session_codec_preference(v);
            if let Some(msg) = msg {
                self.send(Data::Message(msg));
            }
            return;
        }
        let mut lc = self.lc.write().unwrap();
        if k.eq("remote_dir") {
            v = lc.get_all_remote_dir(v);
        }
        lc.set_option(k, v);
    }

    #[inline]
    pub fn load_config(&self) -> PeerConfig {
        self.lc.read().unwrap().load_config()
    }

    #[inline]
    pub(super) fn save_config(&self, config: PeerConfig) {
        self.lc.write().unwrap().save_config(config);
    }

    pub fn is_restarting_remote_device(&self) -> bool {
        self.lc.read().unwrap().is_restarting_remote_device()
    }

    #[inline]
    pub fn peer_platform(&self) -> String {
        self.lc.read().unwrap().info.platform.clone()
    }

    pub fn get_platform(&self, is_remote: bool) -> String {
        if is_remote {
            self.peer_platform()
        } else {
            whoami::platform().to_string()
        }
    }

    pub fn get_path_sep(&self, is_remote: bool) -> &'static str {
        let p = self.get_platform(is_remote);
        if &p == crate::PLATFORM_WINDOWS {
            return "\\";
        } else {
            return "/";
        }
    }

    pub fn input_os_password(&self, pass: String, activate: bool) {
        #[cfg(all(
            feature = "flutter",
            any(windows, target_os = "linux", target_os = "macos")
        ))]
        let input_session = {
            let _round = self.connection_round_state.lock().unwrap();
            let lc = self.lc.read().unwrap();
            if lc.conn_type == ConnType::DEFAULT_CONN && lc.is_view_only() {
                return;
            }
            self.with_os_input_sender(self.sender.read().unwrap().clone())
        };
        #[cfg(not(all(
            feature = "flutter",
            any(windows, target_os = "linux", target_os = "macos")
        )))]
        let input_session = self.clone();
        input_os_password(pass, activate, input_session);
    }

    #[cfg(all(
        feature = "flutter",
        any(windows, target_os = "linux", target_os = "macos")
    ))]
    pub(crate) fn with_os_input_sender(&self, sender: Option<SessionDataSender>) -> Self {
        let mut session = self.clone();
        session.sender = Arc::new(RwLock::new(sender));
        session
    }

    #[cfg(not(feature = "flutter"))]
    pub fn get_chatbox(&self) -> String {
        #[cfg(feature = "inline")]
        return crate::ui::inline::get_chatbox();
        #[cfg(not(feature = "inline"))]
        return "".to_owned();
    }

    pub fn swap_modifier_key(&self, msg: &mut KeyEvent) {
        let allow_swap_key = self.get_toggle_option("allow_swap_key".to_string());
        if allow_swap_key {
            if let Some(key_event::Union::ControlKey(ck)) = msg.union {
                let ck = ck.enum_value_or_default();
                let ck = match ck {
                    ControlKey::Control => ControlKey::Meta,
                    ControlKey::Meta => ControlKey::Control,
                    ControlKey::RControl => ControlKey::Meta,
                    ControlKey::RWin => ControlKey::Control,
                    _ => ck,
                };
                msg.set_control_key(ck);
            }
            msg.modifiers = msg
                .modifiers
                .iter()
                .map(|ck| {
                    let ck = ck.enum_value_or_default();
                    let ck = match ck {
                        ControlKey::Control => ControlKey::Meta,
                        ControlKey::Meta => ControlKey::Control,
                        ControlKey::RControl => ControlKey::Meta,
                        ControlKey::RWin => ControlKey::Control,
                        _ => ck,
                    };
                    hbb_common::protobuf::EnumOrUnknown::new(ck)
                })
                .collect();

            let code = msg.chr();
            if code != 0 {
                let mut peer = self.peer_platform().to_lowercase();
                peer.retain(|c| !c.is_whitespace());

                let key = match peer.as_str() {
                    "windows" => {
                        let key = rdev::win_key_from_scancode(code);
                        let key = match key {
                            rdev::Key::ControlLeft => rdev::Key::MetaLeft,
                            rdev::Key::MetaLeft => rdev::Key::ControlLeft,
                            rdev::Key::ControlRight => rdev::Key::MetaLeft,
                            rdev::Key::MetaRight => rdev::Key::ControlLeft,
                            _ => key,
                        };
                        rdev::win_scancode_from_key(key).unwrap_or_default()
                    }
                    "macos" => {
                        let key = rdev::macos_key_from_code(code as _);
                        let key = match key {
                            rdev::Key::ControlLeft => rdev::Key::MetaLeft,
                            rdev::Key::MetaLeft => rdev::Key::ControlLeft,
                            rdev::Key::ControlRight => rdev::Key::MetaLeft,
                            rdev::Key::MetaRight => rdev::Key::ControlLeft,
                            _ => key,
                        };
                        rdev::macos_keycode_from_key(key).unwrap_or_default() as _
                    }
                    _ => {
                        let key = rdev::linux_key_from_code(code);
                        let key = match key {
                            rdev::Key::ControlLeft => rdev::Key::MetaLeft,
                            rdev::Key::MetaLeft => rdev::Key::ControlLeft,
                            rdev::Key::ControlRight => rdev::Key::MetaLeft,
                            rdev::Key::MetaRight => rdev::Key::ControlLeft,
                            _ => key,
                        };
                        rdev::linux_keycode_from_key(key).unwrap_or_default()
                    }
                };
                msg.set_chr(key);
            }
        }
    }

    pub fn send_key_event(&self, evt: &KeyEvent) {
        // mode: legacy(0), map(1), translate(2), auto(3)
        #[cfg(all(
            feature = "flutter",
            any(windows, target_os = "linux", target_os = "macos")
        ))]
        {
            let lc = self.lc.read().unwrap();
            if lc.conn_type == ConnType::DEFAULT_CONN && lc.is_view_only() {
                return;
            }
        }
        let mut msg = evt.clone();
        self.swap_modifier_key(&mut msg);
        let mut msg_out = Message::new();
        msg_out.set_key_event(msg);
        self.send(Data::Message(msg_out));
    }

    pub fn send_chat(&self, text: String) {
        let mut misc = Misc::new();
        misc.set_chat_message(ChatMessage {
            text,
            ..Default::default()
        });
        let mut msg_out = Message::new();
        msg_out.set_misc(misc);
        self.send(Data::Message(msg_out));
    }

    // Terminal methods
    pub fn open_terminal(&self, terminal_id: i32, rows: u32, cols: u32) {
        let mut action = TerminalAction::new();
        action.set_open(OpenTerminal {
            terminal_id,
            rows,
            cols,
            ..Default::default()
        });
        let mut msg_out = Message::new();
        msg_out.set_terminal_action(action);
        self.send(Data::Message(msg_out));
    }

    pub fn send_terminal_input(&self, terminal_id: i32, data: String) {
        let mut action = TerminalAction::new();
        action.set_data(TerminalData {
            terminal_id,
            data: bytes::Bytes::from(data.into_bytes()),
            ..Default::default()
        });
        let mut msg_out = Message::new();
        msg_out.set_terminal_action(action);
        self.send(Data::Message(msg_out));
    }

    pub fn resize_terminal(&self, terminal_id: i32, rows: u32, cols: u32) {
        let mut action = TerminalAction::new();
        action.set_resize(ResizeTerminal {
            terminal_id,
            rows,
            cols,
            ..Default::default()
        });
        let mut msg_out = Message::new();
        msg_out.set_terminal_action(action);
        self.send(Data::Message(msg_out));
    }

    pub fn close_terminal(&self, terminal_id: i32) {
        let mut action = TerminalAction::new();
        action.set_close(CloseTerminal {
            terminal_id,
            ..Default::default()
        });
        let mut msg_out = Message::new();
        msg_out.set_terminal_action(action);
        self.send(Data::Message(msg_out));
    }

    pub fn capture_displays(&self, add: Vec<i32>, sub: Vec<i32>, set: Vec<i32>) {
        let mut misc = Misc::new();
        misc.set_capture_displays(CaptureDisplays {
            add,
            sub,
            set,
            ..Default::default()
        });
        let mut msg_out = Message::new();
        msg_out.set_misc(misc);
        self.send(Data::Message(msg_out));
    }

    pub fn switch_display(&self, display: i32) {
        let (w, h) = match self.lc.read().unwrap().get_custom_resolution(display) {
            Some((w, h)) => (w, h),
            None => (0, 0),
        };

        let mut misc = Misc::new();
        misc.set_switch_display(SwitchDisplay {
            display,
            width: w,
            height: h,
            ..Default::default()
        });
        let mut msg_out = Message::new();
        msg_out.set_misc(misc);
        self.send(Data::Message(msg_out));

        if !use_texture_render() {
            self.capture_displays(vec![], vec![], vec![display]);
        }
    }

    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    pub fn enter(&self, keyboard_mode: String) {
        let session_id = self.lc.read().unwrap().session_id as u128;
        keyboard::client::change_grab_status(GrabState::Run, &keyboard_mode, session_id);
    }

    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    pub fn leave(&self, keyboard_mode: String) {
        let session_id = self.lc.read().unwrap().session_id as u128;
        keyboard::client::change_grab_status(GrabState::Wait, &keyboard_mode, session_id);
    }

    // flutter only TODO new input
    pub fn input_key(
        &self,
        name: &str,
        down: bool,
        press: bool,
        alt: bool,
        ctrl: bool,
        shift: bool,
        command: bool,
    ) {
        let chars: Vec<char> = name.chars().collect();
        if chars.len() == 1 {
            let key = Key::_Raw(chars[0] as _);
            self._input_key(key, down, press, alt, ctrl, shift, command);
        } else {
            if let Some(key) = KEY_MAP.get(name) {
                self._input_key(key.clone(), down, press, alt, ctrl, shift, command);
            }
        }
    }

    pub fn input_string(&self, value: &str) {
        let mut key_event = KeyEvent::new();
        key_event.set_seq(value.to_owned());
        let mut msg_out = Message::new();
        msg_out.set_key_event(key_event);
        self.send(Data::Message(msg_out));
    }

    #[cfg(any(target_os = "ios"))]
    pub fn handle_flutter_raw_key_event(
        &self,
        _session_id: SessionID,
        _keyboard_mode: &str,
        _name: &str,
        _platform_code: i32,
        _position_code: i32,
        _lock_modes: i32,
        _down_or_up: bool,
    ) {
    }

    #[cfg(not(any(target_os = "ios")))]
    pub fn handle_flutter_raw_key_event(
        &self,
        session_id: SessionID,
        keyboard_mode: &str,
        name: &str,
        platform_code: i32,
        position_code: i32,
        lock_modes: i32,
        down_or_up: bool,
    ) {
        if name == "flutter_key" {
            self._handle_key_flutter_simulation(keyboard_mode, platform_code, down_or_up);
        } else {
            self._handle_raw_key_non_flutter_simulation(
                session_id,
                keyboard_mode,
                platform_code,
                position_code,
                lock_modes,
                down_or_up,
            );
        }
    }

    #[cfg(not(any(target_os = "ios")))]
    fn _handle_raw_key_non_flutter_simulation(
        &self,
        session_id: SessionID,
        keyboard_mode: &str,
        platform_code: i32,
        position_code: i32,
        lock_modes: i32,
        down_or_up: bool,
    ) {
        if position_code < 0 || platform_code < 0 {
            return;
        }
        let platform_code: u32 = platform_code as _;
        let position_code: KeyCode = position_code as _;

        #[cfg(not(target_os = "windows"))]
        let key = rdev::key_from_code(position_code) as rdev::Key;
        // Windows requires special handling
        #[cfg(target_os = "windows")]
        let key = rdev::get_win_key(platform_code, position_code);

        let event_type = if down_or_up {
            KeyPress(key)
        } else {
            KeyRelease(key)
        };
        let event = Event {
            time: SystemTime::now(),
            unicode: None,
            platform_code,
            position_code: position_code as _,
            event_type,
            usb_hid: 0,
            #[cfg(any(target_os = "windows", target_os = "macos"))]
            extra_data: 0,
        };
        keyboard::client::process_event_with_session(
            keyboard_mode,
            &event,
            Some(lock_modes),
            self,
            session_id,
        );
    }

    pub fn handle_flutter_key_event(
        &self,
        session_id: SessionID,
        keyboard_mode: &str,
        character: &str,
        usb_hid: i32,
        lock_modes: i32,
        down_or_up: bool,
    ) {
        if character == "flutter_key" {
            self._handle_key_flutter_simulation(keyboard_mode, usb_hid, down_or_up);
        } else {
            self._handle_key_non_flutter_simulation(
                session_id,
                keyboard_mode,
                character,
                usb_hid,
                lock_modes,
                down_or_up,
            );
        }
    }

    fn _handle_key_flutter_simulation(
        &self,
        _keyboard_mode: &str,
        platform_code: i32,
        down_or_up: bool,
    ) {
        // https://github.com/flutter/flutter/blob/master/packages/flutter/lib/src/services/keyboard_key.g.dart#L4356
        let ctrl_key = match platform_code {
            0x007f => Some(ControlKey::VolumeMute),
            0x0080 => Some(ControlKey::VolumeUp),
            0x0081 => Some(ControlKey::VolumeDown),
            0x0066 => Some(ControlKey::Power),
            _ => None,
        };
        let Some(ctrl_key) = ctrl_key else { return };
        let mut key_event = KeyEvent {
            mode: KeyboardMode::Translate.into(),
            down: down_or_up,
            ..Default::default()
        };
        key_event.set_control_key(ctrl_key);
        self.send_key_event(&key_event);
    }

    fn _handle_key_non_flutter_simulation(
        &self,
        session_id: SessionID,
        keyboard_mode: &str,
        character: &str,
        usb_hid: i32,
        lock_modes: i32,
        down_or_up: bool,
    ) {
        let key = rdev::usb_hid_key_from_code(usb_hid as _);

        #[cfg(any(target_os = "android", target_os = "ios"))]
        let position_code: KeyCode = 0;
        #[cfg(any(target_os = "android", target_os = "ios"))]
        let platform_code: KeyCode = 0;

        #[cfg(target_os = "windows")]
        let platform_code: u32 = rdev::win_code_from_key(key).unwrap_or(0);
        #[cfg(target_os = "windows")]
        let position_code: KeyCode = rdev::win_scancode_from_key(key).unwrap_or(0) as _;

        #[cfg(not(any(target_os = "windows", target_os = "android", target_os = "ios")))]
        let position_code: KeyCode = rdev::code_from_key(key).unwrap_or(0) as _;
        #[cfg(not(any(
            target_os = "windows",
            target_os = "android",
            target_os = "ios",
            target_os = "linux"
        )))]
        let platform_code: u32 = position_code as _;
        // For translate mode.
        // We need to set the platform code (keysym) if is AltGr.
        // https://github.com/rustdesk/rustdesk/blob/07cf1b4db5ef2f925efd3b16b87c33ce03c94809/src/keyboard.rs#L1029
        // https://github.com/flutter/flutter/issues/153811
        #[cfg(target_os = "linux")]
        let platform_code: u32 = position_code as _;

        let event_type = if down_or_up {
            KeyPress(key)
        } else {
            KeyRelease(key)
        };
        let event = Event {
            time: SystemTime::now(),
            unicode: if character.is_empty() {
                None
            } else {
                Some(rdev::UnicodeInfo {
                    name: Some(character.to_string()),
                    unicode: character.encode_utf16().collect(),
                    // is_dead: is not correct here, because flutter cannot detect deadcode for now.
                    is_dead: false,
                })
            },
            platform_code,
            position_code: position_code as _,
            event_type,
            #[cfg(any(target_os = "android", target_os = "ios"))]
            usb_hid: usb_hid as _,
            #[cfg(not(any(target_os = "android", target_os = "ios")))]
            usb_hid: 0,
            #[cfg(any(target_os = "windows", target_os = "macos"))]
            extra_data: 0,
        };
        keyboard::client::process_event_with_session(
            keyboard_mode,
            &event,
            Some(lock_modes),
            self,
            session_id,
        );
    }

    // flutter only TODO new input
    fn _input_key(
        &self,
        key: Key,
        down: bool,
        press: bool,
        alt: bool,
        ctrl: bool,
        shift: bool,
        command: bool,
    ) {
        let v = if press {
            3
        } else if down {
            1
        } else {
            0
        };
        let mut key_event = KeyEvent::new();
        match key {
            Key::Chr(chr) => {
                key_event.set_chr(chr);
            }
            Key::ControlKey(key) => {
                key_event.set_control_key(key.clone());
            }
            Key::_Raw(raw) => {
                key_event.set_chr(raw);
            }
        }

        if v == 1 {
            key_event.down = true;
        } else if v == 3 {
            key_event.press = true;
        }
        keyboard::client::legacy_modifiers(&mut key_event, alt, ctrl, shift, command);
        key_event.mode = KeyboardMode::Legacy.into();

        self.send_key_event(&key_event);
    }

    pub fn send_touch_scale(&self, scale: i32, alt: bool, ctrl: bool, shift: bool, command: bool) {
        let scale_evt = TouchScaleUpdate {
            scale,
            ..Default::default()
        };
        let mut touch_evt = TouchEvent::new();
        touch_evt.set_scale_update(scale_evt);
        let mut evt = PointerDeviceEvent::new();
        evt.set_touch_event(touch_evt);
        send_pointer_device_event(evt, alt, ctrl, shift, command, self);
    }

    pub fn send_touch_pan_event(
        &self,
        event: &str,
        x: i32,
        y: i32,
        alt: bool,
        ctrl: bool,
        shift: bool,
        command: bool,
    ) {
        let mut touch_evt = TouchEvent::new();
        match event {
            "pan_start" => {
                touch_evt.set_pan_start(TouchPanStart {
                    x,
                    y,
                    ..Default::default()
                });
            }
            "pan_update" => {
                let (x, y) = self.get_scroll_xy((x, y));
                touch_evt.set_pan_update(TouchPanUpdate {
                    x,
                    y,
                    ..Default::default()
                });
            }
            "pan_end" => {
                touch_evt.set_pan_end(TouchPanEnd {
                    x,
                    y,
                    ..Default::default()
                });
            }
            _ => {
                log::warn!("unknown touch pan event: {}", event);
                return;
            }
        };
        let mut evt = PointerDeviceEvent::new();
        evt.set_touch_event(touch_evt);
        send_pointer_device_event(evt, alt, ctrl, shift, command, self);
    }

    #[inline]
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    fn is_scroll_reverse_mode(&self) -> bool {
        let lc = self.lc.read().unwrap();
        #[cfg(any(windows, target_os = "linux", target_os = "macos"))]
        if let Some(value) = lc.peer_display_value(PeerDisplayOption::ReverseMouseWheel) {
            return value == "Y";
        }
        lc.reverse_mouse_wheel.eq("Y")
    }

    #[inline]
    fn get_scroll_xy(&self, xy: (i32, i32)) -> (i32, i32) {
        #[cfg(not(any(target_os = "android", target_os = "ios")))]
        if self.is_scroll_reverse_mode() {
            return (-xy.0, -xy.1);
        }
        xy
    }

    pub fn send_mouse(
        &self,
        mut mask: i32,
        x: i32,
        y: i32,
        alt: bool,
        ctrl: bool,
        shift: bool,
        command: bool,
    ) {
        #[allow(unused_mut)]
        let mut command = command;
        #[cfg(windows)]
        {
            if !command && crate::platform::windows::get_win_key_state() {
                command = true;
            }
        }

        // Compute event type once using MOUSE_TYPE_MASK for reuse
        let event_type = mask & MOUSE_TYPE_MASK;
        let (x, y) = if event_type == MOUSE_TYPE_WHEEL || event_type == MOUSE_TYPE_TRACKPAD {
            self.get_scroll_xy((x, y))
        } else {
            (x, y)
        };
        #[cfg(any(target_os = "android", target_os = "ios"))]
        let (x, y) = if event_type == MOUSE_TYPE_WHEEL || event_type == MOUSE_TYPE_TRACKPAD {
            mobile_wheel::mobile_wheel_delta((x, y), &self.lc.read().unwrap().reverse_mouse_wheel)
        } else {
            (x, y)
        };

        // #[cfg(not(any(target_os = "android", target_os = "ios")))]
        let (alt, ctrl, shift, command) =
            keyboard::client::get_modifiers_state(alt, ctrl, shift, command);
        let is_left = (mask & (MOUSE_BUTTON_LEFT << 3)) > 0;
        let is_right = (mask & (MOUSE_BUTTON_RIGHT << 3)) > 0;
        if is_left ^ is_right {
            let swap_lr = self.get_toggle_option("swap-left-right-mouse".to_string());
            if swap_lr {
                if is_left {
                    mask = (mask & (!(MOUSE_BUTTON_LEFT << 3))) | (MOUSE_BUTTON_RIGHT << 3);
                } else {
                    mask = (mask & (!(MOUSE_BUTTON_RIGHT << 3))) | (MOUSE_BUTTON_LEFT << 3);
                }
            }
        }

        send_mouse(mask, x, y, alt, ctrl, shift, command, self);
        // on macos, ctrl + left button down = right button down, up won't emit, so we need to
        // emit up myself if peer is not macos
        // to-do: how about ctrl + left from win to macos
        if cfg!(target_os = "macos") {
            let buttons = mask >> 3;
            if buttons == MOUSE_BUTTON_LEFT
                && event_type == MOUSE_TYPE_DOWN
                && ctrl
                && self.peer_platform() != "Mac OS"
            {
                self.send_mouse(
                    (MOUSE_BUTTON_LEFT << 3 | MOUSE_TYPE_UP) as _,
                    x,
                    y,
                    alt,
                    ctrl,
                    shift,
                    command,
                );
            }
        }
    }

    pub fn reconnect(&self, force_relay: bool) {
        // 1. If current session is connecting, do not reconnect.
        // 2. If the connection is established, send `Data::Close`.
        // 3. If the connection is disconnected, do nothing.
        let mut connection_round_state_lock = self.connection_round_state.lock().unwrap();
        #[cfg(feature = "transport-v1")]
        if connection_round_state_lock.transport_v1_round_blocked() {
            return;
        }
        if self.thread.lock().unwrap().is_some() {
            match connection_round_state_lock.state {
                ConnectionState::Connecting => return,
                ConnectionState::Connected if self.hardware_kvm.is_none() => {
                    self.send(Data::Close)
                }
                ConnectionState::Connected | ConnectionState::Disconnected => {}
            }
        }
        if let Some(round) = self.hardware_kvm.as_ref().and_then(|kvm| kvm.close()) {
            self.ui_handler
                .set_hardware_kvm_status(round, &base::message_proto::KvmStatus::default(), None);
        }
        let round = connection_round_state_lock.new_round();
        drop(connection_round_state_lock);

        let cloned = self.clone();

        // override only if true
        if true == force_relay {
            let mut lc = self.lc.write().unwrap();
            lc.force_relay = true;
            // An explicit retry-via-relay is a decision about this peer, not transport
            // necessity: Relay-only ICE for this round like any force-always-relay session,
            // and it is the one kind of relay that belongs in the peer's saved config.
            lc.policy_relay = true;
            lc.peer_relay = true;
        }
        let _refresh_controller_ui = {
            let mut lc = self.lc.write().unwrap();
            lc.peer_info = None;
            #[cfg(any(windows, target_os = "linux", target_os = "macos"))]
            {
                lc.recapture_peer_display().then(|| lc.is_view_only())
            }
            #[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
            None::<bool>
        };
        #[cfg(all(
            feature = "flutter",
            any(windows, target_os = "linux", target_os = "macos")
        ))]
        if let Some(view_only) = _refresh_controller_ui {
            self.ui_handler.refresh_managed_controller_ui(view_only);
            crate::flutter::update_text_clipboard_required();
            #[cfg(feature = "unix-file-copy-paste")]
            crate::flutter::update_file_clipboard_required();
        }
        self.reconnect_count.fetch_add(1, Ordering::SeqCst);
        let mut lock = self.thread.lock().unwrap();
        // No need to join the previous thread, because it will exit automatically.
        // And the previous thread will not change important states.
        *lock = Some(std::thread::spawn(move || {
            io_loop(cloned, round);
        }));
    }

    #[cfg(not(feature = "flutter"))]
    pub fn get_icon_path(&self, file_type: i32, ext: String) -> String {
        let mut path = Config::icon_path();
        if file_type == FileType::DirLink as i32 {
            let new_path = path.join("dir_link");
            if !std::fs::metadata(&new_path).is_ok() {
                #[cfg(windows)]
                allow_err!(std::os::windows::fs::symlink_file(&path, &new_path));
                #[cfg(not(windows))]
                allow_err!(std::os::unix::fs::symlink(&path, &new_path));
            }
            path = new_path;
        } else if file_type == FileType::File as i32 {
            if !ext.is_empty() {
                path = path.join(format!("file.{}", ext));
            } else {
                path = path.join("file");
            }
            if !std::fs::metadata(&path).is_ok() {
                allow_err!(std::fs::File::create(&path));
            }
        } else if file_type == FileType::FileLink as i32 {
            let new_path = path.join("file_link");
            if !std::fs::metadata(&new_path).is_ok() {
                path = path.join("file");
                if !std::fs::metadata(&path).is_ok() {
                    allow_err!(std::fs::File::create(&path));
                }
                #[cfg(windows)]
                allow_err!(std::os::windows::fs::symlink_file(&path, &new_path));
                #[cfg(not(windows))]
                allow_err!(std::os::unix::fs::symlink(&path, &new_path));
            }
            path = new_path;
        } else if file_type == FileType::DirDrive as i32 {
            if cfg!(windows) {
                path = fs::get_path("C:");
            } else if cfg!(target_os = "macos") {
                if let Ok(entries) = fs::get_path("/Volumes/").read_dir() {
                    for entry in entries {
                        if let Ok(entry) = entry {
                            path = entry.path();
                            break;
                        }
                    }
                }
            }
        }
        fs::get_string(&path)
    }

    pub fn login(
        &self,
        os_username: String,
        os_password: String,
        password: String,
        remember: bool,
    ) {
        self.send(Data::Login((os_username, os_password, password, remember)));
    }

    pub fn send2fa(&self, code: String, trust_this_device: bool) {
        let mut msg_out = Message::new();
        msg_out.set_auth_2fa(Auth2FA {
            code,
            trust_this_device,
            ..Default::default()
        });
        self.send(Data::Message(msg_out));
    }

    pub fn get_enable_trusted_devices(&self) -> bool {
        self.lc.read().unwrap().enable_trusted_devices
    }

    pub fn new_rdp(&self) {
        self.send(Data::NewRDP);
    }

    pub fn close(&self) {
        #[cfg(all(feature = "usb-tunnel", any(windows, target_os = "linux", target_os = "macos")))]
        self.lc.write().unwrap().revoke_usb();
        #[cfg(feature = "transport-v1")]
        self.cancel_transport_v1_setup();
        if self.hardware_kvm.as_ref().and_then(|kvm| kvm.close()).is_some() {
            return;
        }
        self.send(Data::Close);
    }

    #[cfg(feature = "transport-v1")]
    pub(crate) fn cancel_transport_v1_setup(&self) {
        let mut round = self.connection_round_state.lock().unwrap();
        round.transport_v1_closed.send_replace(true);
        round.transport_v1_recovery = None;
    }

    #[cfg(feature = "transport-v1")]
    pub(crate) fn show_transport_v1_start_error(&self, round: u32, text: &str) {
        // A queued UI reconnect can arrive before the terminal message is handled.
        let latched = self
            .connection_round_state
            .lock()
            .unwrap()
            .latch_transport_v1_failure(round);
        if !latched {
            return;
        }
        self.ui_handler
            .msgbox("transport-v1-terminal-error", "Error", text, "", false);
    }

    pub fn continue_insecure_connection(&self, continue_insecure: bool) {
        let data = if continue_insecure {
            Data::ContinueInsecureConnection
        } else {
            Data::RejectInsecureConnection
        };
        self.send(data);
    }

    fn try_auto_start_job_str(is_reconnected: bool, job_str: &str) -> Option<String> {
        if is_reconnected {
            let job_str = job_str.trim();
            if let Some(stripped) = job_str.strip_suffix('}') {
                format!(r#"{},"auto_start": true}}"#, stripped).into()
            } else {
                // unreachable in normal cases
                log::warn!(
                    "The last character is not '}}': {}, auto start is ignored on flutter",
                    job_str
                );
                Some(job_str.to_owned())
            }
        } else {
            None
        }
    }

    pub fn load_last_jobs(&self) {
        self.clear_all_jobs();
        let pc = self.load_config();
        if pc.transfer.write_jobs.is_empty() && pc.transfer.read_jobs.is_empty() {
            // no last jobs
            return;
        }
        let reconnect_count_thr = if cfg!(feature = "flutter") { 0 } else { 1 };
        let is_reconnected = self.reconnect_count.load(Ordering::SeqCst) > reconnect_count_thr;
        // TODO: can add a confirm dialog
        let mut cnt = 1;
        for job_str in pc.transfer.read_jobs.iter() {
            if !job_str.is_empty() {
                self.load_last_job(
                    cnt,
                    Self::try_auto_start_job_str(is_reconnected, job_str)
                        .as_deref()
                        .unwrap_or(job_str),
                    is_reconnected,
                );
                cnt += 1;
                log::info!("restore read_job: {:?}", job_str);
            }
        }
        for job_str in pc.transfer.write_jobs.iter() {
            if !job_str.is_empty() {
                self.load_last_job(
                    cnt,
                    Self::try_auto_start_job_str(is_reconnected, job_str)
                        .as_deref()
                        .unwrap_or(job_str),
                    is_reconnected,
                );
                cnt += 1;
                log::info!("restore write_job: {:?}", job_str);
            }
        }
        self.update_transfer_list();
    }

    pub fn elevate_direct(&self) {
        self.send(Data::ElevateDirect);
    }

    pub fn elevate_with_logon(&self, username: String, password: String) {
        self.send(Data::ElevateWithLogon(username, password));
    }

    #[cfg(any(target_os = "android", target_os = "ios", not(feature = "flutter")))]
    pub fn switch_sides(&self) {}

    #[cfg(feature = "flutter")]
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    #[tokio::main(flavor = "current_thread")]
    pub async fn switch_sides(&self) {
        match crate::ipc::connect(1000, "").await {
            Ok(mut conn) => {
                if conn
                    .send(&crate::ipc::Data::SwitchSidesRequest(self.get_id()))
                    .await
                    .is_ok()
                {
                    if let Ok(Some(data)) = conn.next_timeout(1000).await {
                        match data {
                            crate::ipc::Data::SwitchSidesRequest(str_uuid) => {
                                if let Ok(uuid) = Uuid::from_str(&str_uuid) {
                                    let mut misc = Misc::new();
                                    misc.set_switch_sides_request(SwitchSidesRequest {
                                        uuid: Bytes::from(uuid.as_bytes().to_vec()),
                                        ..Default::default()
                                    });
                                    let mut msg_out = Message::new();
                                    msg_out.set_misc(misc);
                                    self.send(Data::Message(msg_out));
                                }
                            }
                            _ => {}
                        }
                    }
                }
            }
            Err(err) => {
                log::info!("server not started (will try to start): {}", err);
            }
        }
    }

    fn set_custom_resolution(&self, display: &SwitchDisplay) {
        if display.width == display.original_resolution.width
            && display.height == display.original_resolution.height
        {
            self.lc
                .write()
                .unwrap()
                .set_custom_resolution(display.display, None);
        } else {
            let last_change_display = self.last_change_display.lock().unwrap();
            if last_change_display.display == display.display {
                let wh = if last_change_display.is_the_same_record(
                    display.display,
                    display.width,
                    display.height,
                ) {
                    Some((display.width, display.height))
                } else {
                    // display origin is changed, or some other events.
                    None
                };
                self.lc
                    .write()
                    .unwrap()
                    .set_custom_resolution(display.display, wh);
            }
        }
    }

    #[inline]
    pub fn handle_peer_switch_display(&self, display: &SwitchDisplay) {
        self.ui_handler.switch_display(display);
        self.set_custom_resolution(display);
    }

    #[inline]
    pub fn change_resolution(&self, display: i32, width: i32, height: i32) {
        *self.last_change_display.lock().unwrap() =
            ChangeDisplayRecord::new(display, width, height);
        self.do_change_resolution(display, width, height);
    }

    #[inline]
    fn try_change_init_resolution(&self, display: i32) {
        let Some((w, h)) = self.lc.read().unwrap().get_custom_resolution(display) else {
            return;
        };
        self.change_resolution(display, w, h);
    }

    fn do_change_resolution(&self, display: i32, width: i32, height: i32) {
        let mut misc = Misc::new();
        let resolution = Resolution {
            width,
            height,
            ..Default::default()
        };
        if crate::common::is_support_multi_ui_session_num(self.lc.read().unwrap().version) {
            misc.set_change_display_resolution(DisplayResolution {
                display,
                resolution: Some(resolution).into(),
                ..Default::default()
            });
        } else {
            misc.set_change_resolution(resolution);
        }
        let mut msg = Message::new();
        msg.set_misc(misc);
        self.send(Data::Message(msg));
    }

    #[inline]
    pub fn request_voice_call(&self) {
        #[cfg(all(feature = "transport-v1", target_os = "linux"))]
        if self.sender.read().unwrap().as_ref().is_some_and(SessionDataSender::defer_voice_setup) {
            self.send(Data::NewVoiceCall);
            return;
        }
        #[cfg(target_os = "linux")]
        std::thread::spawn(crate::ipc::start_pa);
        self.send(Data::NewVoiceCall);
    }

    #[inline]
    pub fn close_voice_call(&self) {
        self.send(Data::CloseVoiceCall);
    }

    pub fn send_selected_session_id(&self, sid: String) {
        if let Ok(sid) = sid.parse::<u32>() {
            self.lc.write().unwrap().selected_windows_session_id = Some(sid);
            let mut misc = Misc::new();
            misc.set_selected_sid(sid);
            let mut msg = Message::new();
            msg.set_misc(misc);
            self.send(Data::Message(msg));
            let pi = self.lc.read().unwrap().peer_info.clone();
            if let Some(pi) = pi {
                if pi.windows_sessions.current_sid == sid {
                    if self.is_file_transfer() {
                        if pi.username.is_empty() {
                            self.on_error(
                                "No active console user logged on, please connect and logon first.",
                            );
                        } else {
                            #[cfg(not(feature = "flutter"))]
                            {
                                let remote_dir = self.get_option("remote_dir".to_string());
                                let show_hidden =
                                    !self.get_option("remote_show_hidden".to_string()).is_empty();
                                self.read_remote_dir(remote_dir, show_hidden);
                            }
                        }
                    } else if !self.is_terminal() {
                        self.msgbox(
                            "success",
                            "Successful",
                            "Connected, waiting for image...",
                            "",
                        );
                    }
                }
            }
        } else {
            log::error!("selected invalid sid: {}", sid);
        }
    }

    #[inline]
    pub fn request_init_msgs(&self, display: usize) {
        self.send_message_query(display);
    }

    fn send_message_query(&self, display: usize) {
        let mut misc = Misc::new();
        misc.set_message_query(MessageQuery {
            switch_display: display as _,
            ..Default::default()
        });
        let mut msg = Message::new();
        msg.set_misc(misc);
        self.send(Data::Message(msg));
    }

    pub fn get_conn_token(&self) -> Option<String> {
        self.lc.read().unwrap().get_conn_token()
    }

    pub fn printer_response(&self, id: i32, path: String, printer_name: String) {
        self.printer_names.write().unwrap().insert(id, printer_name);
        let to = std::env::temp_dir().join(format!("rustdesk_printer_{id}"));
        self.send(Data::SendFiles((
            id,
            base::fs::JobType::Printer.into(),
            path,
            to.to_string_lossy().to_string(),
            0,
            false,
            true,
        )));
    }
}

pub trait InvokeUiSession: Send + Sync + Clone + 'static + Sized + Default {
    fn set_cursor_data(&self, cd: CursorData);
    fn set_cursor_id(&self, id: String);
    fn set_cursor_position(&self, cp: CursorPosition);
    fn set_display(&self, x: i32, y: i32, w: i32, h: i32, cursor_embedded: bool, scale: f64);
    fn switch_display(&self, display: &SwitchDisplay);
    fn set_peer_info(&self, peer_info: &PeerInfo); // flutter
    fn set_hardware_kvm_status(
        &self,
        _round: u32,
        _status: &base::message_proto::KvmStatus,
        _display: Option<&DisplayInfo>,
    ) {}
    fn publish_hardware_kvm_frame(
        &self,
        _round: &crate::client::hardware_kvm::native::NativeRound,
        _display: usize,
        _image: &mut scrap::ImageRgb,
        _texture: *mut std::ffi::c_void,
        _pixelbuffer: bool,
    ) {}
    fn set_displays(&self, displays: &Vec<DisplayInfo>);
    fn set_platform_additions(&self, data: &str);
    fn on_connected(&self, conn_type: ConnType);
    fn update_privacy_mode(&self);
    fn update_privacy_mode_with_impl(&self, _implementation: &str) {
        self.update_privacy_mode();
    }
    #[cfg(all(
        feature = "flutter",
        any(windows, target_os = "linux", target_os = "macos")
    ))]
    fn refresh_managed_controller_ui(&self, _view_only: bool) {}
    fn set_permission(&self, name: &str, value: bool);
    fn close_success(&self);
    fn update_quality_status(&self, qs: QualityStatus);
    fn set_connection_type(&self, is_secured: bool, direct: bool, stream_type: &str);
    fn set_connection_type_with_ip(
        &self,
        is_secured: bool,
        direct: bool,
        stream_type: &str,
        _target_ip: Option<std::net::IpAddr>,
    ) {
        self.set_connection_type(is_secured, direct, stream_type);
    }
    fn set_fingerprint(&self, fingerprint: String);
    fn job_error(&self, id: i32, err: String, file_num: i32);
    fn job_done(&self, id: i32, file_num: i32);
    fn clear_all_jobs(&self);
    fn new_message(&self, msg: String);
    fn update_transfer_list(&self);
    fn load_last_job(&self, cnt: i32, job_json: &str, auto_start: bool);
    fn update_folder_files(
        &self,
        id: i32,
        entries: &Vec<FileEntry>,
        path: String,
        is_local: bool,
        only_count: bool,
    );
    fn confirm_delete_files(&self, id: i32, i: i32, name: String);
    fn override_file_confirm(
        &self,
        id: i32,
        file_num: i32,
        to: String,
        is_upload: bool,
        is_identical: bool,
    );
    fn update_block_input_state(&self, on: bool);
    fn job_progress(&self, id: i32, file_num: i32, speed: f64, finished_size: f64);
    fn adapt_size(&self);
    fn on_rgba(&self, display: usize, rgba: &mut scrap::ImageRgb);
    #[cfg(feature = "transport-v1")]
    fn desktop_renderer_ready(&self) -> bool {
        false
    }
    #[cfg(feature = "transport-v1")]
    fn post_desktop_notice(
        &self,
        _notice: crate::client::desktop_publication::DesktopNotice<'_>,
        _publication: &crate::client::desktop_publication::DesktopPublication,
    ) -> bool {
        false
    }
    #[cfg(all(feature = "transport-v1", feature = "flutter", target_os = "macos"))]
    fn desktop_render_owner(&self) -> Option<&Arc<crate::flutter::desktop_render::Owner>> {
        None
    }
    #[cfg(all(feature = "transport-v1", feature = "flutter", target_os = "macos"))]
    fn start_desktop_render(
        &self,
        _publication: Arc<crate::client::desktop_publication::DesktopPublication>,
        _egress: crate::transport_v1::desktop_io::DesktopEgress,
    ) -> Option<crate::flutter::desktop_render::Round> {
        None
    }
    fn msgbox(&self, msgtype: &str, title: &str, text: &str, link: &str, retry: bool);
    #[cfg(all(feature = "flutter", any(windows, target_os = "linux", target_os = "macos")))]
    fn prompt_lan_fingerprint(
        &self,
        _request: &str,
        _endpoint: &str,
        _id: &str,
        _fingerprint: &str,
        _changed: bool,
    ) -> Option<tokio::sync::oneshot::Receiver<bool>> {
        None
    }
    #[cfg(any(target_os = "android", target_os = "ios"))]
    fn clipboard(&self, content: String);
    fn cancel_msgbox(&self, tag: &str);
    fn switch_back(&self, id: &str);
    fn portable_service_running(&self, running: bool);
    fn on_voice_call_started(&self);
    fn on_voice_call_closed(&self, reason: &str);
    fn on_voice_call_waiting(&self);
    fn on_voice_call_incoming(&self);
    fn get_rgba(&self, display: usize) -> *const u8;
    fn next_rgba(&self, display: usize);
    #[cfg(all(feature = "vram", feature = "flutter"))]
    fn on_texture(&self, display: usize, texture: *mut c_void);
    fn set_multiple_windows_session(&self, sessions: Vec<WindowsSession>);
    fn set_current_display(&self, disp_idx: i32);
    #[cfg(feature = "flutter")]
    fn is_multi_ui_session(&self) -> bool;
    fn update_record_status(&self, start: bool);
    fn update_empty_dirs(&self, _res: ReadEmptyDirsResponse) {}
    fn printer_request(&self, id: i32, path: String);
    fn handle_screenshot_resp(&self, sid: String, msg: String);
    fn handle_terminal_response(&self, response: TerminalResponse);
}

impl<T: InvokeUiSession> Deref for Session<T> {
    type Target = T;

    fn deref(&self) -> &Self::Target {
        &self.ui_handler
    }
}

impl<T: InvokeUiSession> DerefMut for Session<T> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.ui_handler
    }
}

impl<T: InvokeUiSession> FileManager for Session<T> {}

fn connection_error_display(title: &str, text: &str) -> Option<String> {
    use crate::ui_interface::is_inherited_address;
    use base::config::keys::{OPTION_CUSTOM_RENDEZVOUS_SERVER, OPTION_RELAY_SERVER};
    use hbb_common::config::{EXE_RENDEZVOUS_SERVER, PROD_RENDEZVOUS_SERVER};

    if title != "Connection Error" {
        return None;
    }
    let mut server = EXE_RENDEZVOUS_SERVER.read().unwrap().clone();
    if server.is_empty() {
        let custom = Config::get_option(OPTION_CUSTOM_RENDEZVOUS_SERVER);
        if custom.is_empty() {
            server = PROD_RENDEZVOUS_SERVER.read().unwrap().clone();
        } else if is_inherited_address(OPTION_CUSTOM_RENDEZVOUS_SERVER, &custom) {
            server = custom;
        }
    }
    let relay = Config::get_option(OPTION_RELAY_SERVER);
    let inherited_relay = if relay.is_empty() && !server.is_empty() {
        let id = crate::check_port(&server, hbb_common::config::RENDEZVOUS_PORT);
        crate::increase_port(id, 1)
    } else if is_inherited_address(OPTION_RELAY_SERVER, &relay) {
        relay
    } else {
        String::new()
    };
    embedded_server_error(text, &server, &inherited_relay)
}

fn embedded_server_error(text: &str, server: &str, relay: &str) -> Option<String> {
    let (_, detail) = text
        .split_once("Failed to connect to ")
        .or_else(|| text.split_once("Failed to look up host for "))
        .or_else(|| text.split_once("Invalid server address: "))?;
    let target = detail.split(": ").next()?;
    let matches = |address: &str, port| {
        !address.is_empty()
            && (target.eq_ignore_ascii_case(address)
                || target.eq_ignore_ascii_case(&crate::check_port(address, port)))
    };
    let label = if matches(server, hbb_common::config::RENDEZVOUS_PORT) {
        "rendezvous server"
    } else if matches(relay, hbb_common::config::RELAY_PORT) {
        "relay server"
    } else {
        return None;
    };
    Some(text.replace(target, label))
}

#[cfg(test)]
mod connection_error_tests {
    use super::embedded_server_error;

    #[test]
    fn embedded_server_errors_keep_the_diagnostic() {
        let error = "Failed to connect to id.example:21116: refused: Please try later";
        assert_eq!(
            embedded_server_error(error, "id.example", "").as_deref(),
            Some("Failed to connect to rendezvous server: refused: Please try later")
        );
        let relay = "Failed to connect to id.example:21117";
        assert_eq!(
            embedded_server_error(relay, "id.example:21116", "id.example:21117").as_deref(),
            Some("Failed to connect to relay server")
        );
        assert_eq!(embedded_server_error(relay, "id.example", ""), None);
        assert_eq!(embedded_server_error(error, "other.example", ""), None);
    }

    #[test]
    fn inherited_relay_is_hidden_even_with_a_manual_id_server() {
        let error = "Failed to connect to relay.example:21117: refused";
        assert_eq!(
            embedded_server_error(error, "", "relay.example").as_deref(),
            Some("Failed to connect to relay server: refused")
        );
        assert_eq!(embedded_server_error(error, "", ""), None);
        assert_eq!(
            embedded_server_error("Failed to look up host for relay.example", "", "relay.example")
                .as_deref(),
            Some("Failed to look up host for relay server")
        );
    }
}

#[async_trait]
impl<T: InvokeUiSession> Interface for Session<T> {
    #[cfg(all(feature = "flutter", any(windows, target_os = "linux", target_os = "macos")))]
    async fn confirm_lan_fingerprint(
        self,
        endpoint: &str,
        id: &str,
        fingerprint: &str,
        changed: bool,
    ) -> hbb_common::ResultType<bool> {
        let request = Uuid::new_v4().to_string();
        let Some(reply) = self.ui_handler.prompt_lan_fingerprint(
            &request, endpoint, id, fingerprint, changed,
        ) else {
            return Ok(false);
        };
        match tokio::time::timeout(TokioDuration::from_secs(30), reply).await {
            Ok(Ok(accepted)) => Ok(accepted),
            _ => {
                self.ui_handler.cancel_msgbox(&request);
                Ok(false)
            }
        }
    }

    fn get_lch(&self) -> Arc<RwLock<LoginConfigHandler>> {
        return self.lc.clone();
    }

    fn send(&self, data: Data) {
        #[cfg(feature = "transport-v1")]
        {
            let result = self.sender.read().unwrap().as_ref().map(|sender| sender.send(data));
            if let Some(Err(error @ crate::transport_v1::file_ingress::SendFailure::UnsupportedJob { id, file_num })) = result {
                self.ui_handler.job_error(id, error.to_string(), file_num);
            }
        }
        #[cfg(not(feature = "transport-v1"))]
        if let Some(sender) = self.sender.read().unwrap().as_ref() {
            sender.send(data).ok();
        }
    }

    fn msgbox(&self, msgtype: &str, title: &str, text: &str, link: &str) {
        let direct = self.lc.read().unwrap().direct;
        let received = self.lc.read().unwrap().received;
        let retry_for_relay = direct == Some(true) && !received;
        let retry = check_if_retry(msgtype, title, text, retry_for_relay)
            && !crate::client::secure_lan::is_lan_target(self.lc.read().unwrap().get_id());
        let display = connection_error_display(title, text);
        let text = display.as_deref().unwrap_or(text);
        self.ui_handler.msgbox(msgtype, title, text, link, retry);
    }

    fn handle_login_error(&self, err: &str) -> bool {
        handle_login_error(self.lc.clone(), err, self)
    }

    fn set_multiple_windows_session(&self, sessions: Vec<WindowsSession>) {
        self.ui_handler.set_multiple_windows_session(sessions);
    }

    fn handle_peer_info(&self, mut pi: PeerInfo) {
        log::debug!("handle_peer_info :{:?}", pi);
        self.lc.write().unwrap().peer_info = Some(pi.clone());
        if pi.current_display as usize >= pi.displays.len() {
            pi.current_display = 0;
        }
        if get_version_number(&pi.version) < get_version_number("1.1.10") {
            self.set_permission("restart", false);
        }
        if self.is_file_transfer() {
            if pi.username.is_empty() && pi.windows_sessions.sessions.is_empty() {
                self.on_error("No active console user logged on, please connect and logon first.");
                return;
            }
        } else if !self.is_port_forward() && !self.is_terminal() {
            if pi.displays.is_empty() {
                self.lc.write().unwrap().handle_peer_info(&pi);
                self.update_privacy_mode();
                let msg = if self.is_view_camera() {
                    "No cameras"
                } else {
                    "No displays"
                };
                self.msgbox("error", "Error", msg, "");
                return;
            }
            if !self.is_view_camera() {
                self.try_change_init_resolution(pi.current_display);
                let (p, view_only) = {
                    let lc = self.lc.read().unwrap();
                    (lc.should_auto_login(), lc.is_view_only())
                };
                if !view_only && !p.is_empty() {
                    crate::client::auto_login(p, &pi, self.clone());
                }
            }
            let current = &pi.displays[pi.current_display as usize];
            self.set_display(
                current.x,
                current.y,
                current.width,
                current.height,
                current.cursor_embedded,
                current.scale,
            );
        }
        self.update_privacy_mode();
        // Clear audit_guid when connection is established successfully
        *self.audit_guid.lock().unwrap() = String::new();
        *self.last_audit_note.lock().unwrap() = String::new();
        // Save recent peers, then push event to flutter. So flutter can refresh peer page.
        self.lc.write().unwrap().handle_peer_info(&pi);
        self.set_peer_info(&pi);
        if self.is_file_transfer() {
            self.close_success();
        } else if !self.is_port_forward() && !self.is_terminal() {
            self.msgbox(
                "success",
                "Successful",
                "Connected, waiting for image...",
                "",
            );
        }
        self.on_connected(self.lc.read().unwrap().conn_type);
        #[cfg(windows)]
        {
            let mut path = std::env::temp_dir();
            path.push(self.get_id());
            let path = path.with_extension(crate::get_app_name().to_lowercase());
            std::fs::File::create(&path).ok();
            if let Some(path) = path.to_str() {
                crate::platform::windows::add_recent_document(&path);
            }
        }
        if !pi.windows_sessions.sessions.is_empty() {
            let selected = self
                .lc
                .read()
                .unwrap()
                .selected_windows_session_id
                .to_owned();
            if selected == Some(pi.windows_sessions.current_sid) {
                self.send_selected_session_id(pi.windows_sessions.current_sid.to_string());
            } else {
                self.set_multiple_windows_session(pi.windows_sessions.sessions.clone());
            }
        }
    }

    async fn handle_hash(&self, pass: &str, hash: Hash, trust: &mut crate::trusted_devices::client::Session, peer: &mut Stream) -> bool {
        handle_hash(self.lc.clone(), pass, hash, self, trust, peer).await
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
        if let Err(error) = handle_login_from_ui(
            self.lc.clone(),
            os_username,
            os_password,
            password,
            remember,
            trust,
            peer,
        )
        .await {
            self.on_error(&error.to_string());
        }
    }

    async fn handle_test_delay(&self, t: TestDelay, peer: &mut Stream) {
        if !t.from_client {
            self.update_quality_status(QualityStatus {
                delay: Some(t.last_delay as _),
                target_bitrate: Some(t.target_bitrate as _),
                codec_hw_encode: crate::client::decode_hw_encode(t.hw_encode),
                ..Default::default()
            });
            handle_test_delay(t, peer).await;
        }
    }

    fn swap_modifier_mouse(&self, msg: &mut base::protos::message::MouseEvent) {
        let allow_swap_key = self.get_toggle_option("allow_swap_key".to_string());
        if allow_swap_key {
            msg.modifiers = msg
                .modifiers
                .iter()
                .map(|ck| {
                    let ck = ck.enum_value_or_default();
                    let ck = match ck {
                        ControlKey::Control => ControlKey::Meta,
                        ControlKey::Meta => ControlKey::Control,
                        ControlKey::RControl => ControlKey::Meta,
                        ControlKey::RWin => ControlKey::Control,
                        _ => ck,
                    };
                    hbb_common::protobuf::EnumOrUnknown::new(ck)
                })
                .collect();
        };
    }
}

impl<T: InvokeUiSession> Session<T> {
    pub fn lock_screen(&self) {
        self.send_key_event(&crate::keyboard::client::event_lock_screen());
    }
    pub fn ctrl_alt_del(&self) {
        self.send_key_event(&crate::keyboard::client::event_ctrl_alt_del(
            &self.peer_platform(),
        ));
    }
}

#[tokio::main(flavor = "current_thread")]
pub async fn io_loop<T: InvokeUiSession>(handler: Session<T>, round: u32) {
    #[cfg(any(target_os = "android", target_os = "ios"))]
    let (sender, receiver) = mpsc::unbounded_channel::<Data>();
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    let (sender, mut receiver) = mpsc::unbounded_channel::<Data>();
    #[cfg(feature = "transport-v1")]
    let ui_sender = if handler.is_file_transfer()
        && crate::transport_v1::policy::files_recovery_enabled()
    {
        SessionDataSender::candidate(sender.clone())
    } else if crate::client::Client::may_select_desktop_recovery(&handler.lc.read().unwrap())
        && handler.ui_handler.desktop_renderer_ready()
    {
        SessionDataSender::desktop_candidate(sender.clone())
    } else {
        sender.clone().into()
    };
    #[cfg(not(feature = "transport-v1"))]
    let ui_sender = sender.clone();
    {
        let state = handler.connection_round_state.lock().unwrap();
        if state.is_round_gt(round) {
            return;
        }
        *handler.sender.write().unwrap() = Some(ui_sender.clone());
    }
    let token = LocalConfig::get_option("access_token");
    let key = crate::get_key(false).await;
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    if handler.is_port_forward() {
        handler.lc.write().unwrap().port_forward_mux = crate::port_forward::mux_enabled();
        if handler.is_rdp() {
            let port = handler
                .get_option("rdp_port".to_owned())
                .parse::<i32>()
                .unwrap_or(3389);
            std::env::set_var(
                "rdp_username",
                handler.get_option("rdp_username".to_owned()),
            );
            std::env::set_var(
                "rdp_password",
                handler.get_option("rdp_password".to_owned()),
            );
            log::info!("Remote rdp port: {}", port);
            start_one_port_forward(handler, 0, "".to_owned(), port, receiver, &key, &token, None).await;
        } else if handler.args.len() == 0 {
            let pfs = handler.lc.read().unwrap().port_forwards.clone();
            let mut queues = HashMap::<i32, mpsc::UnboundedSender<Data>>::new();
            let mut pool = std::sync::Weak::new();
            for d in pfs {
                sender.send(Data::AddPortForward(d)).ok();
            }
            loop {
                match receiver.recv().await {
                    Some(Data::AddPortForward((port, remote_host, remote_port))) => {
                        if !valid_forward_rule(port, &remote_host, remote_port) {
                            continue;
                        }
                        let (sender, receiver) = mpsc::unbounded_channel::<Data>();
                        queues.insert(port, sender);
                        let handler = handler.clone();
                        let key = key.clone();
                        let token = token.clone();
                        let shared = crate::port_forward::TunnelPool::join(&mut pool);
                        tokio::spawn(async move {
                            start_one_port_forward(
                                handler,
                                port,
                                remote_host,
                                remote_port,
                                receiver,
                                &key,
                                &token,
                                Some(shared),
                            )
                            .await;
                        });
                    }
                    Some(Data::RemovePortForward(port)) => {
                        if let Some(s) = queues.remove(&port) {
                            s.send(Data::Close).ok();
                        }
                    }
                    Some(Data::Close) => {
                        // Pass the close on before leaving: breaking alone drops the mappings
                        // with this runtime before they ever see it, so no KCP tunnel could
                        // tell its peer it is closing (see the wait below).
                        for s in queues.values() {
                            s.send(Data::Close).ok();
                        }
                        break;
                    }
                    Some(d) => {
                        for (_, s) in queues.iter() {
                            s.send(d.clone()).ok();
                        }
                    }
                    _ => {}
                }
            }
        } else {
            let port = handler.args[0].parse::<i32>().unwrap_or(0);
            if handler.args.len() != 3
                || port <= 0
                || !valid_forward_rule(port, &handler.args[1], handler.args[2].parse::<i32>().unwrap_or(0))
            {
                handler.on_error("Invalid arguments, usage:<br><br> rustdesk --port-forward remote-id listen-port remote-host remote-port");
                return;
            }
            let remote_host = handler.args[1].clone();
            let remote_port = handler.args[2].parse::<i32>().unwrap_or(0);
            start_one_port_forward(
                handler,
                port,
                remote_host,
                remote_port,
                receiver,
                &key,
                &token,
                None,
            )
            .await;
        }
        // Lets KCP tunnels tell their peers they are closing before this runtime is dropped.
        crate::port_forward::wait_for_tunnel_close_reasons().await;
        return;
    }
    let mut remote = Remote::new(handler, receiver, ui_sender);
    remote.io_loop(&key, &token, round).await;
    let _ = remote.sync_jobs_status_to_local().await;
}

// The signed key keeps TCP and UDP on the same local port independently removable.
pub(crate) fn valid_forward_rule(local: i32, host: &str, remote: i32) -> bool {
    (1..=65535).contains(&local.unsigned_abs())
        && (1..=65535).contains(&remote)
        && (local > 0 || host.is_empty() || base::port_forward::valid_host(host))
}

#[cfg(not(any(target_os = "android", target_os = "ios")))]
async fn start_one_port_forward<T: InvokeUiSession>(
    handler: Session<T>,
    port: i32,
    remote_host: String,
    remote_port: i32,
    receiver: mpsc::UnboundedReceiver<Data>,
    key: &str,
    token: &str,
    shared: Option<Arc<crate::port_forward::TunnelPool>>,
) {
    if let Err(err) = crate::port_forward::listen(
        handler.get_id(),
        handler.password.clone(),
        port,
        handler.clone(),
        receiver,
        key,
        token,
        handler.lc.clone(),
        remote_host,
        remote_port,
        shared,
    )
    .await
    {
        handler.on_error(&format!("Failed to listen on {}: {}", port.unsigned_abs(), err));
    }
    log::info!("port forward (:{}) exit", port);
}

#[tokio::main(flavor = "current_thread")]
async fn send_note(url: String, id: String, sid: u64, note: String) {
    let body = serde_json::json!({ "id": id, "session_id": sid, "note": note });
    allow_err!(crate::post_request(url, body.to_string(), "").await);
}
