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

#[test]
#[ignore = "requires NATIVE_V1_STRICT_SERVER binary"]
fn desktop_recovery_udp_loss_rebind_and_revoke() {
    use super::{
        admission::{
            self, ControlPhase, ControlReply, ExpectedAdmission, Id, OfferedRelay,
            RecoveryAuthority,
        },
        authority::{
            isolated_lease, AuthorityScope, HostPermission, HostRequirements, ProfileFingerprint,
        },
        config::Profile,
        desktop_ingress::DesktopRole,
        desktop_io::{DesktopEgress, DesktopEvent, DesktopIo, DesktopReceipt, FetchPolicy},
        host::RecoveryHostProfile,
        policy::{PeerCapabilities, PeerProfile, Purpose},
        recovery::{FileStop, Recovery},
        vp8::RecoveryEncoder,
        QUIC_FEATURE, VERSION,
    };
    use crate::ipc::transport_authority::ViewerAuthority;
    use base::config::transport::WireSet;
    use hbb_common::{
        protobuf::{Message as _, MessageField},
        rendezvous_proto::{
            transport_negotiation::Payload, IdPk, RegisterPk, RendezvousMessage,
            TransportCommit, TransportDiscover, TransportHostProof, TransportLegKind,
            TransportNegotiation, TransportPrepare, TransportRegistrationClaims, TransportRole,
            TransportStatus,
        },
        sodiumoxide::{
            crypto::{box_, sign},
            randombytes::randombytes_into,
        },
        tcp,
        tokio::{
            self,
            sync::Semaphore,
            time::{self, Instant as TokioInstant},
        },
        transport_v1::control::{ControlClient, Trust},
    };
    use scrap::{
        codec::{EncoderApi, EncoderCfg, BR_BALANCED},
        vpxcodec::{VpxDecoder, VpxDecoderConfig, VpxEncoderConfig, VpxNoOutput, VpxVideoCodecId},
        EncodeInput, GoogleImage,
    };
    use std::{
        net::UdpSocket,
        os::unix::fs::DirBuilderExt,
        process::{Command, Stdio},
        sync::Arc,
        time::{SystemTime, UNIX_EPOCH},
    };

    const WIDTH: u16 = 1280;
    const HEIGHT: u16 = 720;

    fn neg_msg(attempt: Id, payload: Payload) -> RendezvousMessage {
        let mut msg = RendezvousMessage::new();
        msg.set_transport_negotiation(TransportNegotiation {
            version: VERSION,
            attempt_id: attempt.to_vec().into(),
            payload: Some(payload),
            ..Default::default()
        });
        msg
    }

    fn read_server_events(root: &std::path::Path) -> Vec<Value> {
        let Ok(bytes) = fs::read(root.join("server-events.jsonl")) else {
            return Vec::new();
        };
        bytes
            .split(|&b| b == b'\n')
            .filter(|line| !line.is_empty())
            .filter_map(|line| serde_json::from_slice(line).ok())
            .collect()
    }

    fn decode_pixels(decoder: &mut VpxDecoder, record: super::vp8::MediaRecord) -> [u8; 2] {
        let msg = record.into_message();
        let mut out = None;
        for pic in &msg.video_frame().vp8s().frames {
            for image in decoder.decode(&pic.data).unwrap() {
                assert_eq!((image.width(), image.height()), (WIDTH as usize, HEIGHT as usize));
                let row = image.height() / 2 * image.stride()[0] as usize;
                let y = image.planes()[0];
                out = Some(unsafe {
                    [
                        *y.add(row + image.width() / 4),
                        *y.add(row + image.width() * 3 / 4),
                    ]
                });
            }
        }
        out.expect("decoded VP8 frame must yield an image")
    }

    fn encode_pattern(
        encoder: &mut RecoveryEncoder,
        yuv: &mut [u8],
        stride: usize,
        left: u8,
        right: u8,
        pts: &mut i64,
        seq: &mut u64,
        count: usize,
        egress: &DesktopEgress,
        epoch: super::desktop_io::DisplayEpoch,
    ) {
        for y in 0..usize::from(HEIGHT) {
            let x = y * stride;
            let mid = x + usize::from(WIDTH) / 2;
            let end = x + usize::from(WIDTH);
            yuv[x..mid].fill(left);
            yuv[mid..end].fill(right);
        }
        for _ in 0..count {
            *pts += 100;
            match encoder.encode(EncodeInput::YUV(yuv), *pts, 0, false) {
                Ok(output) => {
                    *seq += 1;
                    let record = output.recovery.expect("VP8 record within envelope");
                    egress.try_video(epoch, *seq, &record).unwrap();
                }
                Err(error) if error.is::<VpxNoOutput>() => continue,
                Err(error) => panic!("VP8 encode failed: {error}"),
            }
        }
    }

    hbb_common::sodiumoxide::init().unwrap();
    let server_bin = PathBuf::from(
        env::var_os("NATIVE_V1_STRICT_SERVER")
            .expect("set NATIVE_V1_STRICT_SERVER to native_v1_strict_fixture binary"),
    );
    let root = env::temp_dir().join(format!("tcdesk-desktop-recovery-{}", uuid::Uuid::new_v4()));
    fs::DirBuilder::new().mode(0o700).create(&root).unwrap();

    struct Cleanup {
        root: PathBuf,
        child: Option<std::process::Child>,
    }
    impl Drop for Cleanup {
        fn drop(&mut self) {
            if let Some(mut child) = self.child.take() {
                let _ = child.kill();
                let _ = child.wait();
            }
            let _ = fs::remove_dir_all(&self.root);
        }
    }
    let mut guard = Cleanup {
        root: root.clone(),
        child: None,
    };

    let (host_pk, host_sk) = sign::gen_keypair();
    let enrollment = json!({
        "id": HOST_ID,
        "public_key": STANDARD.encode(&host_pk.0),
    });
    fs::write(root.join("enrollment.json"), enrollment.to_string()).unwrap();

    let server_log = fs::File::create(root.join("server.log")).unwrap();
    let server_err = server_log.try_clone().unwrap();
    let child = Command::new(&server_bin)
        .env_clear()
        .env("NATIVE_V1_FIXTURE_ROOT", &root)
        .env("NATIVE_V1_UDP_PROXY", "1")
        .stdout(Stdio::from(server_log))
        .stderr(Stdio::from(server_err))
        .spawn()
        .expect("spawn strict server fixture");
    guard.child = Some(child);

    let deadline = Instant::now() + Duration::from_secs(45);
    while !root.join("profile.json").is_file() {
        assert!(Instant::now() < deadline, "timed out waiting for profile.json");
        thread::sleep(Duration::from_millis(50));
    }
    let profile_json: Value =
        serde_json::from_slice(&fs::read(root.join("profile.json")).unwrap()).unwrap();
    let issuer_bytes = STANDARD
        .decode(profile_json["key"].as_str().unwrap())
        .unwrap();
    let issuer_key = sign::PublicKey::from_slice(&issuer_bytes).unwrap();
    let profile = Profile {
        control_url: url::Url::parse(profile_json["control_url"].as_str().unwrap()).unwrap(),
        authority_id: profile_json["authority_id"].as_str().unwrap().to_owned(),
        licence_key: profile_json["key"].as_str().unwrap().to_owned(),
        issuer_key,
        trust: Trust::ProvisionedPem(
            profile_json["ca_pem"].as_str().unwrap().as_bytes().to_vec(),
        ),
        allow_legacy_fallback: false,
        incoming_preference: None,
    };

    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap();
    let result = rt.block_on(async {
        let now_unix = || SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs();

        // 1. Register host with Recovery profile (0x11) for Desktop.
        let mut host_ctrl =
            ControlClient::connect(&profile.control_url, &profile.trust, Duration::from_secs(5))
                .await
                .unwrap();
        let mut discover_id = [0u8; 16];
        randombytes_into(&mut discover_id);
        host_ctrl
            .send(&neg_msg(discover_id, Payload::Discover(TransportDiscover::new())))
            .await
            .unwrap();
        let ControlReply::Offer(offer) =
            admission::recv_control(&mut host_ctrl, ControlPhase::Discover(&discover_id))
                .await
                .unwrap()
                .unwrap()
        else {
            panic!("expected host Offer");
        };
        let host_relay = OfferedRelay::from_offer(offer).unwrap().unwrap();
        assert!(host_relay.selects_peer_features);

        let caps = PeerCapabilities::encode(
            &[Purpose::Desktop],
            None,
            WireSet::Udp,
            PeerProfile::Recovery,
        )
        .write_to_bytes()
        .unwrap();
        let mut reg = RendezvousMessage::new();
        reg.set_register_pk(RegisterPk {
            id: HOST_ID.to_owned(),
            pk: host_pk.0.to_vec().into(),
            transport_capabilities: caps.into(),
            ..Default::default()
        });
        host_ctrl.send(&reg).await.unwrap();
        let ControlReply::RegistrationChallenge(resp) =
            admission::recv_control(&mut host_ctrl, ControlPhase::RegistrationChallenge)
                .await
                .unwrap()
                .unwrap()
        else {
            panic!("expected RegistrationChallenge");
        };
        let claims_bytes = &resp.transport_challenge.claims;
        let claims = TransportRegistrationClaims::parse_from_bytes(claims_bytes).unwrap();
        let challenge_id: Id = claims.challenge_id.as_ref().try_into().unwrap();
        let mut proof_input = b"RustDesk transport host proof v1\0".to_vec();
        proof_input.extend_from_slice(claims_bytes);
        let signature = sign::sign_detached(&proof_input, &host_sk);
        host_ctrl
            .send(&neg_msg(
                challenge_id,
                Payload::HostProof(TransportHostProof {
                    signature: signature.to_bytes().to_vec().into(),
                    ..Default::default()
                }),
            ))
            .await
            .unwrap();
        let status = admission::recv_control(&mut host_ctrl, ControlPhase::Result(&challenge_id))
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(
            status,
            ControlReply::Result(TransportStatus::TRANSPORT_STATUS_ACCEPTED)
        ));

        // 2. Viewer discovers, prepares Desktop Recovery, receives signed Grant (0x11).
        let mut viewer_ctrl =
            ControlClient::connect(&profile.control_url, &profile.trust, Duration::from_secs(5))
                .await
                .unwrap();
        let mut attempt: Id = [0u8; 16];
        randombytes_into(&mut attempt);
        viewer_ctrl
            .send(&neg_msg(attempt, Payload::Discover(TransportDiscover::new())))
            .await
            .unwrap();
        let ControlReply::Offer(v_offer) =
            admission::recv_control(&mut viewer_ctrl, ControlPhase::Discover(&attempt))
                .await
                .unwrap()
                .unwrap()
        else {
            panic!("expected viewer Offer");
        };
        let viewer_relay = OfferedRelay::from_offer(v_offer).unwrap().unwrap();
        viewer_ctrl
            .send(&neg_msg(
                attempt,
                Payload::Prepare(TransportPrepare {
                    target: HOST_ID.to_owned(),
                    purpose: Purpose::Desktop.conn_type().into(),
                    licence_key: profile.licence_key.clone(),
                    viewer: MessageField::some(PeerCapabilities::encode(
                        &[Purpose::Desktop],
                        None,
                        WireSet::Udp,
                        PeerProfile::Recovery,
                    )),
                    required_peer_features: QUIC_FEATURE,
                    required_leg_features: QUIC_FEATURE,
                    ..Default::default()
                }),
            ))
            .await
            .unwrap();
        let ControlReply::Grant(grant) =
            admission::recv_control(&mut viewer_ctrl, ControlPhase::Prepare(&attempt))
                .await
                .unwrap()
                .unwrap()
        else {
            panic!("expected Grant");
        };
        let pairing: Id = grant.pairing_id.as_ref().try_into().unwrap();
        let mut viewer_ticket = admission::verify_ticket(
            grant.viewer_ticket.unwrap(),
            &profile.issuer_key,
            &ExpectedAdmission {
                issuer: &profile.authority_id,
                audience: viewer_relay.authority_id(),
                attempt,
                pairing,
                role: TransportRole::TRANSPORT_ROLE_VIEWER,
                target: HOST_ID,
                purpose: Purpose::Desktop,
                expires: Some(grant.expires),
            },
            now_unix(),
        )
        .unwrap();
        assert_eq!(viewer_ticket.peer_profile(), PeerProfile::Recovery);
        let viewer_handshake = viewer_ticket.take_recovery_handshake().unwrap();

        // 3. Acquire real RouteLeases & AuthorityLeases, redeem viewer leg, Commit, redeem host leg.
        let slots = Arc::new(Semaphore::new(4));
        let fingerprint = ProfileFingerprint::of(&profile);
        let viewer_scope = AuthorityScope::viewer(
            HOST_ID.to_owned(),
            Purpose::Desktop,
            viewer_relay.address(),
            fingerprint,
        )
        .unwrap();
        let viewer_lease = isolated_lease(viewer_scope, &slots);
        let viewer_authority = RecoveryAuthority::Viewer(ViewerAuthority::from_local_lease(viewer_lease));
        let op_deadline = TokioInstant::now() + Duration::from_secs(15);
        let (mut viewer_stream, viewer_setup) = admission::redeem_recovery(
            &profile,
            &viewer_relay,
            viewer_ticket,
            viewer_authority,
            op_deadline,
        )
        .await
        .unwrap();

        viewer_ctrl
            .send(&neg_msg(
                attempt,
                Payload::Commit(TransportCommit {
                    pairing_id: pairing.to_vec().into(),
                    selected_leg: TransportLegKind::TRANSPORT_LEG_KIND_QUIC.into(),
                    ..Default::default()
                }),
            ))
            .await
            .unwrap();
        let (commit_reply, host_invite) = tokio::join!(
            admission::recv_control(&mut viewer_ctrl, ControlPhase::Result(&attempt)),
            admission::recv_control(&mut host_ctrl, ControlPhase::Invitation),
        );
        assert!(matches!(
            commit_reply.unwrap().unwrap(),
            ControlReply::Result(TransportStatus::TRANSPORT_STATUS_ACCEPTED)
        ));
        let ControlReply::Invitation(invitation) = host_invite.unwrap().unwrap() else {
            panic!("expected host Invitation");
        };
        let inv = invitation.transport_invitation.unwrap();
        let mut host_ticket = admission::verify_ticket(
            inv.host_ticket.unwrap(),
            &profile.issuer_key,
            &ExpectedAdmission {
                issuer: &profile.authority_id,
                audience: host_relay.authority_id(),
                attempt,
                pairing,
                role: TransportRole::TRANSPORT_ROLE_HOST,
                target: HOST_ID,
                purpose: Purpose::Desktop,
                expires: None,
            },
            now_unix(),
        )
        .unwrap();
        assert_eq!(host_ticket.peer_profile(), PeerProfile::Recovery);
        let host_handshake = host_ticket.take_recovery_handshake().unwrap();

        let host_reqs =
            HostRequirements::new(host_pk.0, None, &[HostPermission::Keyboard], false, false)
                .unwrap();
        let host_scope = AuthorityScope::desktop_host(
            HOST_ID.to_owned(),
            host_relay.address(),
            fingerprint,
            host_reqs.clone(),
            false,
        )
        .unwrap();
        let host_lease = isolated_lease(host_scope, &slots);
        let host_authority = RecoveryAuthority::Host(
            host_lease,
            RecoveryHostProfile::desktop_for_test(host_pk, host_reqs),
        );
        let (mut host_stream, host_setup) = admission::redeem_recovery(
            &profile,
            &host_relay,
            host_ticket,
            host_authority,
            op_deadline,
        )
        .await
        .unwrap();

        let host_local_port = host_stream.local_addr().port();
        let host_peer_addr = format!("127.0.0.1:{host_local_port}");
        let host_leg = host_stream.quic_control().unwrap().clone();
        let viewer_leg = viewer_stream.quic_control().unwrap().clone();
        let host_leg_id = host_leg.stable_id();
        let viewer_leg_id = viewer_leg.stable_id();

        // 4. Real NaCl directional key exchange + encrypted TransportSessionReady (Desktop, 0x11).
        let (host_verified, viewer_verified) = tokio::join!(
            async {
                let (our_ephemeral_pk, our_ephemeral_sk) = box_::gen_keypair();
                let id_pk = IdPk {
                    id: HOST_ID.to_owned(),
                    pk: our_ephemeral_pk.0.to_vec().into(),
                    kx_version: tcp::KX_VERSION_LATEST,
                    ..Default::default()
                }
                .write_to_bytes()
                .unwrap();
                let mut msg = Message::new();
                msg.set_signed_id(SignedId {
                    id: sign::sign(&id_pk, &host_sk).into(),
                    ..Default::default()
                });
                host_stream.send(&msg).await.unwrap();
                let reply = host_stream.next().await.unwrap().unwrap();
                let peer_msg = Message::parse_from_bytes(&reply).unwrap();
                let pk = peer_msg.public_key();
                let key = tcp::Encrypt::decode(
                    &pk.symmetric_value,
                    &pk.asymmetric_value,
                    &our_ephemeral_sk,
                )
                .unwrap();
                host_stream
                    .set_negotiated_key(
                        key,
                        false,
                        &tcp::KxTranscript {
                            initiator_pk: &pk.asymmetric_value,
                            responder_pk: &our_ephemeral_pk.0,
                            advertised: tcp::KX_VERSION_LATEST,
                            picked: pk.kx_version,
                        },
                    )
                    .unwrap();
                host_handshake
                    .exchange(&mut host_stream, HOST_ID, host_pk)
                    .await
                    .unwrap()
            },
            async {
                let bytes = viewer_stream.next().await.unwrap().unwrap();
                let msg = Message::parse_from_bytes(&bytes).unwrap();
                let signed = msg.signed_id();
                let (id, peer_pk, _, advertised) =
                    crate::decode_id_pk_dtls(&signed.id, &host_pk).unwrap();
                assert_eq!(id, HOST_ID);
                let picked = tcp::kx_version_for(advertised);
                assert_ne!(picked, 0);
                let (asymmetric_value, symmetric_value, key) =
                    crate::create_symmetric_key_msg(peer_pk);
                let mut reply = Message::new();
                reply.set_public_key(PublicKey {
                    asymmetric_value: asymmetric_value.clone(),
                    symmetric_value,
                    kx_version: picked,
                    ..Default::default()
                });
                viewer_stream.send(&reply).await.unwrap();
                viewer_stream
                    .set_negotiated_key(
                        key,
                        true,
                        &tcp::KxTranscript {
                            initiator_pk: &asymmetric_value,
                            responder_pk: &peer_pk,
                            advertised,
                            picked,
                        },
                    )
                    .unwrap();
                viewer_handshake
                    .exchange(&mut viewer_stream, HOST_ID, host_pk)
                    .await
                    .unwrap()
            },
        );

        let host_handoff = host_setup.join(host_verified, &host_stream).unwrap();
        let viewer_handoff = viewer_setup.join(viewer_verified, &viewer_stream).unwrap();

        // 5. Start real DesktopEgress + DesktopIo + Recovery on both endpoints.
        let host_stop = FileStop::new(&host_handoff.setup.authority).unwrap();
        let host_egress = DesktopEgress::new(
            &host_stream,
            DesktopRole::Host,
            host_handoff.setup.authority.check(),
            host_stop.clone(),
        )
        .unwrap();
        let host_recovery = Recovery::start(
            host_handoff.verified,
            host_handoff.setup,
            1,
            false,
            host_stop.clone(),
        )
        .unwrap();
        let mut host_io =
            DesktopIo::start(&mut host_stream, host_egress.clone(), host_recovery).unwrap();

        let viewer_stop = FileStop::new(&viewer_handoff.setup.authority).unwrap();
        let viewer_egress = DesktopEgress::new(
            &viewer_stream,
            DesktopRole::Viewer,
            viewer_handoff.setup.authority.check(),
            viewer_stop.clone(),
        )
        .unwrap();
        let viewer_recovery = Recovery::start(
            viewer_handoff.verified,
            viewer_handoff.setup,
            1,
            true,
            viewer_stop.clone(),
        )
        .unwrap();

        // Login barrier: host sends PeerInfo via DesktopIo, flushes, then arms;
        // viewer reads PeerInfo from the original stream, then starts and arms DesktopIo.
        let mut peer_info = PeerInfo {
            username: "fixture".into(),
            hostname: "tcdesk-lab".into(),
            platform: "Mac OS".into(),
            version: "1.5.3".into(),
            ..Default::default()
        };
        peer_info.displays.push(DisplayInfo {
            x: 0,
            y: 0,
            width: i32::from(WIDTH),
            height: i32::from(HEIGHT),
            name: "0".into(),
            online: true,
            scale: 1.0,
            ..Default::default()
        });
        let mut login_resp = LoginResponse::new();
        login_resp.set_peer_info(peer_info);
        let mut login_msg = Message::new();
        login_msg.set_login_response(login_resp);
        let login_permit = host_egress.try_reserve(1024, 1024).unwrap();
        host_egress
            .try_reliable(login_permit, login_msg, DesktopReceipt::LoginSuccess)
            .unwrap();
        let ((), peer_info_bytes) = tokio::join!(
            async {
                loop {
                    host_io.advance(&mut host_stream).unwrap();
                    if matches!(
                        host_io.next_event(&mut host_stream).await.unwrap(),
                        DesktopEvent::Flushed(DesktopReceipt::LoginSuccess)
                    ) {
                        host_io.arm().unwrap();
                        break;
                    }
                }
            },
            async { viewer_stream.next().await.unwrap().unwrap() },
        );
        let peer_msg = Message::parse_from_bytes(&peer_info_bytes).unwrap();
        assert!(matches!(peer_msg.union, Some(message::Union::LoginResponse(_))));
        let mut viewer_io =
            DesktopIo::start(&mut viewer_stream, viewer_egress.clone(), viewer_recovery).unwrap();
        viewer_io.arm().unwrap();
        let host_epoch = host_egress.admit_display(0, FetchPolicy::OnFlush).unwrap();
        let _viewer_epoch = viewer_egress.admit_display(0, FetchPolicy::OnFlush).unwrap();

        // Real libvpx VP8 encoder & decoder (1280x720 I420, GOP=4).
        let mut enc_cfg = EncoderCfg::VPX(VpxEncoderConfig {
            width: WIDTH.into(),
            height: HEIGHT.into(),
            quality: BR_BALANCED,
            codec: VpxVideoCodecId::VP8,
            keyframe_interval: None,
        });
        let mut encoder =
            RecoveryEncoder::new(&mut enc_cfg, true, false, Duration::from_millis(100)).unwrap();
        let format = encoder.0.yuvfmt();
        let mut yuv = vec![128u8; format.v + format.stride[2] * usize::from(HEIGHT) / 2];
        let mut decoder = VpxDecoder::new(VpxDecoderConfig {
            codec: VpxVideoCodecId::VP8,
        })
        .unwrap();
        let mut pts = 0i64;
        let mut seq = 0u64;
        let mut last_pixels = [0u8; 2];
        let mut refresh_requests = 0u64;

        // Helper macro-like async driver.
        async fn pump_until(
            timeout: Duration,
            host_io: &mut DesktopIo,
            host_stream: &mut hbb_common::Stream,
            viewer_io: &mut DesktopIo,
            viewer_stream: &mut hbb_common::Stream,
            decoder: &mut VpxDecoder,
            last_pixels: &mut [u8; 2],
            refresh_requests: &mut u64,
            mut done: impl FnMut(&DesktopIo, &DesktopIo, [u8; 2]) -> bool,
        ) {
            let until = TokioInstant::now() + timeout;
            loop {
                host_io.advance(host_stream).unwrap();
                viewer_io.advance(viewer_stream).unwrap();
                if done(host_io, viewer_io, *last_pixels) {
                    return;
                }
                assert!(TokioInstant::now() < until, "timed out pumping DesktopIo");
                tokio::select! {
                    ev = host_io.next_event(host_stream) => {
                        if let DesktopEvent::Inbound(msg) = ev.unwrap() {
                            if matches!(msg.union, Some(message::Union::Misc(ref m)) if matches!(m.union, Some(misc::Union::RefreshVideo(_)))) {
                                *refresh_requests += 1;
                            }
                        }
                    }
                    ev = viewer_io.next_event(viewer_stream) => {
                        if let DesktopEvent::Video { record, .. } = ev.unwrap() {
                            *last_pixels = decode_pixels(decoder, record);
                        }
                    }
                    _ = time::sleep(Duration::from_millis(50)) => {}
                }
            }
        }

        // Phase 1: Healthy Pattern A (48, 192) + healthy recovery proof on both endpoints.
        encode_pattern(
            &mut encoder,
            &mut yuv,
            format.stride[0],
            48,
            192,
            &mut pts,
            &mut seq,
            2,
            &host_egress,
            host_epoch,
        );
        pump_until(
            Duration::from_secs(15),
            &mut host_io,
            &mut host_stream,
            &mut viewer_io,
            &mut viewer_stream,
            &mut decoder,
            &mut last_pixels,
            &mut refresh_requests,
            |h, v, px| {
                px[0].abs_diff(48) < 12
                    && px[1].abs_diff(192) < 12
                    && h.proven_count() >= 1
                    && v.proven_count() >= 1
                    && !h.is_disrupted()
                    && !v.is_disrupted()
            },
        )
        .await;
        let pixels_a = last_pixels;
        let pre_host_proven = host_io.proven_count();
        let pre_viewer_proven = viewer_io.proven_count();

        // Phase 2: Bidirectional host UDP blackhole + Pattern B (192, 48) static transition.
        let blackhole = root.join("udp-blackhole");
        let tmp_bh = root.join("udp-blackhole.tmp");
        fs::write(&tmp_bh, json!({ "drop_addr": host_peer_addr }).to_string()).unwrap();
        fs::rename(&tmp_bh, &blackhole).unwrap();
        let bh_wait = Instant::now() + Duration::from_secs(5);
        while !read_server_events(&root)
            .iter()
            .any(|e| e["event"] == "udp_blackhole_started")
        {
            assert!(Instant::now() < bh_wait, "timed out waiting for udp_blackhole_started");
            time::sleep(Duration::from_millis(25)).await;
        }
        let outage_start = Instant::now();

        // Send Pattern B across GOP=4 boundary while blackholed, then go completely static!
        encode_pattern(
            &mut encoder,
            &mut yuv,
            format.stride[0],
            192,
            48,
            &mut pts,
            &mut seq,
            8,
            &host_egress,
            host_epoch,
        );
        pump_until(
            Duration::from_secs(20),
            &mut host_io,
            &mut host_stream,
            &mut viewer_io,
            &mut viewer_stream,
            &mut decoder,
            &mut last_pixels,
            &mut refresh_requests,
            |h, v, px| {
                // Pattern A must stay retained while blackholed!
                assert!(
                    px[0].abs_diff(48) < 12 && px[1].abs_diff(192) < 12,
                    "unexpected pixel change during blackhole: {px:?}"
                );
                h.is_disrupted() && v.is_disrupted()
            },
        )
        .await;
        time::sleep(Duration::from_secs(1)).await;
        fs::remove_file(&blackhole).unwrap();
        let restore_wait = Instant::now() + Duration::from_secs(5);
        let restored = loop {
            if let Some(ev) = read_server_events(&root)
                .into_iter()
                .find(|e| e["event"] == "udp_blackhole_restored")
            {
                break ev;
            }
            assert!(Instant::now() < restore_wait, "timed out waiting for udp_blackhole_restored");
            time::sleep(Duration::from_millis(25)).await;
        };
        let outage_seconds = outage_start.elapsed().as_secs_f64();
        let h2r_dropped = restored["host_to_relay_dropped"].as_u64().unwrap();
        let r2h_dropped = restored["relay_to_host_dropped"].as_u64().unwrap();
        assert!(h2r_dropped > 0 && r2h_dropped > 0, "expected bidirectional drops: {restored}");

        // Wait for static Pattern B to decode on the same decoder + both sides to clear disruption!
        pump_until(
            Duration::from_secs(25),
            &mut host_io,
            &mut host_stream,
            &mut viewer_io,
            &mut viewer_stream,
            &mut decoder,
            &mut last_pixels,
            &mut refresh_requests,
            |h, v, px| {
                px[0].abs_diff(192) < 12
                    && px[1].abs_diff(48) < 12
                    && !h.is_disrupted()
                    && !v.is_disrupted()
                    && h.proven_count() > pre_host_proven
                    && v.proven_count() > pre_viewer_proven
            },
        )
        .await;
        let pixels_b = last_pixels;
        let post_host_proven = host_io.proven_count();
        let post_viewer_proven = viewer_io.proven_count();

        // Phase 3: Real live local socket replacement (LegControl::rebind) + Pattern C (80, 220).
        let new_socket = UdpSocket::bind("127.0.0.1:0").unwrap();
        let new_local_port = new_socket.local_addr().unwrap().port();
        assert_ne!(new_local_port, host_local_port);
        host_leg.rebind(new_socket).unwrap();
        encode_pattern(
            &mut encoder,
            &mut yuv,
            format.stride[0],
            80,
            220,
            &mut pts,
            &mut seq,
            4,
            &host_egress,
            host_epoch,
        );
        let new_peer_str = format!("127.0.0.1:{new_local_port}");
        pump_until(
            Duration::from_secs(15),
            &mut host_io,
            &mut host_stream,
            &mut viewer_io,
            &mut viewer_stream,
            &mut decoder,
            &mut last_pixels,
            &mut refresh_requests,
            |_h, _v, px| {
                px[0].abs_diff(80) < 12
                    && px[1].abs_diff(220) < 12
                    && read_server_events(&root)
                        .iter()
                        .any(|e| e["event"] == "udp_peer_seen" && e["peer"] == new_peer_str)
            },
        )
        .await;
        let pixels_c = last_pixels;
        assert_eq!(host_leg.stable_id(), host_leg_id);
        assert_eq!(viewer_leg.stable_id(), viewer_leg_id);
        assert_eq!(refresh_requests, 0, "recovery must not emit refresh requests");

        // Phase 4: Host authority revocation under load (< 250 ms latency bound).
        let revoke_t0 = Instant::now();
        host_stop.retire();
        let host_exit = time::timeout(Duration::from_secs(2), async {
            loop {
                if host_io.advance(&mut host_stream).is_err() {
                    return;
                }
                if host_io.next_event(&mut host_stream).await.is_err() {
                    return;
                }
            }
        })
        .await;
        assert!(host_exit.is_ok(), "host DesktopIo did not exit after revocation");
        let host_revoke_ms = revoke_t0.elapsed().as_secs_f64() * 1000.0;
        assert!(host_leg.is_closed(), "host QUIC leg must close on revocation");
        assert!(
            host_revoke_ms < 250.0,
            "host revocation latency {host_revoke_ms:.2}ms exceeded 250ms"
        );

        // Subsequent video submission after revocation must be refused.
        pts += 100;
        if let Ok(output) = encoder.encode(EncodeInput::YUV(&yuv), pts, 0, false) {
            if let Ok(record) = output.recovery {
                seq += 1;
                assert!(host_egress.try_video(host_epoch, seq, &record).is_err());
            }
        }

        // Viewer observes stream close cleanly with zero reconnects.
        let viewer_exit = time::timeout(Duration::from_secs(5), async {
            loop {
                if viewer_io.advance(&mut viewer_stream).is_err() {
                    return;
                }
                if viewer_io.next_event(&mut viewer_stream).await.is_err() {
                    return;
                }
            }
        })
        .await;
        assert!(viewer_exit.is_ok(), "viewer DesktopIo did not exit on host close");
        let viewer_close_ms = revoke_t0.elapsed().as_secs_f64() * 1000.0;

        let migrated_event = read_server_events(&root)
            .into_iter()
            .find(|e| e["event"] == "udp_peer_seen" && e["peer"] == new_peer_str)
            .unwrap();
        let negotiated = read_server_events(&root)
            .into_iter()
            .find(|e| e["event"] == "negotiated")
            .unwrap();
        assert_eq!(negotiated["peer_features"].as_u64(), Some(0x11));

        json!({
            "purpose": "desktop",
            "negotiated_peer_features": 0x11,
            "host_leg_id": host_leg_id,
            "viewer_leg_id": viewer_leg_id,
            "refresh_requests": refresh_requests,
            "phase1_pixels_a": pixels_a,
            "phase2_outage_seconds": (outage_seconds * 1000.0).round() / 1000.0,
            "phase2_host_to_relay_dropped": h2r_dropped,
            "phase2_relay_to_host_dropped": r2h_dropped,
            "phase2_pixels_b": pixels_b,
            "phase2_host_proven_total": post_host_proven,
            "phase2_viewer_proven_total": post_viewer_proven,
            "phase3_old_host_port": host_local_port,
            "phase3_new_host_port": new_local_port,
            "phase3_migrated_upstream": migrated_event["upstream"],
            "phase3_pixels_c": pixels_c,
            "phase4_host_revoke_ms": (host_revoke_ms * 100.0).round() / 100.0,
            "phase4_viewer_close_ms": (viewer_close_ms * 100.0).round() / 100.0,
        })
    });

    if let Some(evidence_path) = env::var_os("NATIVE_V1_EVIDENCE_FILE") {
        fs::write(evidence_path, serde_json::to_string_pretty(&result).unwrap()).unwrap();
    }
    println!("{}", serde_json::to_string_pretty(&result).unwrap());
}
