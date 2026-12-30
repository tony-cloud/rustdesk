#[path = "ipc/auth.rs"]
mod ipc_auth;
#[cfg(all(feature = "usb-tunnel", any(windows, target_os = "linux", target_os = "macos")))]
#[path = "ipc/usb_cm.rs"]
mod usb_cm;
#[cfg(all(
    feature = "transport-v1",
    any(windows, target_os = "linux", target_os = "macos")
))]
#[path = "ipc/transport_authority.rs"]
pub(crate) mod transport_authority;
#[cfg(all(windows, test))]
#[path = "ipc/config_tests.rs"]
pub(crate) mod config_tests;
#[cfg(any(target_os = "linux", target_os = "macos"))]
#[path = "ipc/unix_credentials.rs"]
pub(crate) mod unix_credentials;
#[cfg(windows)]
#[path = "ipc/windows.rs"]
mod ipc_windows;
#[cfg(windows)]
#[path = "ipc/portable.rs"]
pub(crate) mod portable;
#[cfg(any(target_os = "linux", target_os = "macos"))]
#[path = "ipc/fs.rs"]
mod ipc_fs;
// The DRM/KMS capture producer, the `_drm` channel and its SCM_RIGHTS framing live in their own
// module, declared the same way as the other pieces of this file, so the opt-in feature adds a
// bounded, self-contained surface here instead of ~1800 lines in the middle of the shared IPC.
#[cfg(all(target_os = "linux", feature = "drm"))]
#[path = "ipc/drm.rs"]
mod ipc_drm;
// Re-exported so the paths callers already use (`crate::ipc::start_drm`, `crate::ipc::connect_drm`,
// `crate::ipc::DrmDisplayInfo`) keep working, and so the `Data` variants can name the two
// payload types.
#[cfg(all(target_os = "linux", feature = "drm"))]
pub use ipc_drm::{start_drm, DmabufDesc, DrmDisplayInfo};
#[cfg(all(target_os = "linux", feature = "drm"))]
pub(crate) use ipc_drm::DrmConn;
#[cfg(all(target_os = "linux", feature = "drm"))]
pub(crate) use ipc_drm::connect_drm;

#[cfg(feature = "transport-v1")]
use crate::transport_v1::config::ServiceSnapshot;
use crate::{
    common::{is_server, CheckTestNatType},
    privacy_mode,
    privacy_mode::PrivacyModeState,
    rendezvous_mediator::RendezvousMediator,
    trusted_devices::authority,
    ui_interface::{get_local_option, set_local_option},
};
#[cfg(any(windows, target_os = "linux", target_os = "macos"))]
use crate::managed_policy::delivery::{bootstrap_host_reply, BOOTSTRAP_HOST_PREFIX};
use bytes::Bytes;
#[cfg(not(any(target_os = "android", target_os = "ios")))]
pub use clipboard::ClipboardFile;
#[cfg(target_os = "linux")]
use hbb_common::anyhow;
use hbb_common::{
    allow_err, bail, bytes,
    bytes_codec::BytesCodec,
    config::{self, Config, Config2},
    futures::StreamExt as _,
    futures_util::sink::SinkExt,
    log, password_security as password, timeout,
    tokio::{
        self,
        io::{AsyncRead, AsyncWrite},
    },
    tokio_util::codec::Framed,
    ResultType,
};
use base::config::keys::{self, OPTION_ALLOW_WEBSOCKET};
#[cfg(windows)]
pub(crate) use ipc_auth::authorize_windows_portable_service_ipc_connection;
#[cfg(windows)]
pub(crate) use ipc_auth::ensure_peer_executable_matches_current_by_pid_opt;
#[cfg(windows)]
pub(crate) use ipc_auth::log_rejected_windows_ipc_connection;
#[cfg(any(target_os = "linux", target_os = "macos"))]
use ipc_auth::{
    active_uid, authorize_service_scoped_ipc_connection, authorize_unix_main_ipc_connection,
};
#[cfg(target_os = "macos")]
use ipc_auth::authorize_user_server_process;
#[cfg(windows)]
use ipc_auth::{
    authorize_windows_main_ipc_connection, is_windows_main_or_service_ipc,
    portable_service_listener_security_attributes,
};
#[cfg(target_os = "linux")]
pub(crate) use ipc_auth::{
    ensure_peer_executable_matches_current_by_fd, is_allowed_service_peer_uid,
    log_rejected_uinput_connection, peer_uid_from_fd,
};
#[cfg(target_os = "linux")]
use ipc_fs::terminal_count_candidate_uids;
#[cfg(any(target_os = "linux", target_os = "macos"))]
use ipc_fs::{
    check_pid, ensure_secure_ipc_parent_dir, scrub_secure_ipc_parent_dir,
    should_scrub_parent_entries_after_check_pid, write_pid,
};
// Gated with the module that uses it, so a `drm`-less build does not carry an unused import.
#[cfg(all(target_os = "linux", feature = "drm"))]
use ipc_fs::remove_ipc_entry_via_secure_parent_fd;
use parity_tokio_ipc::{
    Connection as Conn, ConnectionClient as ConnClient, Endpoint, Incoming, SecurityAttributes,
};
use serde_derive::{Deserialize, Serialize};
#[cfg(any(target_os = "linux", target_os = "macos"))]
use std::cell::Cell;
#[cfg(any(target_os = "linux", target_os = "macos"))]
use std::os::unix::fs::PermissionsExt;
use std::{
    collections::HashMap,
    sync::atomic::{AtomicBool, Ordering},
};

// IPC actions here.
pub const IPC_ACTION_CLOSE: &str = "close";
#[cfg(target_os = "windows")]
const PORTABLE_SERVICE_IPC_HANDSHAKE_TIMEOUT_MS: u64 = 3_000;
#[cfg(target_os = "windows")]
pub(crate) const IPC_TOKEN_LEN: usize = 64;
#[cfg(target_os = "windows")]
const IPC_TOKEN_RANDOM_BYTES: usize = IPC_TOKEN_LEN / 2;
#[cfg(target_os = "windows")]
const _: () = assert!(IPC_TOKEN_LEN % 2 == 0);
pub static EXIT_RECV_CLOSE: AtomicBool = AtomicBool::new(true);

#[cfg(any(target_os = "linux", target_os = "macos"))]
thread_local! {
    static USE_USER_MAIN_IPC: Cell<bool> = Cell::new(false);
}

