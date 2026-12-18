use hbb_common::{
    anyhow::Context,
    log,
    rendezvous_proto::{ConnType, TransportCapabilities},
    sodiumoxide::hex,
    ResultType,
};
use serde_json::{json, Value};
use std::{
    fs::{File, OpenOptions},
    io::Write,
    net::SocketAddr,
    os::unix::fs::OpenOptionsExt,
    path::Path,
    sync::{Mutex, OnceLock},
};

static EVENTS: OnceLock<Mutex<File>> = OnceLock::new();

pub fn open(path: &Path) -> ResultType<()> {
    let file = OpenOptions::new()
        .create_new(true)
        .append(true)
        .mode(0o600)
        .open(path)?;
    EVENTS
        .set(Mutex::new(file))
        .ok()
        .context("Strict fixture events already initialized")
}

pub fn registered(host_id: &str, service_features: u64, caps: &TransportCapabilities) {
    record(json!({
        "event": "registered",
        "id": host_id,
        "service_features": service_features,
        "peer_features": caps.peer_features,
        "purposes": caps.purposes.iter().map(|p| p.value()).collect::<Vec<_>>(),
    }));
}

pub fn control(event: &str, address: SocketAddr) {
    record(json!({"event": event, "address": address.to_string()}));
}

pub fn pairing(event: &str, attempt_id: &[u8], pairing_id: &[u8]) {
    record(json!({
        "event": event,
        "attempt_id": hex::encode(attempt_id),
        "pairing_id": hex::encode(pairing_id),
    }));
}

pub fn negotiated(
    attempt_id: &[u8],
    pairing_id: &[u8],
    purpose: ConnType,
    viewer_features: u64,
    peer_features: u64,
) {
    record(json!({
        "event": "negotiated",
        "attempt_id": hex::encode(attempt_id),
        "pairing_id": hex::encode(pairing_id),
        "purpose": purpose as i32,
        "viewer_features": viewer_features,
        "peer_features": peer_features,
    }));
}

pub fn udp_peer(peer: SocketAddr, upstream: SocketAddr) {
    record(json!({
        "event": "udp_peer_seen",
        "peer": peer.to_string(),
        "upstream": upstream.to_string(),
    }));
}

pub fn udp_impairment(
    event: &str,
    addr: SocketAddr,
    host_to_relay_dropped: u64,
    relay_to_host_dropped: u64,
) {
    record(json!({
        "event": event,
        "addr": addr.to_string(),
        "host_to_relay_dropped": host_to_relay_dropped,
        "relay_to_host_dropped": relay_to_host_dropped,
    }));
}

fn record(event: Value) {
    if let Some(file) = EVENTS.get() {
        let mut file = file.lock().unwrap();
        let line = format!("{event}\n");
        if let Err(error) = file.write_all(line.as_bytes()) {
            log::error!("Could not write strict fixture event: {error}");
        }
    }
}
