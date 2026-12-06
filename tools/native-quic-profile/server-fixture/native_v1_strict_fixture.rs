use base64::{engine::general_purpose::STANDARD, Engine};
use hbbs::{common, strict_fixture_events};
use hbb_common::{
    anyhow::{anyhow, ensure, Context},
    sodiumoxide::{self, crypto::sign},
    tokio, ResultType,
};
use rcgen::{
    BasicConstraints, CertificateParams, DnType, ExtendedKeyUsagePurpose, IsCa, KeyPair,
    KeyUsagePurpose,
};
use serde_derive::Deserialize;
use serde_json::{json, Value};
use std::{
    collections::HashMap,
    fs::{self, DirBuilder, OpenOptions},
    future::Future,
    io::Write,
    net::SocketAddr,
    os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc, Mutex,
    },
    time::Duration,
};
use hbb_common::tokio::net::UdpSocket;

#[allow(dead_code)]
#[path = "../src/relay_server.rs"]
mod relay_server;

const AUTHORITY: &str = "native-v1-fixture-control";
const RELAY: &str = "native-v1-fixture-relay";
const TLS_NAME: &str = "localhost";
const LOOPBACK: &str = "127.0.0.1:0";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Enrollment {
    id: String,
    public_key: String,
}

fn main() -> ResultType<()> {
    let root = std::env::var_os("NATIVE_V1_FIXTURE_ROOT")
        .map(PathBuf::from)
        .context("Set NATIVE_V1_FIXTURE_ROOT to the private fixture directory")?;
    let metadata = fs::symlink_metadata(&root)?;
    ensure!(
        metadata.is_dir() && metadata.permissions().mode() & 0o7777 == 0o700,
        "The fixture root must be a private mode 0700 directory"
    );
    let root = root.canonicalize()?;
    ensure!(
        !root.join("profile.json").try_exists()?,
        "Use a fresh fixture root for every run"
    );
    let enrollment_path = root.join("enrollment.json");
    let metadata = fs::symlink_metadata(&enrollment_path)?;
    ensure!(
        metadata.is_file() && metadata.len() <= 4096,
        "Expected a small regular enrollment.json file"
    );
    let enrollment = serde_json::from_slice(&fs::read(enrollment_path)?)?;
    let private = root.join("server-material");
    DirBuilder::new().mode(0o700).create(&private)?;
    std::env::set_var("HBBS_TRANSPORT_V1_CONFIG", private.join("hbbs.json"));
    std::env::set_var("HBBR_TRANSPORT_V1_CONFIG", private.join("hbbr.json"));
    std::env::set_var("LOGGED_IN_ONLY", "N");
    let _logger = flexi_logger::Logger::try_with_str("info")?.start()?;
    strict_fixture_events::open(&root.join("server-events.jsonl"))?;
    run(root, private, enrollment)
}