#[must_use = "bind this guard to a local variable to keep the IPC scope active"]
/// Thread-local guard for routing root main IPC to the active user on Linux/macOS.
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(crate) struct UserMainIpcScope {
    previous: bool,
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
impl UserMainIpcScope {
    pub(crate) fn new() -> Self {
        let previous = USE_USER_MAIN_IPC.with(|use_user_main| {
            let previous = use_user_main.get();
            use_user_main.set(true);
            previous
        });
        Self { previous }
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
impl Drop for UserMainIpcScope {
    fn drop(&mut self) {
        USE_USER_MAIN_IPC.with(|use_user_main| use_user_main.set(self.previous));
    }
}

#[inline]
pub async fn connect_service(ms_timeout: u64) -> ResultType<ConnectionTmpl<ConnClient>> {
    connect(ms_timeout, crate::POSTFIX_SERVICE).await
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(crate) async fn connect_root_service(
    ms_timeout: u64,
) -> ResultType<ConnectionTmpl<ConnClient>> {
    let connection = connect_with_path(ms_timeout, &Config::ipc_path(crate::POSTFIX_SERVICE))
        .await
        .map_err(crate::trusted_devices::authority::Unavailable)?;
    ipc_auth::verify_service_uid(connection.peer_uid())?;
    Ok(connection)
}

#[derive(Debug, Serialize, Deserialize, Clone)]
#[serde(tag = "t", content = "c")]
pub enum FS {
    ReadEmptyDirs {
        dir: String,
        include_hidden: bool,
    },
    ReadDir {
        dir: String,
        include_hidden: bool,
    },
    RemoveDir {
        path: String,
        id: i32,
        recursive: bool,
    },
    RemoveFile {
        path: String,
        id: i32,
        file_num: i32,
    },
    CreateDir {
        path: String,
        id: i32,
    },
    NewWrite {
        path: String,
        id: i32,
        file_num: i32,
        files: Vec<(String, u64)>,
        overwrite_detection: bool,
        total_size: u64,
        conn_id: i32,
    },
    CancelWrite {
        id: i32,
    },
    WriteBlock {
        id: i32,
        file_num: i32,
        data: Bytes,
        compressed: bool,
    },
    WriteDone {
        id: i32,
        file_num: i32,
    },
    WriteError {
        id: i32,
        file_num: i32,
        err: String,
    },
    WriteOffset {
        id: i32,
        file_num: i32,
        offset_blk: u32,
    },
    CheckDigest {
        id: i32,
        file_num: i32,
        file_size: u64,
        last_modified: u64,
        is_upload: bool,
        is_resume: bool,
    },
    SendConfirm(Vec<u8>),
    Rename {
        id: i32,
        path: String,
        new_name: String,
    },
    #[cfg(windows)]
    OpenWindowedRead {
        conn_id: i32,
        id: i32,
        path: String,
        include_hidden: bool,
    },
    #[cfg(windows)]
    NextReadWindow {
        conn_id: i32,
        id: i32,
        written_blocks: u64,
    },
    #[cfg(windows)]
    StopWindowedRead {
        conn_id: i32,
        id: i32,
    },
    // CM-side file reading operations (Windows only)
    // These enable Connection Manager to read files and stream them back to Connection
    ReadFile {
        path: String,
        id: i32,
        file_num: i32,
        include_hidden: bool,
        conn_id: i32,
        overwrite_detection: bool,
        /// Older local servers do not return FileBlockConsumed.
        #[serde(default)]
        pipelined: bool,
    },
    CancelRead {
        id: i32,
        conn_id: i32,
    },
    SendConfirmForRead {
        id: i32,
        file_num: i32,
        skip: bool,
        offset_blk: u32,
        conn_id: i32,
    },
    ReadAllFiles {
        path: String,
        id: i32,
        include_hidden: bool,
        conn_id: i32,
    },
}

#[cfg(target_os = "windows")]
#[derive(Debug, Serialize, Deserialize, Clone)]
#[serde(tag = "t")]
pub struct ClipboardNonFile {
    pub compress: bool,
    pub content: bytes::Bytes,
    pub content_len: usize,
    pub next_raw: bool,
    pub width: i32,
    pub height: i32,
    // message.proto: ClipboardFormat
    pub format: i32,
    pub special_name: String,
}

#[cfg(not(any(target_os = "android", target_os = "ios")))]
#[derive(Debug, Serialize, Deserialize, Clone)]
#[serde(tag = "t", content = "c")]
pub enum DataKeyboard {
    Sequence(String),
    KeyDown(enigo::Key),
    KeyUp(enigo::Key),
    KeyClick(enigo::Key),
    GetKeyState(enigo::Key),
}

#[derive(Debug, Serialize, Deserialize, Clone)]
#[serde(tag = "t", content = "c")]
pub enum DataKeyboardResponse {
    GetKeyState(bool),
    #[cfg(target_os = "linux")]
    GetKeyStateError(String),
}

#[cfg(not(any(target_os = "android", target_os = "ios")))]
#[derive(Debug, Serialize, Deserialize, Clone)]
#[serde(tag = "t", content = "c")]
pub enum DataMouse {
    MoveTo(i32, i32),
    MoveRelative(i32, i32),
    Down(enigo::MouseButton),
    Up(enigo::MouseButton),
    Click(enigo::MouseButton),
    ScrollX(i32),
    ScrollY(i32),
    Refresh,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
#[serde(tag = "t", content = "c")]
pub enum DataControl {
    Resolution {
        minx: i32,
        maxx: i32,
        miny: i32,
        maxy: i32,
    },
    BlockLocalInput,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
#[serde(tag = "t", content = "c")]
pub enum DataPortableService {
    Ping,
    Pong,
    AuthToken(String),
    AuthResult(bool),
    ConnCount(Option<usize>),
    Mouse((Vec<u8>, i32, String, u32, bool, bool)),
    Pointer((Vec<u8>, i32)),
    Key(Vec<u8>),
    RequestStart,
    WillClose,
    CmShowElevation(bool),
    ReleaseKeys(bool),
}

#[cfg(feature = "flutter")]
#[cfg(not(any(target_os = "android", target_os = "ios")))]
#[derive(Debug, Serialize, Deserialize, Clone, Copy, PartialEq, Eq)]
pub enum SwitchSidesUuidAction {
    Check,
    Consume,
}

#[cfg(target_os = "linux")]
#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct HardwareKvmConsent {
    pub target: String,
    pub request_input: bool,
    pub video_device: String,
    pub serial_device: String,
    pub capture: i32,
    pub input: i32,
}

#[cfg(all(
    feature = "transport-v1",
    any(windows, target_os = "linux", target_os = "macos")
))]
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DesktopIoProbe {
    pub(crate) version: u32,
    pub(crate) connection: i32,
    pub(crate) selected_user_session: u32,
    pub(crate) generation: u64,
    pub(crate) ceilings: u16,
    pub(crate) frame_bytes: u32,
    pub(crate) pending_bodies: u8,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
#[serde(tag = "t", content = "c")]
pub enum Data {
    Login {
        id: i32,
        is_file_transfer: bool,
        #[cfg(windows)]
        #[serde(default, skip_serializing_if = "Option::is_none")]
        probe_windowed_read: Option<bool>,
        is_view_camera: bool,
        #[cfg(target_os = "linux")]
        #[serde(default, skip_serializing_if = "Option::is_none")]
        hardware_kvm: Option<HardwareKvmConsent>,
        is_terminal: bool,
        peer_id: String,
        #[serde(default, skip_serializing_if = "String::is_empty")]
        ip: String,
        name: String,
        avatar: String,
        authorized: bool,
        port_forward: String,
        keyboard: bool,
        clipboard: bool,
        audio: bool,
        file: bool,
        file_transfer_enabled: bool,
        restart: bool,
        recording: bool,
        block_input: bool,
        privacy_mode: bool,
        #[cfg(any(windows, target_os = "linux", target_os = "macos"))]
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        managed_denials: Vec<String>,
        from_switch: bool,
    },
    #[cfg(target_os = "linux")]
    HardwareKvmStatus { capture: i32, input: i32 },
    #[cfg(all(feature = "usb-tunnel", any(windows, target_os = "linux", target_os = "macos")))]
    UsbRequest { nonce: u64, request: String },
    #[cfg(all(feature = "usb-tunnel", any(windows, target_os = "linux", target_os = "macos")))]
    UsbResponse { nonce: u64, response: String },
    #[cfg(all(feature = "usb-tunnel", any(windows, target_os = "linux", target_os = "macos")))]
    #[serde(skip)]
    UsbCmLost,
    ChatMessage {
        text: String,
    },
    SwitchPermission {
        name: String,
        enabled: bool,
    },
    SystemInfo(Option<String>),
    ClickTime(i64),
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    MouseMoveTime(i64),
    Authorize,
    Close,
    #[cfg(windows)]
    SAS,
    UserSid(Option<u32>),
    OnlineStatus(Option<(i64, bool)>),
    Config((String, Option<String>)),
    Options(Option<HashMap<String, String>>),
    #[cfg(feature = "transport-v1")]
    GetTransportV1Profile,
    #[cfg(all(
        feature = "transport-v1",
        any(windows, target_os = "linux", target_os = "macos")
    ))]
    WatchTransportV1Authority,
    #[cfg(feature = "transport-v1")]
    TransportV1Profile(Option<Box<ServiceSnapshot>>),
    #[cfg(all(
        feature = "transport-v1",
        any(windows, target_os = "linux", target_os = "macos")
    ))]
    FileIoProbe {
        version: u32,
        connection: i32,
        generation: u64,
        metadata: u32,
        block: u32,
    },
    #[cfg(all(
        feature = "transport-v1",
        any(windows, target_os = "linux", target_os = "macos")
    ))]
    DesktopIoProbe(DesktopIoProbe),
    #[cfg(any(windows, target_os = "linux", target_os = "macos"))]
    ManagedHostOption(String, Option<String>),
    NatType(Option<i32>),
    ConfirmedKey(Option<(Vec<u8>, Vec<u8>)>),
    RawMessage(Vec<u8>),
    Socks(Option<config::Socks5Server>),
    FS(FS),
    Test,
    SyncConfig(Option<Box<(Config, Config2)>>),
    #[cfg(target_os = "windows")]
    ClipboardFile(ClipboardFile),
    ClipboardFileEnabled(bool),
    #[cfg(target_os = "windows")]
    ClipboardNonFile(Option<(String, Vec<ClipboardNonFile>)>),
    PrivacyModeState((i32, PrivacyModeState, String)),
    TestRendezvousServer,
    Deployed,
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    Keyboard(DataKeyboard),
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    KeyboardResponse(DataKeyboardResponse),
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    Mouse(DataMouse),
    Control(DataControl),
    Theme(String),
    Language(String),
    Empty,
    Disconnected,
    DataPortableService(DataPortableService),
    #[cfg(feature = "flutter")]
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    SwitchSidesRequest(String),
    #[cfg(feature = "flutter")]
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    SwitchSidesUuid(String, String, SwitchSidesUuidAction, Option<bool>),
    #[cfg(feature = "flutter")]
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    SwitchSidesBack,
    UrlLink(String),
    VoiceCallIncoming,
    StartVoiceCall,
    VoiceCallResponse(bool),
    CloseVoiceCall(String),
    #[cfg(windows)]
    SyncWinCpuUsage(Option<f64>),
    FileTransferLog((String, String)),
    #[cfg(windows)]
    ControlledSessionCount(usize),
    CmErr(String),
    #[cfg(windows)]
    WindowedReadReady {
        conn_id: i32,
    },
    #[cfg(windows)]
    WindowedReadOpened {
        conn_id: i32,
        id: i32,
        result: Result<Vec<u8>, String>,
    },
    #[cfg(windows)]
    WindowedReadStopped {
        conn_id: i32,
        id: i32,
    },
    // Local notification from the connection's IPC pump after its socket closes.
    #[cfg(windows)]
    #[serde(skip)]
    WindowedReadCmLost,
    // CM-side file reading responses (Windows only)
    // These are sent from CM back to Connection when CM handles file reading
    /// Response to ReadFile: contains initial file list or error
    ReadJobInitResult {
        id: i32,
        file_num: i32,
        include_hidden: bool,
        conn_id: i32,
        /// Serialized protobuf bytes of FileDirectory, or error string
        result: Result<Vec<u8>, String>,
    },
    /// File data block read by CM.
    ///
    /// The actual data is sent separately via `send_raw()` after this message to avoid
    /// JSON encoding overhead for large binary data. This mirrors the `WriteBlock` pattern.
    ///
    /// **Protocol:**
    /// - Sender: `send(FileBlockFromCM{...})` then `send_raw(data)`
    /// - Receiver: `next()` returns `FileBlockFromCM`, then `next_raw()` returns data bytes
    ///
    /// **Note on empty data (e.g., empty files):**
    /// Empty data is supported. The IPC connection uses `BytesCodec` with `raw=false` (default),
    /// which prefixes each frame with a length header. So `send_raw(Bytes::new())` sends a
    /// 1-byte frame (length=0), and `next_raw()` correctly returns an empty `BytesMut`.
    /// See `libs/hbb_common/src/bytes_codec.rs` test `test_codec2` for verification.
    FileBlockFromCM {
        id: i32,
        file_num: i32,
        /// Data is sent separately via `send_raw()` to avoid JSON encoding overhead.
        /// This field is skipped during serialization; sender must call `send_raw()` after sending.
        /// Receiver must call `next_raw()` and populate this field manually.
        #[serde(skip)]
        data: bytes::Bytes,
        compressed: bool,
        conn_id: i32,
    },
    /// The local connection has sent or discarded one CM block.
    FileBlockConsumed,
    /// File read completed successfully
    FileReadDone {
        id: i32,
        file_num: i32,
        conn_id: i32,
    },
    /// File read failed with error
    FileReadError {
        id: i32,
        file_num: i32,
        err: String,
        conn_id: i32,
    },
    /// Digest info from CM for overwrite detection
    FileDigestFromCM {
        id: i32,
        file_num: i32,
        last_modified: u64,
        file_size: u64,
        is_resume: bool,
        conn_id: i32,
    },
    /// Response to ReadAllFiles: recursive directory listing
    AllFilesResult {
        id: i32,
        conn_id: i32,
        path: String,
        /// Serialized protobuf bytes of FileDirectory, or error string
        result: Result<Vec<u8>, String>,
    },
    CheckHwcodec,
    #[cfg(feature = "flutter")]
    VideoConnCount(Option<usize>),
    // Although the key is not necessary, it is used to avoid hardcoding the key.
    WaylandScreencastRestoreToken((String, String)),
    HwCodecConfig(Option<String>),
    TrustedDeviceManagement(Box<authority::Request>),
    TrustedDeviceResponse(Result<crate::trusted_devices::authority::Response, String>),
    ClearRememberedConnections,
    RememberedConnectionsCleared(Option<bool>),
    SecurityConfigError(String),
    #[cfg(all(target_os = "windows", feature = "flutter"))]
    PrinterData(Vec<u8>),
    InstallOption(Option<(String, String)>),
    #[cfg(all(
        feature = "flutter",
        not(any(target_os = "android", target_os = "ios"))
    ))]
    ControllingSessionCount(usize),
    #[cfg(target_os = "linux")]
    TerminalSessionCount(usize),
    #[cfg(target_os = "windows")]
    PortForwardSessionCount(Option<usize>),
    SocksWs(Option<Box<(Option<config::Socks5Server>, String)>>),
    #[cfg(any(windows, target_os = "macos", target_os = "linux"))]
    HasNoActiveConns(Option<bool>),
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    Whiteboard((String, crate::whiteboard::CustomEvent)),
    ControlPermissionsRemoteModify(Option<bool>),
    #[cfg(target_os = "windows")]
    FileTransferEnabledState(Option<bool>),
    /// CM -> server: the connection manager's WINDOW went away, which is not the same event
    /// as the operator disconnecting a peer. Linux only, and deliberately: there a session
    /// logout closes every window, and the close arrives at the CM indistinguishable from a
    /// person clicking it - measured on KDE, the CM gets no signal and logind still reports the
    /// session active. So the ambiguous case ends the session WITHOUT the no-retry reason and
    /// the peer is allowed to reconnect (landing on the greeter after a logout), while the
    /// explicit Disconnect button keeps sending `Close` and kicking for good.
    #[cfg(target_os = "linux")]
    CmWindowClosed,
    // --- DRM/KMS capture (opt-in `drm` feature) over the `_drm` service-scoped channel ---
    // All of the following are `cfg(all(linux, drm))`, so the drm-off IPC wire is byte-identical
    // to upstream. `_drm` protocol: the client sends `DrmHello`, the service `DrmDisplayList`, the
    // client replies `DrmStart{display}`, then the service streams `DrmFrame` + send_raw(BGRA) and
    // `DrmCursor` + send_raw(RGBA). A frame/cursor header is ALWAYS immediately followed by exactly
    // one `send_raw()` payload (the same header-then-raw pairing as `FileBlockFromCM`). This keeps
    // the header extensible. The zero-copy `DrmFrameDmabuf(DmabufDesc)` sibling below carries only a
    // small JSON metadata descriptor; the scanout dma-buf fd rides an SCM_RIGHTS ancillary message on
    // the same `DrmConn` send (see `DrmConn::send_msg`), so it has NO trailing `send_raw()` body.
    /// Client -> service, first on `_drm`: whether the service may wake sleeping displays before
    /// it answers. The cache warm at every `--server` start says no: no peer is waiting for it.
    #[cfg(all(target_os = "linux", feature = "drm"))]
    DrmHello { wake: bool },
    /// Client -> service: begin streaming the chosen display.
    #[cfg(all(target_os = "linux", feature = "drm"))]
    // `need_cpu` is set by an unprivileged consumer that could not open a render-node convert context
    // (drmtap_open_render failed, e.g. no /dev/dri/renderD* access). The service then streams the
    // CPU-converted `DrmFrame` path for this connection instead of a dma-buf fd the consumer cannot
    // detile, so a render-node-less seat still captures instead of losing the stream.
    // `no_packet`: a libdrmtap packet failed to convert here, so stream one descriptor instead.
    DrmStart {
        display: i32,
        need_cpu: bool,
        #[serde(default)]
        no_packet: bool,
    },
    /// Service -> client: the enumerated DRM displays (sent once, before frames).
    #[cfg(all(target_os = "linux", feature = "drm"))]
    DrmDisplayList(Vec<DrmDisplayInfo>),
    /// Service -> client: the connector topology changed mid-stream (a monitor hotplug/unplug/modeset,
    /// observed by the service's udev DRM-uevent listener). Carries the freshly-enumerated list so the
    /// consumer can swap its sticky positive availability cache off the hot path, WITHOUT re-probing
    /// `_drm` (which would trip the enumeration restart loop). Interleaved with frames on the same
    /// stream; carries no `send_raw()` body and no fd.
    #[cfg(all(target_os = "linux", feature = "drm"))]
    DrmDisplaysChanged(Vec<DrmDisplayInfo>),
    /// Service -> client: a frame header; the packed BGRA pixels follow via `send_raw()`.
    /// CPU-fallback path (no render node, or no transferable dma-buf): pixels cross the wire.
    #[cfg(all(target_os = "linux", feature = "drm"))]
    DrmFrame {
        width: u32,
        height: u32,
        /// See `DmabufDesc::plane_rotation`; absent from a producer older than this field.
        #[serde(default)]
        plane_rotation: Option<u32>,
        /// See `DmabufDesc::cursor_pos`: the cursor plane position read right after this frame,
        /// or `None` when the cursor is hidden, the read failed or the producer predates the field.
        #[serde(default)]
        cursor_pos: Option<(i32, i32)>,
    },
    /// Service -> client: a zero-copy dma-buf frame descriptor. The scanout fd is NOT a field; when
    /// `desc.has_fd` it rides an SCM_RIGHTS ancillary message on the same `DrmConn::send_msg`, and
    /// there is NO trailing `send_raw()` body. The unprivileged `--server` imports the fd and does
    /// the EGL detile/convert itself (see `DmabufDesc`).
    #[cfg(all(target_os = "linux", feature = "drm"))]
    DrmFrameDmabuf(DmabufDesc),
    /// Service -> client: a hardware-cursor header; the RGBA pixels follow via `send_raw()`.
    #[cfg(all(target_os = "linux", feature = "drm"))]
    DrmCursor {
        id: u64,
        width: u32,
        height: u32,
        hotx: i32,
        hoty: i32,
        /// Whether the hotspot came from the driver, or was inferred from the bitmap.
        ///
        /// Absent means the producer predates the field, and the default must then be TRUE, not
        /// `bool::default()`. These messages are JSON over a unix socket between two processes
        /// that are upgraded separately: an old root service can be streaming to a freshly
        /// started `--server`, and its `{"hotx": 12, "hoty": 11}` carries no provenance. Read as
        /// `false`, the new consumer would throw that hotspot away and re-infer one from the
        /// upright bitmap, moving the cursor on a rotated display for the length of the upgrade.
        /// Defaulting to true means "no provenance available, so behave as the old protocol did"
        /// -- use the point the producer sent. It is not a claim that the value was measured; a
        /// new producer that wants re-inference says `hot_measured: false` explicitly, which
        /// serializes, so new-to-new is unaffected.
        #[serde(default = "legacy_hot_measured")]
        hot_measured: bool,
    },
}

/// The default for a `hot_measured` that is not on the wire at all; see the field's docs.
#[cfg(all(target_os = "linux", feature = "drm"))]
fn legacy_hot_measured() -> bool {
    true
}

#[tokio::main(flavor = "current_thread")]
pub async fn start(postfix: &str) -> ResultType<()> {
    let incoming = new_listener(postfix).await?;
    start_with_listener(postfix, incoming).await;
    Ok(())
}

