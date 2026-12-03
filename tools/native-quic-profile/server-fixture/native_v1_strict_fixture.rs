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
    fs::{self, DirBuilder, OpenOptions},
    future::Future,
    io::Write,
    net::SocketAddr,
    os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
    time::Duration,
};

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
                "address": relay_address.to_string(),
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
        }),
    )?;
    fs::rename(profile_tmp, root.join("profile.json"))?;
    relay
        .run(run_control(&root, &encoded_issuer, address, control))
        .await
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
