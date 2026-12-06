//! Subprocess entry for tools/native-quic-profile/native_session.py.
#![cfg(target_os = "macos")]

use crate::{
    client::{FileManager, QualityStatus},
    ui_cm_interface::{Client, ConnectionManager, InvokeUiCM},
    ui_session_interface::{self, InvokeUiSession, Session},
};
use base::message_proto::*;
use hbb_common::{
    base64::{engine::general_purpose::STANDARD, Engine as _},
    config::{Config, PeerConfig, APP_NAME},
    rendezvous_proto::ConnType,
};
use serde_json::{json, Value};
use std::{
    env, fs,
    io::Write,
    path::PathBuf,
    sync::atomic::{AtomicBool, Ordering},
    thread,
    time::{Duration, Instant},
};

const HOST_ID: &str = "815001234";
const VIEWER_ID: &str = "815005678";
const JOB: i32 = 37;
const UPLOAD_JOB: i32 = 38;
const FIXTURE_INSTRUMENTED: bool = false;

pub(crate) fn bounded_files() -> bool {
    env::var_os("NATIVE_V1_BOUNDED_FILES").is_some()
}

fn revoke_file_permission() -> bool {
    env::var("NATIVE_V1_BOUNDED_FILES").is_ok_and(|mode| mode == "revoke")
}

fn root() -> PathBuf {
    PathBuf::from(env::var_os("NATIVE_V1_FIXTURE_ROOT").unwrap())
}

fn read_json(name: &str) -> Value {
    serde_json::from_slice(&fs::read(root().join(name)).unwrap()).unwrap()
}

fn wait_file(name: &str) {
    let deadline = Instant::now() + Duration::from_secs(65);
    while !root().join(name).is_file() {
        assert!(Instant::now() < deadline, "timed out waiting for {name}");
        thread::sleep(Duration::from_millis(50));
    }
}

// Observers on independent UI and network threads each append one complete record.
fn event(name: &str, fields: Value) {
    let role = env::var("NATIVE_V1_ROLE").unwrap();
    let mut value = fields;
    value["event"] = name.into();
    let mut bytes = serde_json::to_vec(&value).unwrap();
    bytes.push(b'\n');
    fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(root().join(format!("{role}-events.jsonl")))
        .unwrap()
        .write_all(&bytes)
        .unwrap();
}

// The temporary instrumented build calls this at the host's three protocol boundaries.
pub(crate) fn host_observation(name: &str, connection: i32, local: std::net::SocketAddr) {
    event(
        name,
        json!({ "connection": connection, "local": local.to_string() }),
    );
}

pub(crate) fn ready_observation(attempt: &[u8], pairing: &[u8], local: std::net::SocketAddr) {
    let hex = |bytes: &[u8]| bytes.iter().map(|b| format!("{b:02x}")).collect::<String>();
    event(
        "ready",
        json!({
            "attempt_id": hex(attempt), "pairing_id": hex(pairing), "local": local.to_string(),
        }),
    );
}

pub(crate) fn bounded_viewer_observation(round: u32) {
    event("bounded_file_loop", json!({ "round": round }));
}

pub(crate) fn recovery_observation(name: &str, recovered: bool, challenge: i64) {
    event(
        name,
        json!({ "recovered": recovered, "challenge": challenge }),
    );
}

fn text_field<'a>(value: &'a Value, key: &str) -> &'a str {
    value[key].as_str().unwrap()
}

fn configure() {
    let profile = read_json("profile.json");
    let ports = read_json("ports.json");
    let mut options = std::collections::HashMap::new();
    for (name, value) in [
        (
            "transport-v1-control-url",
            text_field(&profile, "control_url"),
        ),
        (
            "transport-v1-authority-id",
            text_field(&profile, "authority_id"),
        ),
        ("key", text_field(&profile, "key")),
        ("transport-v1-ca-pem", text_field(&profile, "ca_pem")),
        ("custom-rendezvous-server", text_field(&ports, "classic")),
        ("api-server", text_field(&ports, "api")),
        ("direct-server", "N"),
        ("enable-lan-discovery", "N"),
        ("disable-udp", "Y"),
        ("approve-mode", "password"),
        ("verification-method", "use-permanent-password"),
        ("enable-file-transfer", "Y"),
        ("enable-keyboard", "N"),
        ("enable-clipboard", "N"),
        ("enable-audio", "N"),
        ("allow-auto-record-incoming", "N"),
    ] {
        options.insert(name.to_owned(), value.to_owned());
    }
    Config::set_options(options);
}