#[tokio::main(flavor = "current_thread")]
async fn run(root: PathBuf, private: PathBuf, enrollment: Enrollment) -> ResultType<()> {
    sodiumoxide::init().map_err(|_| anyhow!("Could not initialize fixture signing"))?;
    let (issuer, issuer_secret) = sign::gen_keypair();
    let issuer = STANDARD.encode(issuer.as_ref());
    let ca_pem = write_tls_identity(&private)?;
    write_json(
        &private.join("hbbr.json"),
        &json!({
            "listen": LOOPBACK,
            "authority_id": RELAY,
            "issuer_id": AUTHORITY,
            "issuer_public_key": issuer,
            "tls_cert_chain_pem": "listener.pem",
            "tls_private_key_pem": "listener-key.pem",
        }),
    )?;
    let (relay_address, relay) = relay_server::bind_fixture_relay(&issuer).await?;
    let udp_proxy = std::env::var("NATIVE_V1_UDP_PROXY").is_ok_and(|value| value == "1");
    let (advertised_relay, proxy_socket) = if udp_proxy {
        let socket = Arc::new(UdpSocket::bind(LOOPBACK).await?);
        (socket.local_addr()?, Some(socket))
    } else {
        (relay_address, None)
    };
    write_json(
        &private.join("hbbs.json"),
        &json!({
            "listen": LOOPBACK,
            "authority_id": AUTHORITY,
            "tls_cert_chain_pem": "listener.pem",
            "tls_private_key_pem": "listener-key.pem",
            "host_keys": { (enrollment.id): enrollment.public_key },
            "relay": {
                "authority_id": RELAY,
                "tls_name": TLS_NAME,
                "address": advertised_relay.to_string(),
            },
        }),
    )?;
    let encoded_issuer = STANDARD.encode(issuer_secret.as_ref());
    let (address, control) = hbbs::bind_fixture_control(&encoded_issuer, None).await?;
    let profile_tmp = root.join("profile.json.tmp");
    relay.wait_until_ready().await?;
    write_json(
        &profile_tmp,
        &json!({
            "control_url": format!("wss://{TLS_NAME}:{}/ws/transport-v1", address.port()),
            "authority_id": AUTHORITY,
            "key": issuer,
            "ca_pem": ca_pem,
            "relay_address": advertised_relay.to_string(),
            "real_relay_address": relay_address.to_string(),
        }),
    )?;
    fs::rename(profile_tmp, root.join("profile.json"))?;
    let proxy = async {
        if let Some(front) = proxy_socket {
            run_udp_proxy(root.clone(), front, relay_address).await
        } else {
            std::future::pending().await
        }
    };
    relay
        .run(async {
            tokio::select! {
                result = run_control(&root, &encoded_issuer, address, control) => result,
                result = proxy => result,
            }
        })
        .await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct BlackholeDirective {
    drop_addr: SocketAddr,
}

struct BlackholeState {
    drop_addr: Mutex<Option<SocketAddr>>,
    host_to_relay_dropped: AtomicU64,
    relay_to_host_dropped: AtomicU64,
}

impl BlackholeState {
    fn new() -> Self {
        Self {
            drop_addr: Mutex::new(None),
            host_to_relay_dropped: AtomicU64::new(0),
            relay_to_host_dropped: AtomicU64::new(0),
        }
    }

    fn is_dropped(&self, addr: SocketAddr) -> bool {
        *self.drop_addr.lock().unwrap() == Some(addr)
    }
}

async fn run_udp_proxy(
    root: PathBuf,
    front: Arc<UdpSocket>,
    upstream_target: SocketAddr,
) -> ResultType<()> {
    const MAX_PEERS: usize = 16;
    let state = Arc::new(BlackholeState::new());
    let watcher_state = state.clone();
    let marker = root.join("udp-blackhole");
    tokio::spawn(async move {
        let mut active: Option<SocketAddr> = None;
        loop {
            let next = match fs::read(&marker) {
                Ok(bytes) => serde_json::from_slice::<BlackholeDirective>(&bytes)
                    .ok()
                    .map(|directive| directive.drop_addr),
                Err(_) => None,
            };
            if next != active {
                if let Some(prev) = active {
                    let h2r = watcher_state
                        .host_to_relay_dropped
                        .swap(0, Ordering::SeqCst);
                    let r2h = watcher_state
                        .relay_to_host_dropped
                        .swap(0, Ordering::SeqCst);
                    strict_fixture_events::udp_impairment("udp_blackhole_restored", prev, h2r, r2h);
                }
                *watcher_state.drop_addr.lock().unwrap() = next;
                if let Some(addr) = next {
                    watcher_state
                        .host_to_relay_dropped
                        .store(0, Ordering::SeqCst);
                    watcher_state
                        .relay_to_host_dropped
                        .store(0, Ordering::SeqCst);
                    strict_fixture_events::udp_impairment("udp_blackhole_started", addr, 0, 0);
                }
                active = next;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    });

    let mut peers: HashMap<SocketAddr, Arc<UdpSocket>> = HashMap::new();
    let mut buf = vec![0u8; 65535];
    loop {
        let (len, peer) = front.recv_from(&mut buf).await?;
        let upstream = if let Some(sock) = peers.get(&peer) {
            sock.clone()
        } else {
            ensure!(
                peers.len() < MAX_PEERS,
                "UDP impairment forwarder exceeded peer limit"
            );
            let sock = Arc::new(UdpSocket::bind(LOOPBACK).await?);
            sock.connect(upstream_target).await?;
            strict_fixture_events::udp_peer(peer, sock.local_addr()?);
            let recv_sock = sock.clone();
            let front_tx = front.clone();
            let back_state = state.clone();
            tokio::spawn(async move {
                let mut reply = vec![0u8; 65535];
                while let Ok(n) = recv_sock.recv(&mut reply).await {
                    if back_state.is_dropped(peer) {
                        back_state
                            .relay_to_host_dropped
                            .fetch_add(1, Ordering::SeqCst);
                        continue;
                    }
                    if front_tx.send_to(&reply[..n], peer).await.is_err() {
                        break;
                    }
                }
            });
            peers.insert(peer, sock.clone());
            sock
        };
        if state.is_dropped(peer) {
            state.host_to_relay_dropped.fetch_add(1, Ordering::SeqCst);
            continue;
        }
        let _ = upstream.send(&buf[..len]).await;
    }
}

async fn run_control(
    root: &Path,
    issuer: &str,
    address: SocketAddr,
    control: impl Future<Output = ResultType<()>>,
) -> ResultType<()> {
    let stop = root.join("stop-control");
    tokio::select! {
        result = control => return result,
        result = wait_for_marker(&stop) => result?,
    }
    // Cancelling Listener::run drops its socket and aborts the WSS tasks it owns.
    strict_fixture_events::control("control_stopped", address);
    wait_for_marker(&root.join("restart-control")).await?;
    let (restarted, control) = hbbs::bind_fixture_control(issuer, Some(address)).await?;
    ensure!(restarted == address, "Strict control address changed on restart");
    strict_fixture_events::control("control_restarted", restarted);
    control.await
}

async fn wait_for_marker(path: &Path) -> ResultType<()> {
    while !path.try_exists()? {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    Ok(())
}

fn write_tls_identity(private: &Path) -> ResultType<String> {
    let ca_key = KeyPair::generate()?;
    let mut ca = CertificateParams::default();
    ca.distinguished_name
        .push(DnType::CommonName, "Native Transport V1 fixture CA");
    ca.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    ca.key_usages = vec![KeyUsagePurpose::KeyCertSign];
    let ca = ca.self_signed(&ca_key)?;
    let leaf_key = KeyPair::generate()?;
    let mut leaf = CertificateParams::new(vec![TLS_NAME.to_owned()])?;
    leaf.distinguished_name.push(DnType::CommonName, TLS_NAME);
    leaf.key_usages = vec![KeyUsagePurpose::DigitalSignature];
    leaf.extended_key_usages = vec![ExtendedKeyUsagePurpose::ServerAuth];
    let leaf = leaf.signed_by(&leaf_key, &ca, &ca_key)?;
    write_new(&private.join("listener.pem"), leaf.pem().as_bytes())?;
    write_new(
        &private.join("listener-key.pem"),
        leaf_key.serialize_pem().as_bytes(),
    )?;
    Ok(ca.pem())
}

fn write_json(path: &Path, value: &Value) -> ResultType<()> {
    write_new(path, &serde_json::to_vec(value)?)
}

fn write_new(path: &Path, bytes: &[u8]) -> ResultType<()> {
    OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)?
        .write_all(bytes)?;
    Ok(())
}
