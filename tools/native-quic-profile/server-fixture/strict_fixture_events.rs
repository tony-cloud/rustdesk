use hbb_common::{anyhow::Context, log, sodiumoxide::hex, ResultType};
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

pub fn registered(host_id: &str) {
    record(json!({"event": "registered", "id": host_id}));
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

fn record(event: Value) {
    if let Some(file) = EVENTS.get() {
        let mut file = file.lock().unwrap();
        let line = format!("{event}\n");
        if let Err(error) = file.write_all(line.as_bytes()) {
            log::error!("Could not write strict fixture event: {error}");
        }
    }
}
