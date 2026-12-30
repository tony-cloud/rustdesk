use crate::BoxStream;
use rand::{rngs::OsRng, RngCore};
use std::{
    collections::HashMap,
    io,
    sync::{Arc, Mutex, OnceLock},
    time::Duration,
};
use tokio::{
    sync::{oneshot, watch},
    time::{timeout_at, Instant},
};
use usb_tunnel_proto::{StreamProvider, StreamRole};

const TTL: Duration = Duration::from_secs(10);
type Token = [u8; 32];
pub(crate) type Publish = Arc<dyn Fn(Grant) -> io::Result<()> + Send + Sync>;

pub struct Grant {
    pub ticket: Token,
    pub device_id: u64,
    pub generation: u32,
    pub peer_id: String,
}

impl Grant {
    pub fn role(&self) -> u32 {
        u32::from(self.device_id != 0)
    }

    pub fn direction(&self) -> u32 {
        match self.device_id {
            0 => 0,
            id if id & 1 == 1 => 1,
            _ => 2,
        }
    }

    pub fn valid(&self) -> bool {
        !self.peer_id.is_empty()
            && self.peer_id.len() <= 256
            && !self.peer_id.chars().any(char::is_control)
            && (self.device_id == 0) == (self.generation == 0)
            && self.ticket != [0; 32]
    }

    fn scope(&self) -> StreamRole {
        if self.device_id == 0 {
            StreamRole::Control
        } else {
            StreamRole::Data {
                device_id: self.device_id,
                generation: self.generation,
            }
        }
    }
}

#[async_trait::async_trait]
pub trait Dial: Send + Sync {
    async fn open(&self, grant: Grant) -> io::Result<BoxStream>;
}

fn denied() -> io::Error {
    io::Error::new(
        io::ErrorKind::PermissionDenied,
        "Invalid or expired USB grant",
    )
}

struct Claim {
    peer: String,
    role: StreamRole,
    expires: Instant,
    revoked: watch::Receiver<bool>,
    stream: oneshot::Sender<BoxStream>,
}

fn claims() -> &'static Mutex<HashMap<Token, Claim>> {
    static CLAIMS: OnceLock<Mutex<HashMap<Token, Claim>>> = OnceLock::new();
    CLAIMS.get_or_init(Default::default)
}

// Also revoke an unused ticket if the core cancels setup before its deadline.
struct Pending(Token);

impl Drop for Pending {
    fn drop(&mut self) {
        claims().lock().unwrap().remove(&self.0);
    }
}

/// The ticket selects exactly one waiting parent, including when several
/// authenticated desktop connections have the same peer ID.
pub fn redeem(grant: Grant, stream: BoxStream) -> io::Result<()> {
    let claim = claims()
        .lock()
        .unwrap()
        .remove(&grant.ticket)
        .ok_or_else(denied)?;
    if !grant.valid()
        || claim.peer != grant.peer_id
        || claim.role != grant.scope()
        || claim.expires <= Instant::now()
        || *claim.revoked.borrow()
    {
        return Err(denied());
    }
    claim.stream.send(stream).map_err(|_| denied())
}

pub(crate) struct Listener {
    pub peer: String,
    pub publish: Publish,
    pub revoked: watch::Receiver<bool>,
}

#[async_trait::async_trait]
impl StreamProvider for Listener {
    async fn open(&self, _: StreamRole) -> io::Result<BoxStream> {
        Err(denied())
    }

    // The core calls accept(Data) only after both sides approve this generation.
    async fn accept(&self, role: StreamRole) -> io::Result<BoxStream> {
        if *self.revoked.borrow() {
            return Err(denied());
        }
        let (device_id, generation) = match role {
            StreamRole::Control => (0, 0),
            StreamRole::Data {
                device_id,
                generation,
            } => (device_id, generation),
        };
        let mut ticket = [0; 32];
        OsRng
            .try_fill_bytes(&mut ticket)
            .map_err(io::Error::other)?;
        let grant = Grant {
            ticket,
            peer_id: self.peer.clone(),
            device_id,
            generation,
        };
        let expires = Instant::now() + TTL;
        let (stream, incoming) = oneshot::channel();
        {
            let mut entries = claims().lock().unwrap();
            if !grant.valid() || entries.len() >= 1024 || entries.contains_key(&ticket) {
                return Err(denied());
            }
            entries.insert(
                ticket,
                Claim {
                    peer: self.peer.clone(),
                    role,
                    expires,
                    revoked: self.revoked.clone(),
                    stream,
                },
            );
        }
        let _pending = Pending(ticket);
        (self.publish)(grant)?;
        timeout_at(expires, incoming)
            .await
            .map_err(|_| denied())?
            .map_err(|_| denied())
    }
}

pub(crate) struct Connector {
    dial: Arc<dyn Dial>,
    revoked: watch::Receiver<bool>,
    grants: Mutex<HashMap<StreamRole, (Instant, Grant)>>,
    changed: watch::Sender<()>,
}

impl Connector {
    pub fn new(dial: Arc<dyn Dial>, revoked: watch::Receiver<bool>) -> Self {
        Self {
            dial,
            revoked,
            grants: Mutex::default(),
            changed: watch::channel(()).0,
        }
    }

    // Desktop and control records can arrive in either order. A grant by itself
    // cannot trigger a dial. The core must independently request that exact role.
    pub fn grant(&self, grant: Grant) -> io::Result<()> {
        if !grant.valid() || *self.revoked.borrow() {
            return Err(denied());
        }
        let mut entries = self.grants.lock().unwrap();
        let now = Instant::now();
        entries.retain(|_, (expiry, _)| *expiry > now);
        if entries.len() >= 33 || entries.contains_key(&grant.scope()) {
            return Err(denied());
        }
        entries.insert(grant.scope(), (now + TTL, grant));
        self.changed.send_replace(());
        Ok(())
    }
}

#[async_trait::async_trait]
impl StreamProvider for Connector {
    async fn open(&self, role: StreamRole) -> io::Result<BoxStream> {
        let mut changed = self.changed.subscribe();
        let mut revoked = self.revoked.clone();
        loop {
            if *revoked.borrow() {
                return Err(denied());
            }
            let pending = self.grants.lock().unwrap().remove(&role);
            if let Some((expires, grant)) = pending {
                if expires <= Instant::now() {
                    return Err(denied());
                }
                return tokio::select! {
                    _ = revoked.changed() => Err(denied()),
                    result = timeout_at(expires, self.dial.open(grant)) => result.map_err(|_| denied())?,
                };
            }
            tokio::select! {
                _ = revoked.changed() => return Err(denied()),
                _ = changed.changed() => {}
            }
        }
    }

    async fn accept(&self, _: StreamRole) -> io::Result<BoxStream> {
        Err(denied())
    }
}

#[cfg(test)]
mod tests;