#[test]
#[ignore = "requires native_session.py and the strict loopback servers"]
fn subprocess() {
    assert!(
        FIXTURE_INSTRUMENTED,
        "use the instrumented disposable fixture build"
    );
    let role = env::var("NATIVE_V1_ROLE").unwrap();
    let name = env::var("NATIVE_V1_APP").unwrap();
    assert!(name.starts_with("V1Fixture") && name.chars().all(|ch| ch.is_ascii_alphanumeric()));
    *APP_NAME.write().unwrap() = name;
    let home = PathBuf::from(env::var_os("HOME").unwrap())
        .canonicalize()
        .unwrap();
    assert!(home.starts_with(root().canonicalize().unwrap()));
    assert!(
        Config::path("").starts_with(&home),
        "configuration escaped fixture HOME"
    );
    if let Some(ipc_dir) = env::var_os("NATIVE_V1_IPC_DIR") {
        let ipc_dir = PathBuf::from(ipc_dir);
        assert!(ipc_dir.starts_with(root()));
        assert!(PathBuf::from(Config::ipc_path("_cm")).starts_with(ipc_dir));
    }
    hbb_common::sodiumoxide::init().unwrap();
    hbb_common::env_logger::init();
    match role.as_str() {
        "host" => {
            Config::set_id(HOST_ID);
            let (_, public) = Config::get_key_pair();
            let enrollment = json!({ "id": HOST_ID, "public_key": STANDARD.encode(public) });
            fs::write(root().join("enrollment.tmp"), enrollment.to_string()).unwrap();
            fs::rename(
                root().join("enrollment.tmp"),
                root().join("enrollment.json"),
            )
            .unwrap();
            wait_file("profile.json");
            configure();
            Config::set_permanent_password(&fs::read_to_string(root().join("password")).unwrap());
            assert!(Config::has_permanent_password());
            assert!(!crate::platform::is_installed());
            crate::server::start_server(true, false);
            panic!("host exited");
        }
        "cm" => crate::ui_cm_interface::start_ipc(ConnectionManager {
            ui_handler: Observer,
        }),
        "settings" => {
            configure();
            Config::set_id(VIEWER_ID);
            crate::common::set_server_running(true);
            crate::ipc::start("").unwrap();
        }
        "viewer" => viewer(),
        _ => panic!("unknown fixture role"),
    }
}

fn viewer() {
    Config::set_id(VIEWER_ID);
    let files = env::var("NATIVE_V1_PURPOSE").unwrap() == "files";
    let bounded = bounded_files();
    assert!(!bounded || files);
    let kind = if files {
        ConnType::FILE_TRANSFER
    } else {
        ConnType::DEFAULT_CONN
    };
    let mut peer_config = PeerConfig::load(HOST_ID);
    peer_config.disable_clipboard.v = true;
    peer_config.disable_audio.v = true;
    peer_config.sync_init_clipboard.v = false;
    peer_config.view_only.v = true;
    if bounded {
        assert!(peer_config.info.username.is_empty());
        peer_config.options.insert(
            "remote_dir".to_owned(),
            json!({ "": root().join("source") }).to_string(),
        );
    }
    peer_config.store(HOST_ID);
    let session = Session::<Observer> {
        password: fs::read_to_string(root().join("password")).unwrap(),
        ..Default::default()
    };
    {
        let mut lc = session.lc.write().unwrap();
        lc.initialize(HOST_ID.into(), kind, None, false, None, None, None, "");
    }
    let round = session.connection_round_state.lock().unwrap().new_round();
    let active = session.clone();
    let worker = thread::spawn(move || ui_session_interface::io_loop(active, round));
    wait_file("continue-session");
    if files {
        check_file_round(&session, round, true);
        event("file_request", json!({ "id": JOB, "round": round }));
        session.send_files(
            JOB,
            base::fs::JobType::Generic.into(),
            root()
                .join("source/payload.bin")
                .to_str()
                .unwrap()
                .to_owned(),
            root()
                .join("receiver/payload.bin")
                .to_str()
                .unwrap()
                .to_owned(),
            0,
            false,
            true,
        );
    }
    if bounded {
        wait_file("upload-file");
        check_file_round(&session, round, true);
        event("upload_request", json!({ "id": UPLOAD_JOB, "round": round }));
        session.send_files(
            UPLOAD_JOB,
            base::fs::JobType::Generic.into(),
            root().join("upload/upload.bin").to_str().unwrap().to_owned(),
            root().join("uploaded/upload.bin").to_str().unwrap().to_owned(),
            0,
            false,
            false,
        );
    }
    let revoke = revoke_file_permission();
    if !revoke {
        wait_file("close-session");
        if bounded {
            check_file_round(&session, round, true);
            event("close_requested", json!({ "round": round }));
        }
        session.close();
    }
    worker.join().unwrap();
    let reconnects = session.reconnect_count.load(Ordering::SeqCst);
    assert_eq!(reconnects, 0);
    if bounded {
        check_file_round(&session, round, false);
        event(
            "file_loop_exit",
            json!({ "round": round, "reconnects": reconnects, "local_close": !revoke }),
        );
    } else {
        assert!(!session.connection_round_state.lock().unwrap().is_round_gt(round));
    }
    event("closed", json!({ "round": round }));
}