pub(crate) async fn start_with_listener(postfix: &str, mut incoming: Incoming) {
    #[cfg(all(feature = "transport-v1", any(windows, target_os = "linux", target_os = "macos")))]
    let main_lifetime = postfix.is_empty().then(|| tokio::sync::watch::channel(()));
    #[cfg(all(feature = "transport-v1", target_os = "macos"))]
    if let Some((_, lifetime)) = &main_lifetime {
        crate::transport_v1::authority::bind_desktop_main_owner(lifetime.clone());
    }
    loop {
        if let Some(result) = incoming.next().await {
            match result {
                Ok(stream) => {
                    let mut stream = Connection::new(stream);
                    let postfix = postfix.to_owned();
                    #[cfg(any(target_os = "linux", target_os = "macos"))]
                    if config::is_service_ipc_postfix(&postfix) {
                        if !authorize_service_scoped_ipc_connection(&stream, &postfix) {
                            continue;
                        }
                    }
                    #[cfg(any(target_os = "linux", target_os = "macos"))]
                    if postfix.is_empty() && !authorize_unix_main_ipc_connection(&stream) {
                        continue;
                    }
                    #[cfg(windows)]
                    if postfix.is_empty() {
                        // Windows main IPC (`postfix == ""`) is authorized here.
                        // Other security-sensitive channels use dedicated authorization paths:
                        // - `_portable_service`: portable-service listener + handshake policy
                        // - service-scoped postfixes: service-specific listener/authorization
                        if !authorize_windows_main_ipc_connection(&stream, &postfix) {
                            continue;
                        }
                    }
                    #[cfg(all(feature = "transport-v1", any(windows, target_os = "linux", target_os = "macos")))]
                    let main_lifetime = main_lifetime.as_ref().map(|(_, rx)| rx.clone());
                    tokio::spawn(async move {
                        loop {
                            match stream.next().await {
                                Err(err) => {
                                    log::trace!("ipc '{}' connection closed: {}", postfix, err);
                                    break;
                                }
                                Ok(Some(data)) => {
                                    // On Linux/macOS, the protected `_service` channel is used only for
                                    // syncing config between root service and the active user process.
                                    //
                                    // NOTE: `is_service_ipc_postfix()` also includes `_uinput_*`, but those
                                    // channels are handled by the dedicated uinput listener/protocol in
                                    // `src/server/uinput.rs` and therefore do not share this Data enum
                                    // allowlist. The SyncConfig allowlist here is intentionally scoped to the
                                    // `_service` channel only.
                                    //
                                    // Keep this explicit branch to avoid policy drift between `_service` and
                                    // uinput IPC paths while still minimizing exposed message surface here.
                                    #[cfg(any(target_os = "linux", target_os = "macos"))]
                                    if postfix == crate::POSTFIX_SERVICE {
                                        if matches!(&data, Data::SyncConfig(_)) {
                                            #[cfg(target_os = "macos")]
                                            if !ipc_auth::is_active_sync_peer(&stream) {
                                                break;
                                            }
                                            if let Err(err) = unix_credentials::verify_sync_client(&stream).await {
                                                ipc_auth::log_rejected_sync_client(err);
                                                break;
                                            }
                                            handle(data, &mut stream).await;
                                        } else {
                                            log::warn!(
                                                "Rejected non-sync data on protected _service IPC channel: postfix={}, data_kind={:?}, peer_uid={:?}",
                                                postfix,
                                                std::mem::discriminant(&data),
                                                stream.peer_uid()
                                            );
                                            // Close the connection to avoid keeping a protected channel
                                            // alive while repeatedly receiving invalid traffic.
                                            break;
                                        }
                                        continue;
                                    }
                                    #[cfg(any(windows, target_os = "linux", target_os = "macos"))]
                                    if let Data::Config((name, None)) = &data {
                                        if let Some(nonce) = name.strip_prefix(BOOTSTRAP_HOST_PREFIX) {
                                            if postfix.is_empty() && crate::is_server_running() {
                                                send_bootstrap_host(&mut stream, name, nonce).await;
                                            }
                                            break;
                                        }
                                    }
                                    #[cfg(any(windows, target_os = "linux", target_os = "macos"))]
                                    if matches!(data, Data::ClearRememberedConnections) {
                                        if !postfix.is_empty() || !crate::is_server_running() {
                                            break;
                                        }
                                        #[cfg(any(target_os = "linux", target_os = "macos"))]
                                        if ipc_auth::ensure_peer_executable_matches_current_by_pid_opt(
                                            stream.peer_pid(), "",
                                        ).is_err() {
                                            break;
                                        }
                                        let result = match crate::remembered::host::clear().await {
                                            Ok(synced) => Some(synced),
                                            Err(_) => {
                                                log::trace!("Host could not clear remembered connections");
                                                None
                                            }
                                        };
                                        allow_err!(stream.send(&Data::RememberedConnectionsCleared(result)).await);
                                        break;
                                    }
                                    #[cfg(feature = "transport-v1")]
                                    if matches!(data, Data::GetTransportV1Profile) {
                                        if postfix.is_empty() && crate::is_server_running() {
                                            send_transport_v1_profile(&mut stream).await;
                                        }
                                        break;
                                    }
                                    #[cfg(all(feature = "transport-v1", any(windows, target_os = "linux", target_os = "macos")))]
                                    if matches!(data, Data::WatchTransportV1Authority) {
                                        if let Some(lifetime) = main_lifetime {
                                            if crate::is_server_running() {
                                                transport_authority::serve(stream, lifetime).await;
                                            }
                                        }
                                        break;
                                    }
                                    handle(data, &mut stream).await;
                                }
                                Ok(None) => {
                                    // `Ok(None)` means a complete frame arrived but did not
                                    // deserialize into `Data`. Peer close/reset is returned as
                                    // `Err` by `ConnectionTmpl::next()`. Keep the historical
                                    // ignore behavior except on the protected `_service` channel.
                                    #[cfg(any(target_os = "linux", target_os = "macos"))]
                                    {
                                        if postfix == crate::POSTFIX_SERVICE {
                                            break;
                                        }
                                    }
                                }
                            }
                        }
                    });
                }
                Err(err) => {
                    log::error!("Couldn't get client: {:?}", err);
                }
            }
        }
    }
}

pub async fn new_listener(postfix: &str) -> ResultType<Incoming> {
    let path = Config::ipc_path(postfix);
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    let should_scrub_parent_entries = ensure_secure_ipc_parent_dir(&path, postfix)?;
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    let existing_listener_alive = check_pid(postfix).await;
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    if should_scrub_parent_entries_after_check_pid(
        should_scrub_parent_entries,
        existing_listener_alive,
    ) {
        scrub_secure_ipc_parent_dir(&path, postfix)?;
    }
    let mut endpoint = Endpoint::new(path.clone());
    let security_attrs = {
        #[cfg(windows)]
        {
            if postfix == "_portable_service" {
                portable_service_listener_security_attributes()
            } else if is_windows_main_or_service_ipc(postfix) {
                ipc_windows::listener_security_attributes()
            } else {
                Ok(SecurityAttributes::empty())
            }
        }
        #[cfg(not(windows))]
        {
            SecurityAttributes::allow_everyone_create()
        }
    };
    match security_attrs {
        Ok(attr) => endpoint.set_security_attributes(attr),
        Err(err) => {
            log::error!("Failed to set ipc{} security: {}", postfix, err);
            #[cfg(windows)]
            if postfix == "_portable_service" || is_windows_main_or_service_ipc(postfix) {
                // Protected endpoints must not start with default ACLs.
                return Err(err.into());
            }
        }
    };
    match endpoint.incoming() {
        Ok(incoming) => {
            if postfix == crate::POSTFIX_SERVICE {
                log::info!("Started protected ipc service server: postfix={}", postfix);
            } else {
                log::info!("Started ipc{} server at path: {}", postfix, &path);
            }
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            {
                // NOTE: On Linux/macOS, some IPC sockets are intentionally world-connectable
                // (0666) so the active (non-root) user process can connect. Authorization is
                // enforced at accept-time for these channels, and the protected `_service`
                // channel is further restricted by an explicit message allowlist (SyncConfig
                // only).
                let socket_mode = if config::is_service_ipc_postfix(postfix) {
                    0o0666
                } else {
                    0o0600
                };
                if let Err(err) =
                    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(socket_mode))
                {
                    log::error!(
                        "Failed to set permissions on ipc{} socket at path {}: {}",
                        postfix,
                        &path,
                        err
                    );
                    std::fs::remove_file(&path).ok();
                    return Err(err.into());
                }
                write_pid(postfix);
            }
            Ok(incoming)
        }
        Err(err) => {
            log::error!(
                "Failed to start ipc{} server at path {}: {}",
                postfix,
                path,
                err
            );
            Err(err.into())
        }
    }
}

pub struct CheckIfRestart {
    stop_service: String,
    rendezvous_servers: Vec<String>,
    audio_input: String,
    voice_call_input: String,
    ws: String,
    disable_udp: String,
    allow_insecure_tls_fallback: String,
    api_server: String,
}

impl CheckIfRestart {
    pub fn new() -> CheckIfRestart {
        CheckIfRestart {
            stop_service: Config::get_option("stop-service"),
            rendezvous_servers: Config::get_rendezvous_servers(),
            audio_input: Config::get_option("audio-input"),
            voice_call_input: Config::get_option("voice-call-input"),
            ws: Config::get_option(OPTION_ALLOW_WEBSOCKET),
            disable_udp: Config::get_option(keys::OPTION_DISABLE_UDP),
            allow_insecure_tls_fallback: Config::get_option(
                keys::OPTION_ALLOW_INSECURE_TLS_FALLBACK,
            ),
            api_server: Config::get_option("api-server"),
        }
    }
}
impl Drop for CheckIfRestart {
    fn drop(&mut self) {
        // If https proxy is used, we need to restart rendezvous mediator.
        // No need to check if https proxy is used, because this option does not change frequently
        // and restarting mediator is safe even https proxy is not used.
        let allow_insecure_tls_fallback_changed = self.allow_insecure_tls_fallback
            != Config::get_option(keys::OPTION_ALLOW_INSECURE_TLS_FALLBACK);
        if allow_insecure_tls_fallback_changed
            || self.stop_service != Config::get_option("stop-service")
            || self.rendezvous_servers != Config::get_rendezvous_servers()
            || self.ws != Config::get_option(OPTION_ALLOW_WEBSOCKET)
            || self.disable_udp != Config::get_option(keys::OPTION_DISABLE_UDP)
            || self.api_server != Config::get_option("api-server")
        {
            if allow_insecure_tls_fallback_changed {
                hbb_common::tls::reset_tls_cache();
            }
            RendezvousMediator::restart();
        }
        if self.audio_input != Config::get_option("audio-input") {
            crate::audio_service::restart();
        }
        if self.voice_call_input != Config::get_option("voice-call-input") {
            crate::audio_service::set_voice_call_input_device(
                Some(Config::get_option("voice-call-input")),
                true,
            )
        }
    }
}

#[cfg(feature = "transport-v1")]
async fn send_transport_v1_profile(stream: &mut Connection) {
    let snapshot = match ServiceSnapshot::read_local() {
        Ok(snapshot) => Some(Box::new(snapshot)),
        Err(error) => {
            log::trace!("Unable to read Transport V1 service settings: {error}");
            None
        }
    };
    let response = Data::TransportV1Profile(snapshot);
    if let Err(error) = timeout(1_000, stream.send(&response))
        .await
        .map_err(hbb_common::anyhow::Error::from)
        .and_then(|result| result)
    {
        log::trace!("Unable to send Transport V1 service settings: {error}");
    }
}

