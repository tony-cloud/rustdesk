use crate::{
    broker::{self, Broker},
    tickets::{Connector, Listener, Publish},
    Dial, Grant,
};
use std::{
    collections::HashMap,
    io,
    sync::{Arc, Mutex, OnceLock},
    time::Duration,
};
use tokio::{
    sync::{mpsc, watch},
    time::timeout,
};
use usb_tunnel_proto::{Platform, StreamProvider, StreamRole};
use usb_tunnel_proxy::session::{self, SessionConfig};

mod ui;
use ui::{Request, Status};

struct Entry {
    requests: mpsc::Sender<Request>,
    status: Arc<Mutex<Status>>,
}

fn registry() -> &'static Mutex<HashMap<String, Arc<Entry>>> {
    static REGISTRY: OnceLock<Mutex<HashMap<String, Arc<Entry>>>> = OnceLock::new();
    REGISTRY.get_or_init(Default::default)
}

/// Kept by the authenticated desktop connection for exactly one login round.
pub struct Parent {
    key: String,
    revoke: watch::Sender<bool>,
    connector: Option<Arc<Connector>>,
}

impl Drop for Parent {
    fn drop(&mut self) {
        self.revoke.send_replace(true);
        registry().lock().unwrap().remove(&self.key);
    }
}

impl Parent {
    pub fn grant(&self, grant: Grant) -> io::Result<()> {
        self.connector
            .as_ref()
            .ok_or_else(unavailable)?
            .grant(grant)
    }
}

fn unavailable() -> io::Error {
    io::Error::new(io::ErrorKind::NotConnected, "USB sharing is unavailable")
}

pub async fn available() -> bool {
    // Driver probes can outlast the login budget. Check both directions in run().
    matches!(
        timeout(Duration::from_millis(300), broker::ping()).await,
        Ok(Ok(()))
    )
}

pub fn viewer(key: String, peer: String, dial: Arc<dyn Dial>) -> io::Result<Parent> {
    let (revoke, stop) = watch::channel(false);
    let provider = Arc::new(Connector::new(dial, stop));
    launch(key, revoke, Some(provider.clone()), peer, provider)
}

pub fn host(key: String, peer: String, publish: Publish) -> io::Result<Parent> {
    let (revoke, stop) = watch::channel(false);
    let provider = Arc::new(Listener {
        peer: peer.clone(),
        publish,
        revoked: stop,
    });
    launch(key, revoke, None, peer, provider)
}

fn launch(
    key: String,
    revoke: watch::Sender<bool>,
    connector: Option<Arc<Connector>>,
    peer: String,
    provider: Arc<dyn StreamProvider>,
) -> io::Result<Parent> {
    let (requests, queue) = mpsc::channel(16);
    let status = Arc::new(Mutex::new(Status::new(peer.clone(), &key)));
    {
        let mut sessions = registry().lock().unwrap();
        if key.is_empty()
            || sessions.contains_key(&key)
            || peer.is_empty()
            || peer.len() > 256
            || peer.chars().any(char::is_control)
        {
            return Err(unavailable());
        }
        sessions.insert(
            key.clone(),
            Arc::new(Entry {
                requests,
                status: status.clone(),
            }),
        );
    }
    let dialer = connector.is_some();
    let parent = Parent {
        key,
        revoke: revoke.clone(),
        connector,
    };
    let stop = revoke.subscribe();
    tokio::spawn(async move {
        let result = run(peer, provider, dialer, stop, queue, status.clone()).await;
        revoke.send_replace(true);
        finish(&mut status.lock().unwrap(), result);
    });
    Ok(parent)
}

fn finish(state: &mut Status, result: io::Result<()>) {
    let was_available = state.available;
    *state = Status::default();
    if let (true, Err(error)) = (was_available, result) {
        state.error = error.to_string();
    }
}

async fn run(
    peer: String,
    provider: Arc<dyn StreamProvider>,
    dialer: bool,
    mut stop: watch::Receiver<bool>,
    requests: mpsc::Receiver<Request>,
    status: Arc<Mutex<Status>>,
) -> io::Result<()> {
    let setup = async {
        let (export, import) = broker::capabilities().await?;
        if !export && !import {
            return Err(unavailable());
        }
        let control = if dialer {
            provider.open(StreamRole::Control).await?
        } else {
            provider.accept(StreamRole::Control).await?
        };
        Ok::<_, io::Error>((control, export, import))
    };
    let (control, export, import) = tokio::select! {
        biased;
        _ = stop.changed() => return Ok(()),
        result = timeout(Duration::from_secs(10), setup) => result.map_err(|_| unavailable())??,
    };
    let broker = Arc::new(Broker::new(peer));
    let config = SessionConfig {
        dialer,
        #[cfg(target_os = "linux")]
        platform: Platform::Linux,
        #[cfg(target_os = "windows")]
        platform: Platform::Windows,
        #[cfg(target_os = "macos")]
        platform: Platform::MacOS,
        export,
        import,
        lz4: true,
    };
    let (session, events, task) = session::start(control, provider, broker.clone(), config);
    let result = tokio::select! {
        biased;
        _ = stop.changed() => Ok(()),
        result = ui::serve(&session, broker, dialer, requests, events, status) => result,
    };
    session.close();
    task.await.map_err(io::Error::other)??;
    result
}