fn check_file_round(session: &Session<Observer>, round: u32, connected: bool) {
    assert_eq!(round, 1);
    let state = session.connection_round_state.lock().unwrap();
    assert!(state.is_round_gt(0) && !state.is_round_gt(round));
    assert_eq!(state.is_connected(), connected);
    assert_eq!(session.reconnect_count.load(Ordering::SeqCst), 0);
}

#[derive(Clone, Default)]
struct Observer;

impl InvokeUiCM for Observer {
    fn add_connection(&self, client: &Client) {
        event(
            "cm_login",
            json!({ "connection": client.id, "authorized": client.authorized,
            "files": client.is_file_transfer, "peer_id": client.peer_id }),
        );
        if client.authorized && client.is_file_transfer && revoke_file_permission() {
            let connection = client.id;
            thread::spawn(move || {
                wait_file("revoke-file-permission");
                event("cm_revoke", json!({ "connection": connection }));
                crate::ui_cm_interface::switch_permission(connection, "file".into(), false);
            });
        }
    }
    fn remove_connection(&self, id: i32, close: bool) {
        if bounded_files() {
            event("cm_removed", json!({ "connection": id, "close": close }));
        }
    }
    fn new_message(&self, _: i32, _: String) {}
    fn change_theme(&self, _: String) {}
    fn change_language(&self) {}
    fn show_elevation(&self, _: bool) {}
    fn update_voice_call_state(&self, _: &Client) {}
    fn file_transfer_log(&self, action: &str, log: &str) {
        if !bounded_files() || action != "transfer" {
            return;
        }
        let Ok(log) = serde_json::from_str::<Value>(log) else {
            return;
        };
        let (Some(connection), Some(id), Some(done), Some(cancelled), Some(error)) = (
            log["connId"].as_i64(),
            log["id"].as_i64(),
            log["done"].as_bool(),
            log["cancel"].as_bool(),
            log["error"].as_str(),
        ) else {
            return;
        };
        if id == i64::from(UPLOAD_JOB) {
            event(
                "cm_upload",
                json!({ "connection": connection, "id": id, "done": done,
                    "cancelled": cancelled, "error": !error.is_empty() }),
            );
        }
    }
}