async fn handle(data: Data, stream: &mut Connection) {
    match data {
        Data::SystemInfo(_) => {
            let info = format!(
                "log_path: {}, config: {}, username: {}",
                Config::log_path().to_str().unwrap_or(""),
                Config::file().to_str().unwrap_or(""),
                crate::username(),
            );
            allow_err!(stream.send(&Data::SystemInfo(Some(info))).await);
        }
        Data::ClickTime(_) => {
            let t = crate::server::CLICK_TIME.load(Ordering::SeqCst);
            allow_err!(stream.send(&Data::ClickTime(t)).await);
        }
        #[cfg(not(any(target_os = "android", target_os = "ios")))]
        Data::MouseMoveTime(_) => {
            let t = crate::server::MOUSE_MOVE_TIME.load(Ordering::SeqCst);
            allow_err!(stream.send(&Data::MouseMoveTime(t)).await);
        }
        Data::Close => {
            log::info!("Receive close message");
            if EXIT_RECV_CLOSE.load(Ordering::SeqCst) {
                #[cfg(all(feature = "transport-v1", target_os = "macos"))]
                crate::transport_v1::authority::shutdown_desktop();
                #[cfg(not(any(target_os = "android", target_os = "linux")))]
                crate::server::input_service::fix_key_down_timeout_at_exit();
                // Off this task: the uinput keyboard blocks on its own runtime to send the key-ups.
                #[cfg(target_os = "linux")]
                std::thread::spawn(crate::server::input_service::fix_key_down_timeout_at_exit)
                    .join()
                    .ok();
                if is_server() {
                    let _ = privacy_mode::turn_off_privacy(0, Some(PrivacyModeState::OffByPeer));
                }
                #[cfg(any(target_os = "macos", target_os = "linux"))]
                if crate::is_main() {
                    // below part is for main windows can be reopen during rustdesk installation and installing service from UI
                    // this make new ipc server (domain socket) can be created.
                    std::fs::remove_file(&Config::ipc_path("")).ok();
                    #[cfg(target_os = "linux")]
                    {
                        hbb_common::sleep((crate::platform::SERVICE_INTERVAL * 2) as f32 / 1000.0)
                            .await;
                        // https://github.com/rustdesk/rustdesk/discussions/9254
                        crate::run_me::<&str>(vec!["--no-server"]).ok();
                    }
                    #[cfg(target_os = "macos")]
                    {
                        // our launchagent interval is 1 second
                        hbb_common::sleep(1.5).await;
                        std::process::Command::new("open")
                            .arg("-n")
                            .arg(&format!("/Applications/{}.app", crate::get_app_name()))
                            .spawn()
                            .ok();
                    }
                    // leave above open a little time
                    hbb_common::sleep(0.3).await;
                    // in case below exit failed
                    crate::platform::quit_gui();
                }
                std::process::exit(-1); // to make sure --server luauchagent process can restart because SuccessfulExit used
            }
        }
        Data::OnlineStatus(_) => {
            let x = config::get_online_state();
            let confirmed = Config::get_key_confirmed();
            allow_err!(stream.send(&Data::OnlineStatus(Some((x, confirmed)))).await);
        }
        Data::ConfirmedKey(None) => {
            let out = if Config::get_key_confirmed() {
                Some(Config::get_key_pair())
            } else {
                None
            };
            allow_err!(stream.send(&Data::ConfirmedKey(out)).await);
        }
        Data::Socks(s) => match s {
            None => {
                allow_err!(stream.send(&Data::Socks(Config::get_socks())).await);
            }
            Some(data) => {
                let _nat = CheckTestNatType::new();
                if data.proxy.is_empty() {
                    Config::set_socks(None);
                } else {
                    Config::set_socks(Some(data));
                }
                RendezvousMediator::restart();
                log::info!("socks updated");
            }
        },
        Data::SocksWs(s) => match s {
            None => {
                allow_err!(
                    stream
                        .send(&Data::SocksWs(Some(Box::new((
                            Config::get_socks(),
                            Config::get_option(OPTION_ALLOW_WEBSOCKET)
                        )))))
                        .await
                );
            }
            _ => {}
        },
        #[cfg(feature = "flutter")]
        Data::VideoConnCount(None) => {
            let n = crate::server::AUTHED_CONNS
                .lock()
                .unwrap()
                .iter()
                .filter(|x| x.conn_type == crate::server::AuthConnType::Remote)
                .count();
            allow_err!(stream.send(&Data::VideoConnCount(Some(n))).await);
        }
        Data::Config((name, value)) => match value {
            None => {
                let value;
                if name == "id" {
                    value = Some(Config::get_id());
                } else if name == "temporary-password" {
                    value = Some(password::temporary_password());
                } else if name == "permanent-password-storage-and-salt" {
                    let (storage, salt) = Config::get_local_permanent_password_storage_and_salt();
                    value = Some(storage + "\n" + &salt);
                } else if name == "permanent-password-set" {
                    value = Some(if Config::has_permanent_password() {
                        "Y".to_owned()
                    } else {
                        "N".to_owned()
                    });
                } else if name == "permanent-password-is-preset" {
                    value = Some(if Config::is_using_preset_password() {
                        "Y".to_owned()
                    } else {
                        "N".to_owned()
                    });
                } else if name == "salt" {
                    value = Some(Config::get_salt());
                } else if name == "rendezvous_server" {
                    value = Some(format!(
                        "{},{}",
                        Config::get_rendezvous_server(),
                        Config::get_rendezvous_servers().join(",")
                    ));
                } else if name == "rendezvous_servers" {
                    value = Some(Config::get_rendezvous_servers().join(","));
                } else if name == "managed-policy-sources" {
                    #[cfg(any(windows, target_os = "linux", target_os = "macos"))]
                    { value = crate::managed_policy::profile_sources(); }
                    #[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
                    { value = None; }
                } else if name == "managed-policy-host" {
                    #[cfg(any(windows, target_os = "linux", target_os = "macos"))]
                    { value = crate::managed_policy::delivery::device_password::host_info(); }
                    #[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
                    { value = None; }
                } else if name == "fingerprint" {
                    value = if Config::get_key_confirmed() {
                        Some(crate::common::pk_to_fingerprint(Config::get_key_pair().1))
                    } else {
                        None
                    };
                } else if name == "hide_cm" {
                    value = if crate::hbbs_http::sync::is_pro() || crate::common::is_custom_client()
                    {
                        Some(hbb_common::password_security::hide_cm().to_string())
                    } else {
                        None
                    };
                } else if name == "voice-call-input" {
                    value = crate::audio_service::get_voice_call_input_device();
                } else if name == "unlock-pin" {
                    value = Some(Config::get_unlock_pin());
                } else {
                    value = None;
                }
                allow_err!(stream.send(&Data::Config((name, value))).await);
            }
            Some(value) => {
                let mut updated = true;
                if name == "id" {
                    // An empty id would wipe the local id and unconfirm the key (cf. #15626).
                    if value.is_empty() {
                        log::warn!("Ignoring empty id write over IPC");
                        updated = false;
                    } else {
                        Config::set_key_confirmed(false);
                        Config::set_id(&value);
                    }
                } else if name == "temporary-password" {
                    password::update_temporary_password();
                } else if name == "permanent-password" {
                    if Config::is_disable_change_permanent_password() {
                        log::warn!("Changing permanent password is disabled");
                        updated = false;
                    } else {
                        let affected = crate::trusted_devices::config::changes_password(&value);
                        updated =
                            match crate::trusted_devices::config::update_auth(affected, move || {
                                crate::trusted_devices::config::set_password(&value)
                            })
                            .await
                            {
                                Ok(updated) => updated,
                                Err(error) => {
                                    log::error!("Password change rejected: {error}");
                                    false
                                }
                            };
                    }
                    // Explicitly ACK/NACK permanent-password writes. This allows UIs/FFI to
                    // distinguish "accepted by daemon" vs "IPC send succeeded" without
                    // reading back any secret.
                    let ack = if updated { "Y" } else { "N" }.to_owned();
                    allow_err!(stream.send(&Data::Config((name.clone(), Some(ack)))).await);
                } else if name == "salt" {
                    let affected =
                        Config::get_local_permanent_password_storage_and_salt().1 != value;
                    if let Err(error) =
                        crate::trusted_devices::config::update_auth(affected, move || {
                            crate::trusted_devices::config::set_salt(&value)
                        })
                        .await
                    {
                        allow_err!(
                            stream
                                .send(&Data::SecurityConfigError(error.to_string()))
                                .await
                        );
                        return;
                    }
                } else if name == "voice-call-input" {
                    crate::audio_service::set_voice_call_input_device(Some(value), true);
                } else if name == "unlock-pin" {
                    Config::set_unlock_pin(&value);
                } else {
                    return;
                }
                if updated {
                    log::info!("{} updated", name);
                }
            }
        },
        Data::Options(value) => match value {
            None => {
                #[cfg(any(windows, target_os = "linux", target_os = "macos"))]
                let mut v = crate::managed_policy::host::writable_options();
                #[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
                let mut v = Config::get_options();
                remove_preserved_keys(&mut v);
                allow_err!(stream.send(&Data::Options(Some(v))).await);
            }
            Some(value) => {
                let _chk = CheckIfRestart::new();
                let _nat = CheckTestNatType::new();
                if let Some(v) = value.get("privacy-mode-impl-key") {
                    crate::privacy_mode::switch(v);
                }
                #[cfg(all(target_os = "linux", feature = "drm"))]
                let drm_capture_was_on = crate::platform::linux::drm_capture_enabled();
                if let Err(error) = crate::trusted_devices::config::update_options(value).await {
                    allow_err!(
                        stream
                            .send(&Data::SecurityConfigError(error.to_string()))
                            .await
                    );
                    // Also after a rejected update: the options can be applied by then.
                    #[cfg(all(target_os = "linux", feature = "drm"))]
                    if crate::is_server() {
                        crate::platform::linux::sync_drm_capture_to_service(drm_capture_was_on)
                            .await;
                    }
                    return;
                }
                allow_err!(stream.send(&Data::Options(None)).await);
                // Not from a UI that hosts this IPC itself: its copy of the config can be older
                // than the service's, and the sync sends all of it.
                #[cfg(all(target_os = "linux", feature = "drm"))]
                if crate::is_server() {
                    crate::platform::linux::sync_drm_capture_to_service(drm_capture_was_on).await;
                }
            }
        },
        #[cfg(any(windows, target_os = "linux", target_os = "macos"))]
        Data::ManagedHostOption(key, Some(value)) => {
            let result = crate::trusted_devices::config::update(move || {
                crate::managed_policy::host::write_local(&key, value).map(|value| (key, value))
            })
            .await;
            let reply = match result {
                Ok((key, value)) => Data::ManagedHostOption(key, value),
                Err(error) => Data::SecurityConfigError(error.to_string()),
            };
            allow_err!(stream.send(&reply).await);
        }
        Data::NatType(_) => {
            let t = Config::get_nat_type();
            allow_err!(stream.send(&Data::NatType(Some(t))).await);
        }
        Data::SyncConfig(Some(configs)) => {
            let (config, config2) = *configs;
            let _chk = CheckIfRestart::new();
            if let Err(error) = crate::trusted_devices::config::update(move || {
                #[cfg(any(target_os = "linux", target_os = "macos"))]
                {
                    crate::trusted_devices::config::sync_config(config, config2)
                }
                #[cfg(not(any(target_os = "linux", target_os = "macos")))]
                {
                    crate::trusted_devices::config::set_config(config)
                        .and_then(|_| crate::trusted_devices::config::set_config2(config2))
                }
            })
            .await
            {
                allow_err!(
                    stream
                        .send(&Data::SecurityConfigError(error.to_string()))
                        .await
                );
                return;
            }
            allow_err!(stream.send(&Data::SyncConfig(None)).await);
        }
        Data::SyncConfig(None) => {
            #[cfg(any(target_os = "windows", target_os = "linux", target_os = "macos"))]
            let config2 = match crate::trusted_devices::config::update(Config2::get_for_sync).await
            {
                Ok(config2) => config2,
                Err(error) => {
                    allow_err!(
                        stream
                            .send(&Data::SecurityConfigError(error.to_string()))
                            .await
                    );
                    return;
                }
            };
            #[cfg(not(any(target_os = "windows", target_os = "linux", target_os = "macos")))]
            let config2 = Config2::get();
            let mut config2 = config2;
            remove_preserved_keys(&mut config2.options);
            allow_err!(
                stream
                    .send(&Data::SyncConfig(Some((Config::get(), config2).into())))
                    .await
            );
        }
        #[cfg(windows)]
        Data::SyncWinCpuUsage(None) => {
            allow_err!(
                stream
                    .send(&Data::SyncWinCpuUsage(
                        base::platform::windows::cpu_uage_one_minute()
                    ))
                    .await
            );
        }
        Data::TestRendezvousServer => {
            crate::test_rendezvous_server();
        }
        Data::Deployed => {
            crate::rendezvous_mediator::NEEDS_DEPLOY.store(false, Ordering::SeqCst);
            crate::rendezvous_mediator::RendezvousMediator::restart();
        }
        #[cfg(feature = "flutter")]
        #[cfg(not(any(target_os = "android", target_os = "ios")))]
        Data::SwitchSidesRequest(id) => {
            let uuid = uuid::Uuid::new_v4();
            crate::server::insert_switch_sides_uuid(id, uuid.clone());
            crate::hbbs_http::sync::register_switch_grant(uuid.to_string());
            allow_err!(
                stream
                    .send(&Data::SwitchSidesRequest(uuid.to_string()))
                    .await
            );
        }
        #[cfg(feature = "flutter")]
        #[cfg(not(any(target_os = "android", target_os = "ios")))]
        Data::SwitchSidesUuid(uuid, id, action, None) => {
            let allowed = uuid
                .parse::<uuid::Uuid>()
                .map(|uuid| match action {
                    SwitchSidesUuidAction::Check => {
                        crate::server::has_pending_switch_sides_uuid(&id, &uuid)
                    }
                    SwitchSidesUuidAction::Consume => {
                        crate::server::claim_pending_switch_sides_uuid(&id, &uuid)
                    }
                })
                .unwrap_or(false);
            allow_err!(
                stream
                    .send(&Data::SwitchSidesUuid(uuid, id, action, Some(allowed)))
                    .await
            );
        }
        #[cfg(windows)]
        Data::ControlledSessionCount(_) => {
            allow_err!(
                stream
                    .send(&Data::ControlledSessionCount(
                        crate::Connection::alive_conns().len()
                    ))
                    .await
            );
        }
        #[cfg(any(windows, target_os = "macos", target_os = "linux"))]
        Data::HasNoActiveConns(None) => {
            #[cfg(windows)]
            let idle = crate::updater::has_no_active_conns();
            #[cfg(any(target_os = "macos", target_os = "linux"))]
            let idle = crate::common::fork_update::idle_for_installation();
            allow_err!(stream.send(&Data::HasNoActiveConns(Some(idle))).await);
        }
        #[cfg(all(
            feature = "flutter",
            not(any(target_os = "android", target_os = "ios"))
        ))]
        Data::ControllingSessionCount(count) => {
            crate::updater::update_controlling_session_count(count);
        }
        #[cfg(target_os = "linux")]
        Data::TerminalSessionCount(_) => {
            let count = crate::terminal_service::get_terminal_session_count(true);
            allow_err!(stream.send(&Data::TerminalSessionCount(count)).await);
        }
        #[cfg(feature = "hwcodec")]
        #[cfg(not(any(target_os = "android", target_os = "ios")))]
        Data::CheckHwcodec => {
            scrap::hwcodec::start_check_process();
        }
        #[cfg(feature = "hwcodec")]
        #[cfg(not(any(target_os = "android", target_os = "ios")))]
        Data::HwCodecConfig(c) => {
            match c {
                None => {
                    let v = match scrap::hwcodec::HwCodecConfig::get_set_value() {
                        Some(v) => Some(serde_json::to_string(&v).unwrap_or_default()),
                        None => None,
                    };
                    allow_err!(stream.send(&Data::HwCodecConfig(v)).await);
                }
                Some(v) => {
                    // --server and portable
                    scrap::hwcodec::HwCodecConfig::set(v);
                }
            }
        }
        Data::WaylandScreencastRestoreToken((key, value)) => {
            let v = if value == "get" {
                let opt = get_local_option(key.clone());
                #[cfg(not(target_os = "linux"))]
                {
                    Some(opt)
                }
                #[cfg(target_os = "linux")]
                {
                    let v = if opt.is_empty() {
                        if scrap::wayland::pipewire::is_rdp_session_hold() {
                            "fake token".to_string()
                        } else {
                            "".to_owned()
                        }
                    } else {
                        opt
                    };
                    Some(v)
                }
            } else if value == "clear" {
                set_local_option(key.clone(), "".to_owned());
                // The session slot is held while a portal request waits for the user, and this ipc
                // listener runs on one thread: wait for the slot off it, then close what the
                // request brings back.
                #[cfg(target_os = "linux")]
                allow_err!(
                    hbb_common::tokio::task::spawn_blocking(
                        scrap::wayland::pipewire::close_session
                    )
                    .await
                );
                Some("".to_owned())
            } else {
                None
            };
            if let Some(v) = v {
                allow_err!(
                    stream
                        .send(&Data::WaylandScreencastRestoreToken((key, v)))
                        .await
                );
            }
        }
        Data::TrustedDeviceManagement(request) => {
            let result = authority::request(*request)
                .await
                .map_err(|error| error.to_string());
            allow_err!(stream.send(&Data::TrustedDeviceResponse(result)).await);
        }
        Data::InstallOption(opt) => match opt {
            Some((_k, _v)) => {
                #[cfg(target_os = "windows")]
                if let Err(e) = crate::platform::windows::update_install_option(&_k, &_v) {
                    log::error!(
                        "Failed to update install option \"{}\" to \"{}\", error: {}",
                        &_k,
                        &_v,
                        e
                    );
                }
            }
            None => {
                // `None` is usually used to get values.
                // This branch is left blank for unification and further use.
            }
        },
        #[cfg(target_os = "windows")]
        Data::PortForwardSessionCount(c) => match c {
            None => {
                let count = crate::server::AUTHED_CONNS
                    .lock()
                    .unwrap()
                    .iter()
                    .filter(|c| c.conn_type == crate::server::AuthConnType::PortForward)
                    .count();
                allow_err!(
                    stream
                        .send(&Data::PortForwardSessionCount(Some(count)))
                        .await
                );
            }
            _ => {
                // Port forward session count is only a get value.
            }
        },
        Data::ControlPermissionsRemoteModify(_) => {
            use hbb_common::rendezvous_proto::control_permissions::Permission;
            let state =
                crate::server::get_control_permission_state(Permission::remote_modify, true);
            allow_err!(
                stream
                    .send(&Data::ControlPermissionsRemoteModify(state))
                    .await
            );
        }
        #[cfg(target_os = "windows")]
        Data::FileTransferEnabledState(_) => {
            use hbb_common::rendezvous_proto::control_permissions::Permission;
            let state = crate::server::get_control_permission_state(Permission::file, false);
            let enabled = state.unwrap_or_else(|| {
                crate::server::Connection::is_permission_enabled_locally(
                    keys::OPTION_ENABLE_FILE_TRANSFER,
                )
            });
            allow_err!(
                stream
                    .send(&Data::FileTransferEnabledState(Some(enabled)))
                    .await
            );
        }
        _ => {}
    };
}

#[cfg(target_os = "windows")]
pub(crate) fn generate_one_time_ipc_token() -> ResultType<String> {
    use hbb_common::rand::{rngs::OsRng, RngCore as _};
    use std::fmt::Write as _;

    let mut random_bytes = [0u8; IPC_TOKEN_RANDOM_BYTES];
    let mut rng = OsRng;
    rng.try_fill_bytes(&mut random_bytes).map_err(|err| {
        hbb_common::anyhow::anyhow!(
            "failed to generate portable service ipc token from OsRng: {}",
            err
        )
    })?;

    let mut token = String::with_capacity(IPC_TOKEN_LEN);
    for byte in random_bytes {
        let _ = write!(token, "{:02x}", byte);
    }
    Ok(token)
}