#[derive(serde::Deserialize)]
struct Input {
    #[serde(default)]
    session: String,
    #[serde(flatten)]
    request: Request,
}

/// Callers resolve the key from their own live connection. It never comes from
/// the JSON payload, and a response never contains a ticket or a broker token.
pub fn dispatch(key: &str, request: &str) -> String {
    let entry = registry().lock().unwrap().get(key).cloned();
    let Some(entry) = entry else {
        return r#"{"available":false,"eligible":false}"#.to_owned();
    };
    let mut state = entry.status.lock().unwrap();
    // Opening the dialog sends List. Keep the session failure until desktop logout.
    if state.session.is_empty() {
        return serde_json::json!({
            "available": false,
            "eligible": false,
            "failed": !state.error.is_empty(),
            "error": state.error,
        })
        .to_string();
    }
    if request.len() > 1024 {
        state.error = "USB request too large".into();
    } else {
        match serde_json::from_str::<Input>(request) {
            Ok(Input {
                request: Request::Status,
                ..
            }) => {}
            // A dialog can outlive a reconnect that reuses the same device IDs.
            Ok(Input { session, request })
                if state.available
                    && (matches!(request, Request::List) || session == state.session) =>
            {
                if let Ok(slot) = entry.requests.try_reserve() {
                    // The dialog's initial List has no session and must show prior failures.
                    if session == state.session {
                        state.error.clear();
                    }
                    slot.send(request);
                } else {
                    state.error = "USB request queue is full or closed".into();
                }
            }
            _ => state.error = "Invalid or unavailable USB operation".into(),
        }
    }
    serde_json::to_string(&*state)
        .unwrap_or_else(|_| r#"{"available":false,"error":"Invalid USB status"}"#.into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Value;

    #[tokio::test]
    async fn login_round_owns_the_ui_slot_and_revokes_it_on_drop() {
        let key = "host:test";
        let register = || {
            host(
                key.into(),
                "viewer".into(),
                Arc::new(|_| Err(unavailable())),
            )
        };
        let status =
            || serde_json::from_str::<Value>(&dispatch(key, r#"{"op":"status"}"#)).unwrap();
        let parent = register().unwrap();
        assert!(register().is_err());
        assert_eq!(status()["eligible"], true);
        assert_eq!(status()["available"], false);

        let state = registry().lock().unwrap()[key].status.clone();
        finish(&mut state.lock().unwrap(), Err(unavailable()));
        assert_eq!(status()["failed"], false);
        drop(parent);

        let parent = register().unwrap();
        let state = registry().lock().unwrap()[key].status.clone();
        state.lock().unwrap().available = true;
        state.lock().unwrap().error = "USB share declined".into();
        let list = || serde_json::from_str::<Value>(&dispatch(key, r#"{"op":"list"}"#)).unwrap();
        let opened = list();
        assert_eq!(opened["error"], "USB share declined");
        assert_eq!(status()["error"], "USB share declined");
        let refresh = serde_json::json!({"op":"list", "session":opened["session"]});
        dispatch(key, &refresh.to_string());
        assert_eq!(status()["error"], "");

        finish(
            &mut state.lock().unwrap(),
            Err(io::Error::other("USB heartbeat timed out")),
        );
        for reply in [status(), list(), status()] {
            assert_eq!(reply["available"], false);
            assert_eq!(reply["failed"], true);
            assert_eq!(reply["error"], "USB heartbeat timed out");
        }
        drop(parent);
        assert_eq!(status()["eligible"], false);
        assert_eq!(status()["available"], false);
        assert_ne!(status()["failed"], true);
    }

    #[tokio::test]
    async fn an_old_dialog_cannot_confirm_a_new_logins_offer() {
        let register = |key: &str| {
            host(
                key.into(),
                "viewer".into(),
                Arc::new(|_| Err(unavailable())),
            )
            .unwrap()
        };
        let marker = |key| {
            serde_json::from_str::<Value>(&dispatch(key, r#"{"op":"status"}"#)).unwrap()["session"]
                .clone()
        };
        let first = register("host:first");
        let old = marker("host:first");
        drop(first);
        let key = "host:second";
        let _second = register(key);
        registry().lock().unwrap()[key]
            .status
            .lock()
            .unwrap()
            .available = true;
        let confirm = |session| {
            let request = serde_json::json!({"op":"confirm", "id":1, "generation":1,
                "warnings":1, "confirmed":true, "session":session});
            serde_json::from_str::<Value>(&dispatch(key, &request.to_string())).unwrap()
        };
        assert_ne!(confirm(old)["error"], "");
        assert_eq!(confirm(marker(key))["error"], "");
    }
}