impl InvokeUiSession for Observer {
    fn set_connection_type(&self, secure: bool, direct: bool, transport: &str) {
        event(
            "route",
            json!({ "secure": secure, "direct": direct, "transport": transport }),
        );
    }
    fn set_fingerprint(&self, fingerprint: String) {
        event("fingerprint", json!({ "value": fingerprint }));
    }
    fn set_peer_info(&self, info: &PeerInfo) {
        event("peer_info", json!({ "displays": info.displays.len() }));
    }
    fn on_connected(&self, kind: ConnType) {
        event(
            "connected",
            json!({ "files": kind == ConnType::FILE_TRANSFER }),
        );
    }
    fn job_done(&self, id: i32, file_num: i32) {
        event("job_done", json!({ "id": id, "file_num": file_num }));
    }
    fn job_error(&self, id: i32, err: String, _: i32) {
        event("error", json!({ "id": id, "message": err }));
    }
    fn on_rgba(&self, _: usize, rgba: &mut scrap::ImageRgb) {
        static FIRST: AtomicBool = AtomicBool::new(false);
        if rgba.w > 0 && rgba.h > 0 && !rgba.raw.is_empty() && !FIRST.swap(true, Ordering::Relaxed)
        {
            event("frame", json!({ "width": rgba.w, "height": rgba.h }));
        }
    }
    fn msgbox(&self, kind: &str, title: &str, text: &str, _: &str, retry: bool) {
        event(
            "message",
            json!({ "kind": kind, "title": title, "text": text, "retry": retry }),
        );
    }
    fn set_cursor_data(&self, _: CursorData) {}
    fn set_cursor_id(&self, _: String) {}
    fn set_cursor_position(&self, _: CursorPosition) {}
    fn set_display(&self, _: i32, _: i32, _: i32, _: i32, _: bool, _: f64) {}
    fn switch_display(&self, _: &SwitchDisplay) {}
    fn set_displays(&self, _: &Vec<DisplayInfo>) {}
    fn set_platform_additions(&self, _: &str) {}
    fn update_privacy_mode(&self) {}
    fn set_permission(&self, name: &str, enabled: bool) {
        if bounded_files() && name == "file" {
            event("file_permission", json!({ "enabled": enabled }));
        }
    }
    fn close_success(&self) {}
    fn update_quality_status(&self, _: QualityStatus) {}
    fn clear_all_jobs(&self) {}
    fn new_message(&self, _: String) {}
    fn update_transfer_list(&self) {}
    fn load_last_job(&self, _: i32, _: &str, _: bool) {}
    fn update_folder_files(
        &self,
        id: i32,
        entries: &Vec<FileEntry>,
        path: String,
        is_local: bool,
        is_upload: bool,
    ) {
        if bounded_files() && id == 0 && !is_local && !is_upload {
            let payload = entries.iter().find(|entry| entry.name == "payload.bin");
            event(
                "initial_listing",
                json!({ "id": id, "source_dir": root().join("source") == PathBuf::from(path),
                    "entries": entries.len(), "name": payload.map(|entry| &entry.name),
                    "size": payload.map(|entry| entry.size) }),
            );
        }
    }
    fn confirm_delete_files(&self, _: i32, _: i32, _: String) {}
    fn override_file_confirm(&self, _: i32, _: i32, _: String, _: bool, _: bool) {}
    fn update_block_input_state(&self, _: bool) {}
    fn job_progress(&self, _: i32, _: i32, _: f64, _: f64) {}
    fn adapt_size(&self) {}
    fn cancel_msgbox(&self, _: &str) {}
    fn switch_back(&self, _: &str) {}
    fn portable_service_running(&self, _: bool) {}
    fn on_voice_call_started(&self) {}
    fn on_voice_call_closed(&self, _: &str) {}
    fn on_voice_call_waiting(&self) {}
    fn on_voice_call_incoming(&self) {}
    fn get_rgba(&self, _: usize) -> *const u8 {
        std::ptr::null()
    }
    fn next_rgba(&self, _: usize) {}
    #[cfg(all(feature = "vram", feature = "flutter"))]
    fn on_texture(&self, _: usize, _: *mut std::ffi::c_void) {}
    fn set_multiple_windows_session(&self, _: Vec<WindowsSession>) {}
    fn set_current_display(&self, _: i32) {}
    #[cfg(feature = "flutter")]
    fn is_multi_ui_session(&self) -> bool {
        false
    }
    fn update_record_status(&self, _: bool) {}
    fn printer_request(&self, _: i32, _: String) {}
    fn handle_screenshot_resp(&self, _: String, _: String) {}
    fn handle_terminal_response(&self, _: TerminalResponse) {}
}