#[cfg(target_os = "windows")]
pub(crate) fn constant_time_ipc_token_eq(expected: &str, candidate: &str) -> bool {
    if expected.len() != IPC_TOKEN_LEN || candidate.len() != IPC_TOKEN_LEN {
        return false;
    }
    expected
        .as_bytes()
        .iter()
        .zip(candidate.as_bytes().iter())
        .fold(0u8, |diff, (left, right)| diff | (*left ^ *right))
        == 0
}

#[cfg(target_os = "windows")]
pub(crate) async fn portable_service_ipc_handshake_as_client<T>(
    stream: &mut ConnectionTmpl<T>,
    token: &str,
) -> ResultType<()>
where
    T: AsyncRead + AsyncWrite + std::marker::Unpin,
{
    stream
        .send(&Data::DataPortableService(DataPortableService::AuthToken(
            token.to_owned(),
        )))
        .await?;
    match stream
        .next_timeout(PORTABLE_SERVICE_IPC_HANDSHAKE_TIMEOUT_MS)
        .await?
    {
        Some(Data::DataPortableService(DataPortableService::AuthResult(true))) => Ok(()),
        Some(Data::DataPortableService(DataPortableService::AuthResult(false))) => {
            bail!("portable service ipc handshake was rejected by server")
        }
        Some(_) | None => bail!("portable service ipc handshake returned an unexpected response"),
    }
}

#[cfg(target_os = "windows")]
pub(crate) async fn portable_service_ipc_handshake_as_server<T, F>(
    stream: &mut ConnectionTmpl<T>,
    pending_launch: bool,
    mut validate_token: F,
) -> ResultType<()>
where
    T: AsyncRead + AsyncWrite + std::marker::Unpin,
    // Token validators must use `constant_time_ipc_token_eq` or an equivalent
    // fixed-length comparison; this handshake is part of the privilege boundary.
    F: FnMut(&str) -> bool,
{
    // A launching helper opens its shared memory after verifying this pipe.
    let token_timeout_ms = if pending_launch {
        crate::portable_service::PORTABLE_SERVICE_STARTUP_TIMEOUT.as_millis() as u64
    } else {
        PORTABLE_SERVICE_IPC_HANDSHAKE_TIMEOUT_MS
    };
    let authorized = match stream.next_timeout(token_timeout_ms).await? {
        Some(Data::DataPortableService(DataPortableService::AuthToken(token))) => {
            validate_token(&token)
        }
        Some(_) | None => false,
    };
    stream
        .send(&Data::DataPortableService(DataPortableService::AuthResult(
            authorized,
        )))
        .await?;
    if !authorized {
        bail!("portable service ipc handshake failed")
    }
    Ok(())
}

#[inline]
async fn connect_with_path(ms_timeout: u64, path: &str) -> ResultType<ConnectionTmpl<ConnClient>> {
    let client = timeout(ms_timeout, Endpoint::connect(path)).await??;
    Ok(ConnectionTmpl::new(client))
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[inline]
fn select_server_uid_for_user_main_ipc(
    server_uids: &[u32],
    active_uid: Option<u32>,
    prefer_root: bool,
) -> ResultType<u32> {
    let mut server_uids = server_uids.to_vec();
    server_uids.sort_unstable();
    server_uids.dedup();

    match server_uids.as_slice() {
        [] => {
            if let Some(uid) = active_uid {
                // If no `--server` processes are found but the active user is identifiable,
                // try the active user anyway because the main process may also listen on "" IPC.
                return Ok(uid);
            } else {
                bail!("No --server process found for user main IPC")
            }
        }
        [uid] => return Ok(*uid),
        _ => {}
    }

    if prefer_root && server_uids.contains(&0) {
        return Ok(0);
    }
    if let Some(active_uid) = active_uid.filter(|uid| server_uids.contains(uid)) {
        return Ok(active_uid);
    }
    bail!("Multiple --server processes found for user main IPC");
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn running_server_uids_for_current_exe() -> ResultType<Vec<u32>> {
    let current_exe = std::env::current_exe()?;
    let current_exe_path = std::fs::canonicalize(&current_exe)?;
    let current_pid = hbb_common::sysinfo::Pid::from_u32(std::process::id());
    let mut sys = hbb_common::sysinfo::System::new();
    sys.refresh_processes();
    let mut server_uids = Vec::new();
    for process in sys.processes().values() {
        if process.pid() == current_pid {
            continue;
        }
        if process.cmd().get(1).map_or(true, |arg| arg != "--server") {
            continue;
        }
        let Ok(process_path) = std::fs::canonicalize(process.exe()) else {
            continue;
        };
        if process_path != current_exe_path {
            continue;
        }
        let Some(uid) = process.user_id().map(|uid| **uid as u32) else {
            // Root CLI management commands need a stable matching `--server` target.
            // If this key process races during enumeration, failing the command is clearer
            // than silently skipping it; `--server` is not expected to exit frequently.
            bail!("Failed to read --server process uid");
        };
        server_uids.push(uid);
    }
    Ok(server_uids)
}

/// Whether this non-root process's user has the console, so root's service syncs config with it.
#[cfg(target_os = "macos")]
pub(crate) fn is_current_user_active() -> bool {
    active_uid() == Some(unsafe { hbb_common::libc::geteuid() })
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn user_main_ipc_server_uid() -> ResultType<u32> {
    let server_uids = running_server_uids_for_current_exe()?;
    #[cfg(target_os = "linux")]
    let prefer_root = crate::platform::linux::is_login_screen_wayland();
    #[cfg(target_os = "macos")]
    let prefer_root = false;
    select_server_uid_for_user_main_ipc(&server_uids, active_uid(), prefer_root)
}

pub async fn connect(ms_timeout: u64, postfix: &str) -> ResultType<ConnectionTmpl<ConnClient>> {
    #[cfg(windows)]
    if is_windows_main_or_service_ipc(postfix) {
        return Ok(ConnectionTmpl::new(
            timeout(
                ms_timeout,
                ipc_windows::connect(&Config::ipc_path(postfix), postfix),
            )
            .await??,
        ));
    }
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    {
        if postfix == crate::POSTFIX_SERVICE {
            return connect_root_service(ms_timeout).await;
        }
        let use_user_main_ipc = USE_USER_MAIN_IPC.with(|use_user_main| use_user_main.get());
        let is_root_main_ipc =
            unsafe { hbb_common::libc::geteuid() == 0 } && postfix.is_empty() && use_user_main_ipc;
        if is_root_main_ipc {
            let uid = user_main_ipc_server_uid()?;
            return unix_credentials::verified_main(ms_timeout, uid).await;
        }
        let path = Config::ipc_path(postfix);
        return connect_with_path(ms_timeout, &path).await;
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        let path = Config::ipc_path(postfix);
        connect_with_path(ms_timeout, &path).await
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
pub async fn connect_for_uid(
    ms_timeout: u64,
    uid: u32,
    postfix: &str,
) -> ResultType<ConnectionTmpl<ConnClient>> {
    let path = Config::ipc_path_for_uid(uid, postfix);
    let conn = connect_with_path(ms_timeout, &path).await?;
    #[cfg(target_os = "macos")]
    if postfix.is_empty()
        && !authorize_user_server_process(conn.peer_uid(), conn.peer_pid(), uid)
    {
        bail!("Rejected user IPC peer for uid {}", uid);
    }
    Ok(conn)
}

#[cfg(target_os = "linux")]
#[tokio::main(flavor = "current_thread")]
pub async fn start_pa() {
    use crate::audio_service::AUDIO_DATA_SIZE_U8;

    match new_listener("_pa").await {
        Ok(mut incoming) => {
            loop {
                if let Some(result) = incoming.next().await {
                    match result {
                        Ok(stream) => {
                            let mut stream = Connection::new(stream);
                            let mut device: String = "".to_owned();
                            if let Some(Ok(Some(Data::Config((_, Some(x)))))) =
                                stream.next_timeout2(1000).await
                            {
                                device = x;
                            }
                            if !device.is_empty() {
                                device = crate::platform::linux::get_pa_source_name(&device);
                            }
                            if device.is_empty() {
                                device = crate::platform::linux::get_pa_monitor();
                            }
                            if device.is_empty() {
                                continue;
                            }
                            let spec = pulse::sample::Spec {
                                format: pulse::sample::Format::F32le,
                                channels: 2,
                                rate: crate::platform::PA_SAMPLE_RATE,
                            };
                            log::info!("pa monitor: {:?}", device);
                            // systemctl --user status pulseaudio.service
                            let mut buf: Vec<u8> = vec![0; AUDIO_DATA_SIZE_U8];
                            match psimple::Simple::new(
                                None,                             // Use the default server
                                &crate::get_app_name(),           // Our application’s name
                                pulse::stream::Direction::Record, // We want a record stream
                                Some(&device),                    // Use the default device
                                "record",                         // Description of our stream
                                &spec,                            // Our sample format
                                None,                             // Use default channel map
                                None, // Use default buffering attributes
                            ) {
                                Ok(s) => loop {
                                    // A dead pulse handle fails every read at once, so ignoring the
                                    // error left nothing pacing this loop and it burned a core.
                                    if let Err(err) = s.read(&mut buf) {
                                        log::error!("Failed to read audio data:{}", err);
                                        break;
                                    }
                                    {
                                        let out =
                                            if buf.iter().filter(|x| **x != 0).next().is_none() {
                                                vec![]
                                            } else {
                                                buf.clone()
                                            };
                                        if let Err(err) = stream.send_raw(out.into()).await {
                                            log::error!("Failed to send audio data:{}", err);
                                            break;
                                        }
                                    }
                                },
                                Err(err) => {
                                    log::error!("Could not create simple pulse: {}", err);
                                }
                            }
                        }
                        Err(err) => {
                            log::error!("Couldn't get pa client: {:?}", err);
                        }
                    }
                }
            }
        }
        Err(err) => {
            log::error!("Failed to start pa ipc server: {}", err);
        }
    }
}

pub struct ConnectionTmpl<T> {
    inner: Framed<T, BytesCodec>,
}

pub type Connection = ConnectionTmpl<Conn>;

#[cfg(all(
    feature = "transport-v1",
    any(windows, target_os = "linux", target_os = "macos")
))]
impl ConnectionTmpl<ConnClient> {
    /// Consumed at a frame boundary before the host starts the file probe.
    pub(crate) fn into_file_client(
        self,
        selected_user_session: u32,
    ) -> ResultType<(ConnClient, bytes::BytesMut)> {
        #[cfg(unix)]
        {
            if self.peer_uid() != Some(selected_user_session)
                || self.peer_pid() == Some(std::process::id())
            {
                bail!("File CM process belongs to a different user");
            }
            // The packaged macOS service and GUI are different bundle executables.
            ipc_auth::ensure_peer_executable_matches_current_by_pid_opt(
                self.peer_pid(),
                crate::POSTFIX_SERVICE,
            )?;
        }
        #[cfg(windows)]
        ipc_windows::verify_file_cm(self.inner.get_ref(), selected_user_session)?;
        self.into_file_parts()
    }
}

#[cfg(all(
    feature = "transport-v1",
    any(windows, target_os = "linux", target_os = "macos")
))]
impl ConnectionTmpl<Conn> {
    /// Called immediately after reading the complete probe on the accepted pipe.
    pub(crate) fn into_file_server(self) -> ResultType<(Conn, bytes::BytesMut)> {
        #[cfg(target_os = "linux")]
        {
            let uid = unsafe { hbb_common::libc::geteuid() };
            let Some(peer_pid) = self.peer_pid().filter(|&pid| pid > 0 && pid != std::process::id()) else {
                bail!("Missing or local file host PID");
            };
            match self.peer_uid() {
                Some(peer) if peer == uid => {
                    ipc_auth::ensure_peer_executable_matches_current_by_pid_opt(
                        Some(peer_pid),
                        crate::POSTFIX_SERVICE,
                    )?;
                }
                // SO_PEERCRED identifies root as system authority over this user's CM and keys.
                Some(0) => {}
                _ => bail!("File host process belongs to a different user"),
            }
        }
        #[cfg(target_os = "macos")]
        {
            let uid = unsafe { hbb_common::libc::geteuid() };
            if !self.peer_uid().is_some_and(|peer| peer == 0 || peer == uid)
                || self.peer_pid() == Some(std::process::id())
            {
                bail!("File host process belongs to a different user");
            }
            ipc_auth::ensure_peer_executable_matches_current_by_pid_opt(
                self.peer_pid(),
                crate::POSTFIX_SERVICE,
            )?;
        }
        #[cfg(windows)]
        ipc_windows::verify_file_host(self.inner.get_ref())?;
        self.into_file_parts()
    }
}

impl<T> ConnectionTmpl<T>
where
    T: AsyncRead + AsyncWrite + std::marker::Unpin,
{
    #[cfg(all(
        feature = "transport-v1",
        any(windows, target_os = "linux", target_os = "macos")
    ))]
    fn into_file_parts(self) -> ResultType<(T, bytes::BytesMut)> {
        let parts = self.inner.into_parts();
        if !parts.write_buf.is_empty() || parts.read_buf.capacity() > 32 * 1024 {
            bail!("CM file negotiation needs a fresh IPC frame boundary");
        }
        Ok((parts.io, parts.read_buf))
    }

    pub fn new(conn: T) -> Self {
        Self {
            inner: Framed::new(conn, BytesCodec::new()),
        }
    }

    pub async fn send(&mut self, data: &Data) -> ResultType<()> {
        let v = serde_json::to_vec(data)?;
        self.inner.send(bytes::Bytes::from(v)).await?;
        Ok(())
    }

    async fn send_config(&mut self, name: &str, value: String) -> ResultType<()> {
        self.send(&Data::Config((name.to_owned(), Some(value))))
            .await
    }

    pub(crate) async fn request_options(
        &mut self,
        ms_timeout: u64,
    ) -> ResultType<HashMap<String, String>> {
        self.send(&Data::Options(None)).await?;
        let Some(Data::Options(Some(options))) = self.next_timeout(ms_timeout).await? else {
            bail!("The host did not return its current settings");
        };
        Ok(options)
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    async fn send_after_main_listener_ready(
        &mut self,
        data: &Data,
        ms_timeout: u64,
    ) -> ResultType<()> {
        // Keep the sender verifiable until admission. On macOS its peer PID disappears on close.
        self.send(&Data::OnlineStatus(None)).await?;
        let Some(Data::OnlineStatus(Some(_))) = self.next_timeout(ms_timeout).await? else {
            bail!("Unexpected status response from main IPC listener");
        };
        self.send(data).await
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub(crate) async fn send_takeover_close(&mut self, ms_timeout: u64) -> ResultType<()> {
        self.send_after_main_listener_ready(&Data::Close, ms_timeout)
            .await
    }

    #[cfg(any(
        feature = "hwcodec",
        all(test, any(target_os = "linux", target_os = "macos"))
    ))]
    async fn send_hwcodec_config(
        &mut self,
        value: String,
        readback_timeout_ms: Option<u64>,
    ) -> ResultType<()> {
        self.send(&Data::HwCodecConfig(Some(value))).await?;
        if let Some(ms) = readback_timeout_ms {
            // The host must resolve this process's executable before it can consume the report.
            self.send(&Data::HwCodecConfig(None)).await?;
            let Some(Data::HwCodecConfig(Some(_))) = self.next_timeout(ms).await? else {
                bail!("Host did not confirm the hardware codec configuration");
            };
        }
        Ok(())
    }

    pub async fn next_timeout(&mut self, ms_timeout: u64) -> ResultType<Option<Data>> {
        Ok(timeout(ms_timeout, self.next()).await??)
    }

    pub async fn next_timeout2(&mut self, ms_timeout: u64) -> Option<ResultType<Option<Data>>> {
        if let Ok(x) = timeout(ms_timeout, self.next()).await {
            Some(x)
        } else {
            None
        }
    }

    pub async fn next(&mut self) -> ResultType<Option<Data>> {
        match self.inner.next().await {
            Some(res) => {
                let bytes = res?;
                if let Ok(s) = std::str::from_utf8(&bytes) {
                    if let Ok(data) = serde_json::from_str::<Data>(s) {
                        return Ok(Some(data));
                    }
                }
                return Ok(None);
            }
            _ => {
                bail!("reset by the peer");
            }
        }
    }

    pub async fn send_raw(&mut self, data: Bytes) -> ResultType<()> {
        self.inner.send(data).await?;
        Ok(())
    }

    pub async fn next_raw(&mut self) -> ResultType<bytes::BytesMut> {
        match self.inner.next().await {
            Some(Ok(res)) => Ok(res),
            _ => {
                bail!("reset by the peer");
            }
        }
    }
}

