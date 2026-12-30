use super::{Data, UnboundedSender};
use std::{
    collections::HashMap,
    sync::{mpsc, Mutex},
};

pub(super) const UNAVAILABLE: &str = r#"{"available":false}"#;
const MAX_JSON: usize = 64 * 1024;

struct Pending {
    channel: UnboundedSender<Data>,
    result: mpsc::Sender<String>,
}

lazy_static::lazy_static! {
    static ref PENDING: Mutex<HashMap<u64, Pending>> = Default::default();
}

#[cfg(feature = "flutter")]
fn desktop(id: i32) -> Option<UnboundedSender<Data>> {
    let clients = super::CLIENTS.read().unwrap();
    let client = clients.get(&id)?;
    if !client.authorized
        || client.disconnected
        || client.is_file_transfer
        || client.is_view_camera
        || client.is_terminal
        || !client.port_forward.is_empty()
    {
        return None;
    }
    #[cfg(target_os = "linux")]
    if client.hardware_kvm.is_some() {
        return None;
    }
    #[cfg(feature = "transport-v1")]
    let super::ClientSender::Legacy(channel) = &client.tx else {
        return None;
    };
    #[cfg(not(feature = "transport-v1"))]
    let channel = &client.tx;
    Some(channel.clone())
}

// Called on an FRB worker. Only the local dispatch acknowledgement waits on this channel.
#[cfg(feature = "flutter")]
pub(crate) fn usb_request(id: i32, request: String) -> String {
    let Some(channel) = desktop(id).filter(|_| request.len() <= MAX_JSON) else {
        return UNAVAILABLE.to_owned();
    };
    dispatch(&channel, request)
        .filter(|_| desktop(id).is_some_and(|current| current.same_channel(&channel)))
        .unwrap_or_else(|| UNAVAILABLE.to_owned())
}

#[cfg(any(feature = "flutter", test))]
fn dispatch(channel: &UnboundedSender<Data>, request: String) -> Option<String> {
    use std::{
        sync::atomic::{AtomicU64, Ordering},
        time::Duration,
    };

    const MAX_PENDING: usize = 32;
    static NEXT: AtomicU64 = AtomicU64::new(1);
    let nonce = NEXT.fetch_add(1, Ordering::Relaxed);
    let (result, receiver) = mpsc::channel();
    {
        let mut pending = PENDING.lock().unwrap();
        if pending.len() >= MAX_PENDING {
            return None;
        }
        pending.insert(
            nonce,
            Pending {
                channel: channel.clone(),
                result,
            },
        );
    }
    let reply = channel
        .send(Data::UsbRequest { nonce, request })
        .ok()
        .and_then(|()| receiver.recv_timeout(Duration::from_secs(3)).ok());
    PENDING.lock().unwrap().remove(&nonce);
    reply
}

pub(super) fn pending(channel: &UnboundedSender<Data>, nonce: u64) -> bool {
    PENDING
        .lock()
        .unwrap()
        .get(&nonce)
        .is_some_and(|call| call.channel.same_channel(channel))
}

pub(super) fn reply(channel: &UnboundedSender<Data>, nonce: u64, response: String) {
    let mut pending = PENDING.lock().unwrap();
    let std::collections::hash_map::Entry::Occupied(call) = pending.entry(nonce) else {
        return;
    };
    if !call.get().channel.same_channel(channel) {
        return;
    }
    let call = call.remove();
    if response.len() <= MAX_JSON && call.result.send(response).is_err() {
        hbb_common::log::trace!("USB connection manager request expired");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hbb_common::tokio::sync::mpsc::unbounded_channel;

    #[test]
    fn usb_status_accepts_only_the_requesting_connection() {
        let (desktop, mut requests) = unbounded_channel();
        let (other, _other_requests) = unbounded_channel();
        let caller = desktop.clone();
        let result = std::thread::spawn(move || dispatch(&caller, r#"{"op":"status"}"#.into()));
        let Some(Data::UsbRequest { nonce, .. }) = requests.blocking_recv() else {
            panic!("Missing USB status request");
        };
        reply(&other, nonce, UNAVAILABLE.to_owned());
        let status = r#"{"available":true}"#;
        reply(&desktop, nonce, status.to_owned());
        assert_eq!(result.join().unwrap().as_deref(), Some(status));
    }
}