#[cfg(any(windows, target_os = "linux", target_os = "macos"))]
async fn send_bootstrap_host(stream: &mut Connection, name: &str, nonce: &str) {
    #[cfg(unix)]
    if stream.peer_uid() != Some(0) {
        return;
    }
    #[cfg(windows)]
    if stream.service_authorization_status_for_session(None).3 != Some(true) {
        return;
    }
    if nonce.len() != 43 {
        return;
    }
    let nonce = nonce.to_owned();
    let value = tokio::task::spawn_blocking(move || bootstrap_host_reply(&nonce)).await;
    let value = match value {
        Ok(Ok(value)) => Some(value),
        _ => {
            log::trace!("Automatic enrollment host proof unavailable");
            None
        }
    };
    allow_err!(stream.send(&Data::Config((name.to_owned(), value))).await);
}

#[tokio::main(flavor = "current_thread")]
pub async fn get_config(name: &str) -> ResultType<Option<String>> {
    get_config_async(name, 1_000).await
}

async fn get_config_async(name: &str, ms_timeout: u64) -> ResultType<Option<String>> {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    let managed_profile = matches!(name, "managed-policy-sources" | "managed-policy-host")
        || name.starts_with(BOOTSTRAP_HOST_PREFIX);
    #[cfg(target_os = "macos")]
    let mut c = if managed_profile && USE_USER_MAIN_IPC.with(|scope| scope.get()) {
        // The bundled LaunchDaemon is named "service". Authenticate the installed
        // desktop executable instead of requiring it to match the daemon binary.
        let Some(uid) = active_uid().filter(|uid| *uid != 0) else {
            bail!("No active desktop user");
        };
        connect_for_uid(ms_timeout, uid, "").await?
    } else {
        connect(ms_timeout, "").await?
    };
    #[cfg(not(target_os = "macos"))]
    let mut c = connect(ms_timeout, "").await?;
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    if managed_profile {
        let uid = active_uid().filter(|uid| *uid != 0);
        if uid.is_none() || c.peer_uid() != uid {
            bail!("No authenticated active user profile");
        }
        #[cfg(target_os = "macos")]
        if !authorize_user_server_process(c.peer_uid(), c.peer_pid(), uid.unwrap_or_default()) {
            bail!("Unverified desktop profile process");
        }
        #[cfg(target_os = "linux")]
        ipc_auth::ensure_peer_executable_matches_current_by_pid_opt(c.peer_pid(), "")?;
    }
    c.send(&Data::Config((name.to_owned(), None))).await?;
    if let Some(Data::Config((name2, value))) = c.next_timeout(ms_timeout).await? {
        if name == name2 {
            return Ok(value);
        }
    }
    return Ok(None);
}

pub async fn set_config_async(name: &str, value: String) -> ResultType<()> {
    set_data_async(&Data::Config((name.to_owned(), Some(value)))).await
}

#[tokio::main(flavor = "current_thread")]
pub async fn set_data(data: &Data) -> ResultType<()> {
    set_data_async(data).await
}

async fn set_data_async(data: &Data) -> ResultType<()> {
    const TIMEOUT_MS: u64 = 1_000;
    let mut c = connect(TIMEOUT_MS, "").await?;
    #[cfg(target_os = "macos")]
    if unsafe { hbb_common::libc::geteuid() } != 0 && crate::platform::is_installed() {
        return c.send_after_main_listener_ready(data, TIMEOUT_MS).await;
    }
    c.send(data).await
}

#[tokio::main(flavor = "current_thread")]
pub async fn set_config(name: &str, value: String) -> ResultType<()> {
    set_config_async(name, value).await
}

pub fn update_temporary_password() -> ResultType<()> {
    set_config("temporary-password", "".to_owned())
}

fn apply_permanent_password_storage_and_salt_payload(payload: Option<&str>) -> ResultType<()> {
    let Some(payload) = payload else {
        return Ok(());
    };
    let Some((storage, salt)) = payload.split_once('\n') else {
        bail!("Invalid permanent-password-storage-and-salt payload");
    };

    crate::trusted_devices::config::password_change(|| {
        Config::set_permanent_password_storage_for_sync(storage, salt)
    })?;
    Ok(())
}

pub fn sync_permanent_password_storage_from_daemon() -> ResultType<()> {
    let v = get_config("permanent-password-storage-and-salt")?;
    apply_permanent_password_storage_and_salt_payload(v.as_deref())
}

#[cfg(not(target_os = "windows"))]
async fn sync_permanent_password_storage_from_daemon_async() -> ResultType<()> {
    let ms_timeout = 1_000;
    let v = get_config_async("permanent-password-storage-and-salt", ms_timeout).await?;
    apply_permanent_password_storage_and_salt_payload(v.as_deref())
}

pub fn is_permanent_password_set() -> bool {
    match get_config("permanent-password-set") {
        Ok(Some(v)) => {
            let v = v.trim();
            return v == "Y";
        }
        Ok(None) => {
            // No response/value (timeout).
        }
        Err(_) => {
            // Connection error.
        }
    }
    log::warn!("Failed to query permanent password state from daemon");
    false
}

pub fn is_permanent_password_preset() -> bool {
    if let Ok(Some(v)) = get_config("permanent-password-is-preset") {
        let v = v.trim();
        return v == "Y";
    }
    false
}

pub fn get_fingerprint() -> String {
    get_config("fingerprint")
        .unwrap_or_default()
        .unwrap_or_default()
}

pub fn set_permanent_password(v: String) -> ResultType<()> {
    if Config::is_disable_change_permanent_password() {
        bail!("Changing permanent password is disabled");
    }
    if set_permanent_password_with_ack(v)? {
        Ok(())
    } else {
        bail!("Changing permanent password was rejected by daemon");
    }
}

#[tokio::main(flavor = "current_thread")]
pub async fn set_permanent_password_with_ack(v: String) -> ResultType<bool> {
    set_permanent_password_with_ack_async(v).await
}

async fn set_permanent_password_with_ack_async(v: String) -> ResultType<bool> {
    // The daemon ACK/NACK is expected quickly since it applies the config in-process.
    let ms_timeout = 1_000;
    let mut c = connect(ms_timeout, "").await?;
    c.send_config("permanent-password", v).await?;
    if let Some(Data::Config((name2, Some(v)))) = c.next_timeout(ms_timeout).await? {
        if name2 == "permanent-password" {
            let v = v.trim();
            let ok = v == "Y";
            if ok {
                #[cfg(target_os = "windows")]
                sync_security_config_from_server(&mut c).await?;
                // Ensure the hashed permanent password storage is written to the user config file.
                // This sync must not affect the daemon ACK outcome.
                #[cfg(not(target_os = "windows"))]
                if let Err(err) = sync_permanent_password_storage_from_daemon_async().await {
                    log::warn!("Failed to sync permanent password storage from daemon: {err}");
                }
            }
            return Ok(ok);
        }
    }
    Ok(false)
}

#[cfg(feature = "flutter")]
#[cfg(not(any(target_os = "android", target_os = "ios")))]
pub fn set_unlock_pin(v: String, translate: bool) -> ResultType<()> {
    let v = v.trim().to_owned();
    let min_len = 4;
    let max_len = crate::ui_interface::max_encrypt_len();
    let len = v.chars().count();
    if !v.is_empty() {
        if len < min_len {
            let err = if translate {
                crate::lang::translate(
                    "Requires at least {".to_string() + &format!("{min_len}") + "} characters",
                )
            } else {
                // Sometimes, translated can't show normally in command line
                format!("Requires at least {} characters", min_len)
            };
            bail!(err);
        }
        if len > max_len {
            bail!("No more than {max_len} characters");
        }
    }
    Config::set_unlock_pin(&v);
    set_config("unlock-pin", v)
}

#[cfg(feature = "flutter")]
#[cfg(not(any(target_os = "android", target_os = "ios")))]
pub fn get_unlock_pin() -> String {
    if let Ok(Some(v)) = get_config("unlock-pin") {
        Config::set_unlock_pin(&v);
        v
    } else {
        Config::get_unlock_pin()
    }
}

#[cfg(all(
    feature = "flutter",
    any(windows, target_os = "linux", target_os = "macos")
))]
pub(crate) async fn clear_remembered_connections() -> ResultType<bool> {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    let mut connection =
        unix_credentials::verified_main(1000, unsafe { hbb_common::libc::geteuid() }).await?;
    #[cfg(windows)]
    let mut connection = connect(1000, "").await?;
    connection.send(&Data::ClearRememberedConnections).await?;
    match connection.next_timeout(15_000).await? {
        Some(Data::RememberedConnectionsCleared(Some(synced))) => Ok(synced),
        _ => bail!("Host did not confirm clearing remembered connections"),
    }
}

#[cfg(feature = "flutter")]
#[cfg(not(any(target_os = "android", target_os = "ios")))]
pub async fn trusted_devices(request: authority::Request) -> ResultType<String> {
    const TIMEOUT_MS: u64 = 1000;
    let list = matches!(request, authority::Request::List);
    let mut connection = connect(TIMEOUT_MS, "").await?;
    connection
        .send(&Data::TrustedDeviceManagement(Box::new(request)))
        .await?;
    let response = match connection.next_timeout(TIMEOUT_MS).await? {
        Some(Data::TrustedDeviceResponse(result)) => {
            match result.map_err(|error| hbb_common::anyhow::anyhow!(error))? {
                authority::Response::Devices(devices) if list => devices,
                authority::Response::Done if !list => String::new(),
                _ => bail!("Invalid trusted-device management response"),
            }
        }
        _ => bail!("The host did not confirm the trusted-device operation"),
    };
    #[cfg(target_os = "windows")]
    if !list {
        sync_security_config_from_server(&mut connection).await?;
    }
    Ok(response)
}

#[cfg(target_os = "windows")]
async fn sync_security_config_from_server(
    connection: &mut ConnectionTmpl<ConnClient>,
) -> ResultType<()> {
    use hbb_common::anyhow::Context;

    const TIMEOUT_MS: u64 = 1000;
    // MSI removal can reactivate this user copy without running our uninstall hooks.
    async {
        connection.send(&Data::SyncConfig(None)).await?;
        match connection.next_timeout(TIMEOUT_MS).await? {
            Some(Data::SyncConfig(Some(configs))) => {
                let (config, config2) = *configs;
                crate::trusted_devices::config::update(move || {
                    crate::trusted_devices::config::sync_config(config, config2)
                })
                .await
            }
            Some(Data::SecurityConfigError(error)) => bail!(error),
            _ => bail!("The host did not provide its current configuration"),
        }
    }
    .await
    .context("Host security update succeeded, but updating the local configuration failed")
}

pub fn get_id() -> String {
    // An empty id may come from a process that took over the main IPC with a
    // config scope that has no id yet (e.g. a user GUI that became the server
    // while the installed service was restarting). Treat it as no answer,
    // otherwise the empty id is adopted below and wipes the local one.
    if let Ok(Some(v)) = get_config("id") {
        if !v.is_empty() {
            // update salt also, so that next time reinstallation not causing first-time auto-login failure
            if let Ok(Some(v2)) = get_config("salt") {
                Config::set_salt(&v2);
            }
            if v != Config::get_id() {
                Config::set_key_confirmed(false);
                Config::set_id(&v);
            }
            return v;
        }
    }
    Config::get_id()
}

pub async fn get_rendezvous_server(ms_timeout: u64) -> (String, Vec<String>) {
    if let Ok(Some(v)) = get_config_async("rendezvous_server", ms_timeout).await {
        let mut urls = v.split(",");
        let a = urls.next().unwrap_or_default().to_owned();
        let b: Vec<String> = urls.map(|x| x.to_owned()).collect();
        (a, b)
    } else {
        (
            Config::get_rendezvous_server(),
            Config::get_rendezvous_servers(),
        )
    }
}

fn remove_preserved_keys(options: &mut HashMap<String, String>) {
    for &key in keys::IPC_PRESERVED_KEYS {
        options.remove(key);
    }
}

fn cache_ipc_options(options: HashMap<String, String>) -> ResultType<()> {
    let preserved = if crate::trusted_devices::config::uses_windows_host_profile() {
        keys::IPC_PRESERVED_KEYS
    } else {
        &[]
    };
    crate::trusted_devices::config::replace_options(options, preserved)
}

async fn get_options_(ms_timeout: u64) -> ResultType<HashMap<String, String>> {
    let mut c = connect(ms_timeout, "").await?;
    let value = c.request_options(ms_timeout).await?;
    allow_err!(cache_ipc_options(value.clone()));
    Ok(value)
}

pub async fn get_options_async() -> HashMap<String, String> {
    get_options_(1000).await.unwrap_or(Config::get_options())
}

#[tokio::main(flavor = "current_thread")]
pub(crate) async fn try_get_options() -> ResultType<HashMap<String, String>> {
    get_options_(1000).await
}

pub fn get_options() -> HashMap<String, String> {
    try_get_options().unwrap_or_else(|_| Config::get_options())
}

pub async fn get_option_async(key: &str) -> String {
    if let Some(v) = get_options_async().await.get(key) {
        v.clone()
    } else {
        "".to_owned()
    }
}

pub fn set_option(key: &str, value: &str) {
    #[cfg(any(windows, target_os = "linux", target_os = "macos"))]
    if key == keys::OPTION_ALLOW_AUTO_RECORD_INCOMING
        && crate::managed_policy::host::manages_edits(key)
    {
        allow_err!(set_incoming_recording_option(value.to_owned()));
        return;
    }
    #[cfg(any(windows, target_os = "linux", target_os = "macos"))]
    if let Some(result) = crate::ui_interface::set_backend_option(key, value) {
        allow_err!(result);
        return;
    }
    #[cfg(any(windows, target_os = "linux", target_os = "macos"))]
    if crate::managed_policy::host::manages_edits(key) {
        allow_err!(set_managed_host_option(key, value.to_owned()));
        return;
    }
    let mut options = get_options();
    if value.is_empty() {
        options.remove(key);
    } else {
        options.insert(key.to_owned(), value.to_owned());
    }
    allow_err!(set_options(options));
}

#[cfg(any(windows, target_os = "linux", target_os = "macos"))]
#[tokio::main(flavor = "current_thread")]
pub(crate) async fn set_managed_host_option(key: &str, value: String) -> ResultType<Option<String>> {
    let mut c = connect(1000, "").await?;
    c.send(&Data::ManagedHostOption(key.to_owned(), Some(value))).await?;
    match c.next_timeout(1000).await? {
        Some(Data::ManagedHostOption(reply_key, saved)) if reply_key == key => Ok(saved),
        Some(Data::SecurityConfigError(error)) => bail!(error),
        _ => bail!("The host did not confirm the setting update"),
    }
}

#[cfg(any(windows, target_os = "linux", target_os = "macos"))]
#[tokio::main(flavor = "current_thread")]
pub(crate) async fn set_backend_host_option(
    key: &str,
    value: String,
) -> ResultType<crate::managed_policy::backend::HostWrite> {
    use crate::managed_policy::backend::HostWrite;

    let Ok(mut c) = connect(1000, "").await else {
        return Ok(HostWrite::Unavailable);
    };
    c.send(&Data::ManagedHostOption(key.to_owned(), Some(value))).await?;
    match c.next_timeout(1000).await? {
        Some(Data::ManagedHostOption(reply_key, saved)) if reply_key == key => {
            Ok(HostWrite::Saved(saved))
        }
        Some(Data::SecurityConfigError(error)) => bail!(error),
        _ => bail!("The host did not confirm the setting update"),
    }
}

#[cfg(any(windows, target_os = "linux", target_os = "macos"))]
pub(crate) fn set_incoming_recording_option(value: String) -> ResultType<()> {
    let key = keys::OPTION_ALLOW_AUTO_RECORD_INCOMING;
    finish_incoming_recording_write(
        set_backend_host_option(key, value.clone()),
        owns_incoming_recording_profile,
        || {
            let raw = crate::managed_policy::host::write_local(key, value)?;
            crate::ui_interface::cache_incoming_recording_option(raw);
            Ok(())
        },
        |raw| {
            // A remote acknowledgement describes the host profile, which can differ from ours.
            let refreshed = Config::reload_explicit_option(key);
            crate::ui_interface::cache_incoming_recording_option(raw);
            refreshed.map_err(|error| {
                hbb_common::anyhow::anyhow!(
                    "The host saved incoming recording, but the local setting could not be refreshed: {error}"
                )
            })
        },
    )
}

#[cfg(any(windows, target_os = "linux", target_os = "macos"))]
fn finish_incoming_recording_write(
    reply: ResultType<crate::managed_policy::backend::HostWrite>,
    owns_profile: impl FnOnce() -> bool,
    write_local: impl FnOnce() -> ResultType<()>,
    acknowledge: impl FnOnce(Option<String>) -> ResultType<()>,
) -> ResultType<()> {
    use crate::managed_policy::backend::HostWrite;

    match reply? {
        HostWrite::Saved(raw) => acknowledge(raw),
        HostWrite::Unavailable if owns_profile() => write_local(),
        HostWrite::Unavailable => bail!("The host is unavailable. Start the host and try again."),
    }
}

#[cfg(windows)]
fn owns_incoming_recording_profile() -> bool {
    crate::trusted_devices::config::uses_windows_host_profile()
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn owns_incoming_recording_profile() -> bool {
    let uid = unsafe { hbb_common::libc::geteuid() };
    if uid == 0
        && USE_USER_MAIN_IPC.with(Cell::get)
        && !user_main_ipc_server_uid().is_ok_and(|target| target == uid)
    {
        return false;
    }
    // The local running bit can be set before main IPC binds.
    if !running_server_uids_for_current_exe().is_ok_and(|uids| uids.is_empty()) {
        return false;
    }
    if crate::common::is_server_running() {
        return true;
    }

    #[cfg(target_os = "linux")]
    let active = crate::platform::linux::get_active_userid_fresh()
        .trim()
        .parse()
        .ok();
    #[cfg(target_os = "macos")]
    let active = active_uid();
    active == Some(uid)
        && default_incoming_recording_profile(uid)
            .is_some_and(|path| path.is_absolute() && Config2::file() == path)
}

#[cfg(target_os = "linux")]
fn default_incoming_recording_profile(uid: u32) -> Option<std::path::PathBuf> {
    use hbb_common::users::{get_user_by_uid, os::unix::UserExt};

    Some(
        get_user_by_uid(uid)?
            .home_dir()
            .join(".config/tcdesk/TcDesk2.toml"),
    )
}

#[cfg(target_os = "macos")]
fn default_incoming_recording_profile(uid: u32) -> Option<std::path::PathBuf> {
    use hbb_common::libc;
    use std::{
        ffi::{CStr, OsStr},
        mem::MaybeUninit,
        os::unix::ffi::OsStrExt,
        path::Path,
        ptr,
    };

    let mut passwd = MaybeUninit::<libc::passwd>::uninit();
    let mut buf = [0; 16 * 1024];
    let mut entry = ptr::null_mut();
    let result = unsafe {
        libc::getpwuid_r(
            uid,
            passwd.as_mut_ptr(),
            buf.as_mut_ptr(),
            buf.len(),
            &mut entry,
        )
    };
    if result != 0 || entry.is_null() {
        return None;
    }
    let home = unsafe { (*entry).pw_dir };
    if home.is_null() {
        return None;
    }
    let home = unsafe { CStr::from_ptr(home) };
    Some(
        Path::new(OsStr::from_bytes(home.to_bytes()))
            .join("Library/Preferences")
            .join(crate::get_full_name())
            .join("TcDesk2.toml"),
    )
}

#[tokio::main(flavor = "current_thread")]
pub async fn set_options(mut value: HashMap<String, String>) -> ResultType<()> {
    remove_preserved_keys(&mut value);
    let _nat = CheckTestNatType::new();
    let affected = crate::trusted_devices::config::changes_authentication(&value);
    let connection = connect(1000, "").await;
    if affected && connection.is_err() {
        bail!("The host is unavailable; authentication settings were not changed");
    }
    if let Ok(mut c) = connection {
        c.send(&Data::Options(Some(value.clone()))).await?;
        // do not put below before connect, because we need to check should_exit
        match c.next_timeout(1000).await {
            #[cfg(target_os = "windows")]
            Ok(Some(Data::Options(None))) if affected => {
                sync_security_config_from_server(&mut c).await?;
            }
            Ok(Some(Data::Options(None))) => {}
            Ok(Some(Data::SecurityConfigError(error))) => bail!(error),
            Err(error) if affected => return Err(error),
            _ if affected => bail!("The host did not confirm the configuration update"),
            _ => {}
        }
        cache_ipc_options(value)?;
    } else {
        crate::trusted_devices::config::replace_options(value, keys::IPC_PRESERVED_KEYS)?;
    }
    Ok(())
}

/// For the CLI, a process that just loaded the config. With no `--server` up to apply the change,
/// as right after an install, nothing else tells the service.
#[cfg(all(target_os = "linux", feature = "drm"))]
#[tokio::main(flavor = "current_thread")]
pub async fn sync_drm_capture_to_service_blocking(was_on: bool) {
    crate::platform::linux::sync_drm_capture_to_service(was_on).await
}

#[inline]
async fn get_nat_type_(ms_timeout: u64) -> ResultType<i32> {
    let mut c = connect(ms_timeout, "").await?;
    c.send(&Data::NatType(None)).await?;
    if let Some(Data::NatType(Some(value))) = c.next_timeout(ms_timeout).await? {
        Config::set_nat_type(value);
        Ok(value)
    } else {
        Ok(Config::get_nat_type())
    }
}

pub async fn get_nat_type(ms_timeout: u64) -> i32 {
    get_nat_type_(ms_timeout)
        .await
        .unwrap_or(Config::get_nat_type())
}

pub async fn get_rendezvous_servers(ms_timeout: u64) -> Vec<String> {
    if let Ok(Some(v)) = get_config_async("rendezvous_servers", ms_timeout).await {
        return v.split(',').map(|x| x.to_owned()).collect();
    }
    return Config::get_rendezvous_servers();
}

#[inline]
async fn get_socks_(ms_timeout: u64) -> ResultType<Option<config::Socks5Server>> {
    let mut c = connect(ms_timeout, "").await?;
    c.send(&Data::Socks(None)).await?;
    if let Some(Data::Socks(value)) = c.next_timeout(ms_timeout).await? {
        Config::set_socks(value.clone());
        Ok(value)
    } else {
        Ok(Config::get_socks())
    }
}

pub async fn get_socks_async(ms_timeout: u64) -> Option<config::Socks5Server> {
    get_socks_(ms_timeout).await.unwrap_or(Config::get_socks())
}

#[tokio::main(flavor = "current_thread")]
pub async fn get_socks() -> Option<config::Socks5Server> {
    get_socks_async(1_000).await
}

#[tokio::main(flavor = "current_thread")]
pub async fn set_socks(value: config::Socks5Server) -> ResultType<()> {
    let _nat = CheckTestNatType::new();
    Config::set_socks(if value.proxy.is_empty() {
        None
    } else {
        Some(value.clone())
    });
    set_data_async(&Data::Socks(Some(value))).await
}

async fn get_socks_ws_(ms_timeout: u64) -> ResultType<(Option<config::Socks5Server>, String)> {
    let mut c = connect(ms_timeout, "").await?;
    c.send(&Data::SocksWs(None)).await?;
    if let Some(Data::SocksWs(Some(value))) = c.next_timeout(ms_timeout).await? {
        Config::set_socks(value.0.clone());
        Config::set_option(OPTION_ALLOW_WEBSOCKET.to_string(), value.1.clone());
        Ok(*value)
    } else {
        Ok((
            Config::get_socks(),
            Config::get_option(OPTION_ALLOW_WEBSOCKET),
        ))
    }
}

#[tokio::main(flavor = "current_thread")]
pub async fn get_socks_ws() -> (Option<config::Socks5Server>, String) {
    get_socks_ws_(1_000).await.unwrap_or((
        Config::get_socks(),
        Config::get_option(OPTION_ALLOW_WEBSOCKET),
    ))
}

pub fn get_proxy_status() -> bool {
    Config::get_socks().is_some()
}

#[cfg(all(feature = "transport-v1", not(target_os = "android")))]
pub(crate) async fn get_transport_v1_snapshot() -> ResultType<Option<ServiceSnapshot>> {
    use crate::transport_v1::config::MAX_IPC_REPLY_BYTES;

    const TIMEOUT_MS: u64 = 1_000;
    timeout(TIMEOUT_MS, async {
        #[cfg(windows)]
        let mut connection = {
            let Some(client) =
                ipc_windows::connect_transport_v1_if_present(&Config::ipc_path("")).await?
            else {
                return Ok(None);
            };
            ConnectionTmpl::new(client)
        };
        #[cfg(not(windows))]
        let mut connection = match connect(TIMEOUT_MS, "").await {
            Ok(connection) => connection,
            Err(error) => {
                #[cfg(any(target_os = "linux", target_os = "macos"))]
                if !USE_USER_MAIN_IPC.with(|scope| scope.get())
                    && error
                        .downcast_ref::<std::io::Error>()
                        .is_some_and(|error| error.kind() == std::io::ErrorKind::NotFound)
                {
                    return Ok(None);
                }
                return Err(error);
            }
        };
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        {
            let uid = unsafe { hbb_common::libc::geteuid() };
            let user_main = USE_USER_MAIN_IPC.with(|scope| scope.get());
            let expected_uid = if uid == 0 && user_main {
                user_main_ipc_server_uid()?
            } else {
                uid
            };
            if connection.peer_uid() != Some(expected_uid) {
                bail!("Unverified Transport V1 settings process");
            }
            ipc_auth::ensure_peer_executable_matches_current_by_pid_opt(connection.peer_pid(), "")?;
        }
        connection
            .inner
            .codec_mut()
            .set_max_packet_length(MAX_IPC_REPLY_BYTES);
        connection.send(&Data::GetTransportV1Profile).await?;
        match connection.next().await? {
            Some(Data::TransportV1Profile(Some(snapshot))) => Ok(Some(*snapshot)),
            Some(Data::TransportV1Profile(None)) => bail!("Invalid Transport V1 service settings"),
            _ => bail!("Transport V1 service settings are unavailable"),
        }
    })
    .await?
}

#[tokio::main(flavor = "current_thread")]
pub async fn test_rendezvous_server() -> ResultType<()> {
    set_data_async(&Data::TestRendezvousServer).await
}

#[tokio::main(flavor = "current_thread")]
pub async fn notify_deployed() -> ResultType<()> {
    set_data_async(&Data::Deployed).await
}

#[tokio::main(flavor = "current_thread")]
pub async fn send_url_scheme(url: String) -> ResultType<()> {
    connect(1_000, "_url")
        .await?
        .send(&Data::UrlLink(url))
        .await?;
    Ok(())
}

// Emit `close` events to ipc.
pub fn close_all_instances() -> ResultType<bool> {
    match crate::ipc::send_url_scheme(IPC_ACTION_CLOSE.to_owned()) {
        Ok(_) => Ok(true),
        Err(err) => Err(err),
    }
}

#[cfg(windows)]
#[tokio::main(flavor = "current_thread")]
pub async fn connect_to_user_session(usid: Option<u32>) -> ResultType<()> {
    let mut stream = crate::ipc::connect_service(1000).await?;
    timeout(1000, stream.send(&crate::ipc::Data::UserSid(usid))).await??;
    Ok(())
}

#[tokio::main(flavor = "current_thread")]
pub async fn notify_server_to_check_hwcodec() -> ResultType<()> {
    set_data_async(&Data::CheckHwcodec).await
}

#[cfg(target_os = "windows")]
pub async fn get_port_forward_session_count(ms_timeout: u64) -> ResultType<usize> {
    let mut c = connect(ms_timeout, "").await?;
    c.send(&Data::PortForwardSessionCount(None)).await?;
    if let Some(Data::PortForwardSessionCount(Some(count))) = c.next_timeout(ms_timeout).await? {
        return Ok(count);
    }
    bail!("Failed to get port forward session count");
}

#[cfg(feature = "hwcodec")]
#[cfg(not(any(target_os = "android", target_os = "ios")))]
#[tokio::main(flavor = "current_thread")]
pub async fn get_hwcodec_config_from_server() -> ResultType<()> {
    if !scrap::codec::enable_hwcodec_option() || scrap::hwcodec::HwCodecConfig::already_set() {
        return Ok(());
    }
    let mut c = connect(50, "").await?;
    c.send(&Data::HwCodecConfig(None)).await?;
    if let Some(Data::HwCodecConfig(v)) = c.next_timeout(50).await? {
        match v {
            Some(v) => {
                scrap::hwcodec::HwCodecConfig::set(v);
                return Ok(());
            }
            None => {
                bail!("hwcodec config is none");
            }
        }
    }
    bail!("failed to get hwcodec config");
}

#[cfg(feature = "hwcodec")]
#[cfg(not(any(target_os = "android", target_os = "ios")))]
pub fn client_get_hwcodec_config_thread(wait_sec: u64) {
    static ONCE: std::sync::Once = std::sync::Once::new();
    if !crate::platform::is_installed()
        || !scrap::codec::enable_hwcodec_option()
        || scrap::hwcodec::HwCodecConfig::already_set()
    {
        return;
    }
    ONCE.call_once(move || {
        std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_secs(1));
            let mut intervals: Vec<u64> = vec![wait_sec, 3, 3, 6, 9];
            for i in intervals.drain(..) {
                if i > 0 {
                    std::thread::sleep(std::time::Duration::from_secs(i));
                }
                if get_hwcodec_config_from_server().is_ok() {
                    break;
                }
            }
        });
    });
}

#[cfg(feature = "hwcodec")]
#[tokio::main(flavor = "current_thread")]
pub async fn hwcodec_process() {
    if scrap::codec::backend_option(keys::OPTION_ENABLE_HWCODEC) == Some(false) {
        return;
    }
    const IPC_TIMEOUT_MS: u64 = 1_000;
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    let readback_timeout_ms = crate::platform::is_installed().then_some(IPC_TIMEOUT_MS);
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    let readback_timeout_ms = None;
    let s = scrap::hwcodec::check_available_hwcodec();
    for _ in 0..5 {
        match crate::ipc::connect(IPC_TIMEOUT_MS, "").await {
            Ok(mut conn) => {
                match conn
                    .send_hwcodec_config(s.clone(), readback_timeout_ms)
                    .await
                {
                    Ok(()) => {
                        log::info!("send ok");
                        break;
                    }
                    Err(e) => {
                        log::error!("send failed: {e:?}");
                    }
                }
            }
            Err(e) => {
                log::error!("connect failed: {e:?}");
            }
        }
        std::thread::sleep(std::time::Duration::from_secs(1));
    }
}

#[tokio::main(flavor = "current_thread")]
pub async fn get_wayland_screencast_restore_token(key: String) -> ResultType<String> {
    let v = handle_wayland_screencast_restore_token(key, "get".to_owned()).await?;
    Ok(v.unwrap_or_default())
}

#[tokio::main(flavor = "current_thread")]
pub async fn clear_wayland_screencast_restore_token(key: String) -> ResultType<bool> {
    if let Some(v) = handle_wayland_screencast_restore_token(key, "clear".to_owned()).await? {
        return Ok(v.is_empty());
    }
    return Ok(false);
}

#[cfg(all(
    feature = "flutter",
    not(any(target_os = "android", target_os = "ios"))
))]
#[tokio::main(flavor = "current_thread")]
pub async fn update_controlling_session_count(count: usize) -> ResultType<()> {
    set_data_async(&Data::ControllingSessionCount(count)).await
}

#[cfg(target_os = "linux")]
#[tokio::main(flavor = "current_thread")]
pub async fn get_terminal_session_count() -> ResultType<usize> {
    let timeout_ms = 1_000;
    let effective_uid = unsafe { hbb_common::libc::geteuid() as u32 };
    let candidate_uids = terminal_count_candidate_uids(effective_uid);
    let mut last_err: Option<anyhow::Error> = None;
    for candidate_uid in candidate_uids {
        let socket_path = Config::ipc_path_for_uid(candidate_uid, "");
        let connect_result = timeout(timeout_ms, Endpoint::connect(&socket_path))
            .await
            .map_err(|err| {
                anyhow::anyhow!(
                    "Timeout connecting to terminal ipc at {}: {}",
                    socket_path,
                    err
                )
            });
        let connection = match connect_result {
            Ok(Ok(connection)) => connection,
            Ok(Err(err)) => {
                last_err = Some(anyhow::anyhow!(
                    "Failed to connect to terminal ipc at {}: {}",
                    socket_path,
                    err
                ));
                continue;
            }
            Err(err) => {
                last_err = Some(err);
                continue;
            }
        };
        let mut ipc_conn = ConnectionTmpl::new(connection);
        if let Err(err) = ipc_conn.send(&Data::TerminalSessionCount(0)).await {
            last_err = Some(anyhow::anyhow!(
                "Failed to request terminal session count via ipc at {}: {}",
                socket_path,
                err
            ));
            continue;
        }
        match ipc_conn.next_timeout(timeout_ms).await {
            Ok(Some(Data::TerminalSessionCount(session_count))) => {
                return Ok(session_count);
            }
            Ok(None) => {
                last_err = Some(anyhow::anyhow!(
                    "Invalid response when requesting terminal session count via ipc at {}",
                    socket_path
                ));
            }
            Ok(other) => {
                last_err = Some(anyhow::anyhow!(
                    "Unexpected response when requesting terminal session count via ipc at {}: {:?}",
                    socket_path,
                    other.map(|v| std::mem::discriminant(&v))
                ));
            }
            Err(err) => {
                last_err = Some(anyhow::anyhow!(
                    "Failed to read terminal session count via ipc at {}: {}",
                    socket_path,
                    err
                ));
            }
        }
    }
    if let Some(err) = last_err {
        Err(err.into())
    } else {
        Ok(0)
    }
}

async fn handle_wayland_screencast_restore_token(
    key: String,
    value: String,
) -> ResultType<Option<String>> {
    let ms_timeout = 1_000;
    let mut c = connect(ms_timeout, "").await?;
    c.send(&Data::WaylandScreencastRestoreToken((key, value)))
        .await?;
    if let Some(Data::WaylandScreencastRestoreToken((_key, v))) = c.next_timeout(ms_timeout).await?
    {
        return Ok(Some(v));
    }
    return Ok(None);
}

#[tokio::main(flavor = "current_thread")]
pub async fn set_install_option(k: String, v: String) -> ResultType<()> {
    if let Ok(mut c) = connect(1000, "").await {
        c.send(&&Data::InstallOption(Some((k, v)))).await?;
        // do not put below before connect, because we need to check should_exit
        c.next_timeout(1000).await.ok();
    }
    Ok(())
}

#[cfg(test)]
mod test {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    use super::*;

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[tokio::test]
    async fn managed_edit_requires_the_hosts_options_before_saving() {
        let (gui, host) = tokio::net::UnixStream::pair().unwrap();
        let mut gui = ConnectionTmpl::new(gui);
        let mut host = ConnectionTmpl::new(host);
        assert!(gui.request_options(10).await.is_err());
        host.send(&Data::Options(None)).await.unwrap();
        assert!(gui.request_options(1000).await.is_err());
        let options = HashMap::from([("access-mode".into(), "view".into())]);
        host.send(&Data::Options(Some(options.clone()))).await.unwrap();
        assert_eq!(gui.request_options(1000).await.unwrap(), options);
        drop(host);
        assert!(gui.request_options(1000).await.is_err());
    }

    #[cfg(any(windows, target_os = "linux", target_os = "macos"))]
    #[test]
    fn incoming_recording_write_falls_back_only_before_send_for_the_host_profile() {
        use crate::managed_policy::backend::HostWrite;
        use std::{fs, path::PathBuf};

        struct LocalProfile(PathBuf);
        impl Drop for LocalProfile {
            fn drop(&mut self) {
                fs::remove_file(&self.0).unwrap();
            }
        }

        let profile = LocalProfile(std::env::temp_dir().join(format!(
            "tcdesk-recording-ipc-{}.toml",
            uuid::Uuid::new_v4()
        )));
        let present = "[options]\nallow-auto-record-incoming = 'Y'\n";
        let off = "[options]\nallow-auto-record-incoming = 'N'\n";
        let absent = "[options]\n";
        let persist = |raw: &str| -> hbb_common::ResultType<()> {
            fs::write(&profile.0, raw)?;
            Ok(())
        };
        persist(present).unwrap();

        for expected in [off, absent] {
            super::finish_incoming_recording_write(
                Ok(HostWrite::Unavailable),
                || true,
                || persist(expected),
                |_| panic!("no host acknowledgement"),
            )
            .unwrap();
            assert_eq!(fs::read_to_string(&profile.0).unwrap(), expected);
        }

        let another_profile = super::finish_incoming_recording_write(
            Ok(HostWrite::Unavailable),
            || false,
            || persist(off),
            |_| panic!("no host acknowledgement"),
        )
        .unwrap_err();
        assert!(another_profile.to_string().contains("Start the host"));
        let lost_ack = super::finish_incoming_recording_write(
            Err(hbb_common::anyhow::anyhow!("lost host acknowledgement")),
            || true,
            || persist(off),
            |_| panic!("no host acknowledgement"),
        )
        .unwrap_err();
        assert_eq!(lost_ack.to_string(), "lost host acknowledgement");
        assert_eq!(fs::read_to_string(&profile.0).unwrap(), absent);

        super::finish_incoming_recording_write(
            Ok(HostWrite::Saved(Some("N".into()))),
            || panic!("acknowledged writes do not need fallback authority"),
            || persist(off),
            |raw| {
                assert_eq!(raw.as_deref(), Some("N"));
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(fs::read_to_string(&profile.0).unwrap(), absent);
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[tokio::test]
    async fn one_way_password_refresh_reports_listener_disconnect() {
        const TIMEOUT_MS: u64 = 1_000;
        let (gui, host) = tokio::net::UnixStream::pair().unwrap();
        let mut host = ConnectionTmpl::new(host);
        let gui = tokio::spawn(async move {
            let refresh = Data::Config(("temporary-password".into(), Some(String::new())));
            ConnectionTmpl::new(gui)
                .send_after_main_listener_ready(&refresh, TIMEOUT_MS)
                .await
        });
        assert!(matches!(
            host.next_timeout(TIMEOUT_MS).await.unwrap(),
            Some(Data::OnlineStatus(None))
        ));
        assert_eq!(host.peer_pid(), Some(std::process::id()));
        drop(host);
        assert!(gui.await.unwrap().is_err(), "refresh reported success");
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[tokio::test]
    async fn takeover_waits_for_listener_before_sending_close() {
        const TIMEOUT_MS: u64 = 1_000;
        let (sender, listener) = tokio::net::UnixStream::pair().unwrap();
        let mut listener = ConnectionTmpl::new(listener);
        let sender = tokio::spawn(async move {
            ConnectionTmpl::new(sender)
                .send_takeover_close(TIMEOUT_MS)
                .await
        });
        assert!(matches!(
            listener.next_timeout(TIMEOUT_MS).await.unwrap(),
            Some(Data::OnlineStatus(None))
        ));
        assert!(!sender.is_finished());
        listener
            .send(&Data::OnlineStatus(Some((0, false))))
            .await
            .unwrap();
        assert!(matches!(
            listener.next_timeout(TIMEOUT_MS).await.unwrap(),
            Some(Data::Close)
        ));
        sender.await.unwrap().unwrap();
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[tokio::test]
    async fn codec_probe_waits_for_host_readback() {
        const TIMEOUT_MS: u64 = 1_000;
        let (probe, host) = tokio::net::UnixStream::pair().unwrap();
        let mut host = ConnectionTmpl::new(host);
        let probe = tokio::spawn(async move {
            ConnectionTmpl::new(probe)
                .send_hwcodec_config("{}".into(), Some(TIMEOUT_MS))
                .await
        });
        assert!(matches!(host.next_timeout(TIMEOUT_MS).await.unwrap(),
            Some(Data::HwCodecConfig(Some(value))) if value == "{}"));
        assert!(matches!(
            host.next_timeout(TIMEOUT_MS).await.unwrap(),
            Some(Data::HwCodecConfig(None))
        ));
        assert!(!probe.is_finished());
        host.send(&Data::HwCodecConfig(Some("{}".into())))
            .await
            .unwrap();
        probe.await.unwrap().unwrap();
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn test_select_server_uid_uses_active_uid_when_no_server_found() {
        assert_eq!(
            select_server_uid_for_user_main_ipc(&[], Some(501), false).unwrap(),
            501
        );
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn test_select_server_uid_uses_single_server_uid() {
        assert_eq!(
            select_server_uid_for_user_main_ipc(&[501], None, false).unwrap(),
            501
        );
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn test_select_server_uid_prefers_active_uid_with_multiple_servers() {
        assert_eq!(
            select_server_uid_for_user_main_ipc(&[0, 501], Some(501), false).unwrap(),
            501
        );
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn test_select_server_uid_prefers_root_on_wayland_login_screen() {
        assert_eq!(
            select_server_uid_for_user_main_ipc(&[0, 501], Some(501), true).unwrap(),
            0
        );
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn test_select_server_uid_fails_when_multiple_servers_are_ambiguous() {
        assert!(select_server_uid_for_user_main_ipc(&[501, 502], None, false).is_err());
    }
}

#[cfg(all(test, windows))]
mod windowed_read_tests {
    use super::Data;
    use serde_json::json;

    #[test]
    fn windowed_read_login_interoperates_with_the_released_shape() {
        #[derive(serde::Deserialize)]
        struct ReleasedLogin {
            is_file_transfer: bool,
        }
        let mut login = json!({"t": "Login", "c": {
            "id": 8, "is_file_transfer": true, "is_view_camera": false, "is_terminal": false,
            "peer_id": "", "name": "", "avatar": "", "authorized": false, "port_forward": "",
            "keyboard": false, "clipboard": false, "audio": false, "file": true,
            "file_transfer_enabled": true, "restart": false, "recording": false,
            "block_input": false, "privacy_mode": false, "from_switch": false
        }});
        let old: Data = serde_json::from_value(login.clone()).unwrap();
        assert!(matches!(
            &old,
            Data::Login {
                probe_windowed_read: None,
                ..
            }
        ));
        assert!(serde_json::to_value(old).unwrap()["c"]
            .get("probe_windowed_read")
            .is_none());
        login["c"]["probe_windowed_read"] = json!(true);
        let new: Data = serde_json::from_value(login).unwrap();
        assert!(matches!(
            &new,
            Data::Login {
                probe_windowed_read: Some(true),
                ..
            }
        ));
        let encoded = serde_json::to_value(new).unwrap();
        assert!(
            serde_json::from_value::<ReleasedLogin>(encoded["c"].clone())
                .unwrap()
                .is_file_transfer
        );
    }
}
