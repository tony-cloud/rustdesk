#![allow(dead_code)]

use super::{Connection, ConnectionTmpl, Data};
use crate::transport_v1::{
    authority::{
        subscribe_desktop, subscribe_files, AuthorityCheck, AuthorityError, AuthorityLease,
        AuthorityReservation, AuthorityScope, AuthorityTerminalGuard, MissingPublisher,
        ProfileFingerprint,
    },
    policy::Purpose,
};
use hbb_common::{
    anyhow::{anyhow, ensure},
    bail,
    bytes::Bytes,
    bytes_codec::BytesCodec,
    futures::{SinkExt, StreamExt},
    tokio::{
        self,
        io::{AsyncRead, AsyncReadExt, AsyncWrite, ReadHalf, WriteHalf},
        sync::{oneshot, watch, OwnedSemaphorePermit},
        time::{timeout, Instant},
    },
    tokio_util::codec::{Framed, FramedParts, FramedWrite},
    ResultType,
};
use serde_derive::{Deserialize, Serialize};
use std::{
    future::{poll_fn, ready, Future},
    net::SocketAddr,
    num::NonZeroU64,
    sync::Arc,
    task::Poll,
    time::Duration,
};

const RESPONSE: Duration = Duration::from_secs(1);
const FRAME_BYTES: usize = 4096;

#[derive(Serialize, Deserialize)]
enum RefusalReason {
    SystemRouteAndTrust,
    ManagedPolicy,
}

impl From<MissingPublisher> for RefusalReason {
    fn from(missing: MissingPublisher) -> Self {
        match missing {
            MissingPublisher::SystemRouteAndTrust => Self::SystemRouteAndTrust,
            MissingPublisher::ManagedPolicy => Self::ManagedPolicy,
        }
    }
}

impl From<RefusalReason> for MissingPublisher {
    fn from(reason: RefusalReason) -> Self {
        match reason {
            RefusalReason::SystemRouteAndTrust => Self::SystemRouteAndTrust,
            RefusalReason::ManagedPolicy => Self::ManagedPolicy,
        }
    }
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "record", deny_unknown_fields)]
enum Record {
    SubscribeV1 {
        target: String,
        purpose: u8,
        relay: SocketAddr,
        // SocketAddr's text encoding includes the IPv6 scope ID but omits the flow label.
        flowinfo: u32,
        profile_fingerprint: [u8; 32],
    },
    GrantedV1 {
        scope_fingerprint: [u8; 32],
        generation: NonZeroU64,
    },
    RefusedV1 {
        scope_fingerprint: [u8; 32],
        reason: RefusalReason,
    },
    ConfirmV1 {
        generation: NonZeroU64,
    },
    CurrentV1 {
        generation: NonZeroU64,
    },
}

impl Record {
    fn bytes(&self) -> ResultType<Bytes> {
        let bytes = serde_json::to_vec(self)?;
        ensure!(bytes.len() <= FRAME_BYTES, "Oversized authority record");
        Ok(bytes.into())
    }

    fn into_scope(self) -> ResultType<AuthorityScope> {
        let Self::SubscribeV1 {
            target,
            purpose,
            mut relay,
            flowinfo,
            profile_fingerprint,
        } = self
        else {
            bail!("Expected an authority subscription");
        };
        match &mut relay {
            SocketAddr::V6(addr) => addr.set_flowinfo(flowinfo),
            SocketAddr::V4(_) => ensure!(flowinfo == 0, "Invalid IPv4 flow label"),
        }
        let purpose = match purpose {
            1 => Purpose::Desktop,
            2 => Purpose::Files,
            _ => bail!("Unsupported authority purpose"),
        };
        Ok(AuthorityScope::viewer(
            target,
            purpose,
            relay,
            ProfileFingerprint(profile_fingerprint),
        )?)
    }
}

type Reader<T> = Framed<ReadHalf<T>, BytesCodec>;

struct WatchPipe<T> {
    reader: Reader<T>,
    writer: FramedWrite<WriteHalf<T>, BytesCodec>,
    // Field order closes both halves before releasing capacity, including on task cancellation.
    _permit: Arc<OwnedSemaphorePermit>,
}

impl<T: AsyncRead + AsyncWrite + Unpin> WatchPipe<T> {
    fn new(pipe: ConnectionTmpl<T>, slot: &AuthorityReservation) -> ResultType<Self> {
        let mut parts = pipe.inner.into_parts();
        ensure!(
            parts.write_buf.is_empty() && parts.read_buf.capacity() <= 32 * 1024,
            "Expected a fresh authority pipe"
        );
        parts.codec.set_max_packet_length(FRAME_BYTES);
        let (read, write) = tokio::io::split(parts.io);
        let mut input = FramedParts::new(read, parts.codec);
        input.read_buf = parts.read_buf;
        Ok(Self {
            reader: Framed::from_parts(input),
            writer: FramedWrite::new(write, parts.codec),
            _permit: slot.pipe_permit(),
        })
    }

    async fn require_quiet(&mut self) -> ResultType<()> {
        tokio::select! {
            biased;
            _ = unexpected_input(&mut self.reader) => bail!("Unexpected input on authority pipe"),
            _ = ready(()) => Ok(()),
        }
    }

    async fn send_subscription(&mut self, request: Record) -> ResultType<()> {
        let probe = serde_json::to_vec(&Data::WatchTransportV1Authority)?.into();
        for bytes in [probe, request.bytes()?] {
            self.require_quiet().await?;
            self.writer.send(bytes).await?;
        }
        Ok(())
    }

    async fn send_current(&mut self, check: &AuthorityCheck, record: Record) -> ResultType<()> {
        let bytes = record.bytes()?;
        self.require_quiet().await?;
        let mut write = Box::pin(self.writer.send(bytes));
        // Poll the actual pipe submission/flush under the latch. A pending write holds no guard.
        let send = poll_fn(|cx| {
            check
                .with_current(|_| {
                    write
                        .as_mut()
                        .poll(cx)
                        .map_err(hbb_common::anyhow::Error::from)
                })
                .unwrap_or_else(|| Poll::Ready(Err(anyhow!("Authority expired"))))
        });
        timeout(RESPONSE, send).await?
    }
}

async fn read_record<T: AsyncRead + AsyncWrite + Unpin>(
    reader: &mut Reader<T>,
) -> ResultType<Record> {
    let bytes = reader
        .next()
        .await
        .ok_or_else(|| anyhow!("Authority pipe closed"))??;
    Ok(serde_json::from_slice(&bytes)?)
}

// Only legal record reads poll the decoder. Between records even one buffered or newly received
// byte, EOF or a read error ends the subscription.
async fn unexpected_input<T: AsyncRead + AsyncWrite + Unpin>(reader: &mut Reader<T>) {
    if reader.read_buffer().is_empty() {
        let _ = reader.get_mut().read_u8().await;
    }
}

fn subscriber_pipe(
    pipe: Connection,
    slot: &AuthorityReservation,
) -> ResultType<WatchPipe<super::Conn>> {
    #[cfg(unix)]
    {
        let uid = unsafe { hbb_common::libc::geteuid() };
        ensure!(
            pipe.peer_uid().is_some_and(|peer| peer == uid || peer == 0),
            "Unexpected Main subscriber UID"
        );
        super::ipc_auth::ensure_peer_executable_matches_current_by_pid_opt(pipe.peer_pid(), "")?;
    }
    WatchPipe::new(pipe, slot)
}

pub(super) async fn serve(pipe: Connection, mut lifetime: watch::Receiver<()>) {
    // Dropping the Main listener also closes watches on runtimes which outlive the listener task.
    let result = tokio::select! {
        biased;
        _ = lifetime.changed() => return,
        result = async {
            let slot = AuthorityReservation::local()?;
            #[cfg(target_os = "macos")]
            let peer_uid = pipe.peer_uid();
            #[cfg(not(target_os = "macos"))]
            let peer_uid = None;
            let pipe = subscriber_pipe(pipe, &slot)?;
            serve_subscription(pipe, slot, peer_uid).await
        } => result,
    };
    if let Err(error) = result {
        hbb_common::log::trace!("Transport authority subscription closed: {error}");
    }
}

async fn serve_subscription<T: AsyncRead + AsyncWrite + Unpin>(
    mut pipe: WatchPipe<T>,
    slot: AuthorityReservation,
    peer_uid: Option<u32>,
) -> ResultType<()> {
    let scope = timeout(RESPONSE, read_record(&mut pipe.reader))
        .await??
        .into_scope()?;
    let scope_fingerprint = scope.fingerprint();
    let admission = if scope.purpose() == Purpose::Desktop {
        #[cfg(target_os = "macos")]
        {
            let own_uid = unsafe { hbb_common::libc::geteuid() };
            ensure!(own_uid != 0 && peer_uid == Some(own_uid), "Unexpected Desktop subscriber UID");
        }
        #[cfg(not(target_os = "macos"))]
        let _ = peer_uid;
        // Leave time to send an authenticated refusal within the viewer's response window.
        let source_deadline = Instant::now() + RESPONSE / 2;
        tokio::select! {
            biased;
            _ = unexpected_input(&mut pipe.reader) => return Ok(()),
            result = subscribe_desktop(slot, scope, source_deadline) => result,
        }
    } else if scope.purpose() == Purpose::Files {
        #[cfg(target_os = "macos")]
        if let Some(peer_uid) = peer_uid {
            let own_uid = unsafe { hbb_common::libc::geteuid() };
            ensure!(own_uid != 0 && peer_uid == own_uid, "Unexpected Files subscriber UID");
        }
        let source_deadline = Instant::now() + RESPONSE / 2;
        tokio::select! {
            biased;
            _ = unexpected_input(&mut pipe.reader) => return Ok(()),
            result = subscribe_files(slot, scope, source_deadline) => result,
        }
    } else {
        slot.subscribe(scope)
    };
    match admission {
        Ok(lease) => serve_lease(pipe, lease).await,
        Err(AuthorityError::Unqualified(missing)) => {
            let refusal = Record::RefusedV1 {
                scope_fingerprint,
                reason: missing.into(),
            };
            timeout(RESPONSE, async {
                pipe.require_quiet().await?;
                pipe.writer.send(refusal.bytes()?).await?;
                // The viewer checks for read-ahead before it accepts the refusal and closes.
                unexpected_input(&mut pipe.reader).await;
                Ok(())
            })
            .await?
        }
        Err(error) => Err(error.into()),
    }
}

async fn serve_lease<T: AsyncRead + AsyncWrite + Unpin>(
    mut pipe: WatchPipe<T>,
    lease: AuthorityLease,
) -> ResultType<()> {
    let check = lease.check();
    let generation = check
        .current()
        .ok_or_else(|| anyhow!("Authority expired"))?;
    let grant = Record::GrantedV1 {
        scope_fingerprint: lease.scope().fingerprint(),
        generation,
    };
    tokio::select! {
        biased;
        _ = check.revoked() => Ok(()),
        result = async {
            pipe.send_current(&check, grant).await?;
            ensure!(matches!(read_record(&mut pipe.reader).await?, Record::ConfirmV1 { generation: g } if g == generation),
                "Unexpected authority confirmation");
            pipe.send_current(&check, Record::CurrentV1 { generation }).await?;
            unexpected_input(&mut pipe.reader).await;
            Ok(())
        } => result,
    }
}

async fn connect_main() -> ResultType<ConnectionTmpl<super::ConnClient>> {
    #[cfg(unix)]
    {
        let uid = unsafe { hbb_common::libc::geteuid() };
        let uid = if uid == 0 && super::USE_USER_MAIN_IPC.with(|scope| scope.get()) {
            super::user_main_ipc_server_uid()?
        } else {
            uid
        };
        let path = super::Config::ipc_path_for_uid(uid, "");
        let pipe = super::connect_with_path(RESPONSE.as_millis() as u64, &path).await?;
        ensure!(pipe.peer_uid() == Some(uid), "Unexpected Main settings UID");
        super::ipc_auth::ensure_peer_executable_matches_current_by_pid_opt(pipe.peer_pid(), "")?;
        Ok(pipe)
    }
    #[cfg(windows)]
    {
        let pipe =
            super::ipc_windows::connect_transport_v1_if_present(&super::Config::ipc_path(""))
                .await?
                .ok_or_else(|| anyhow!("Main settings pipe unavailable"))?;
        Ok(ConnectionTmpl::new(pipe))
    }
}

pub(crate) struct VerifiedMainGrant {
    scope: AuthorityScope,
    generation: NonZeroU64,
}

impl VerifiedMainGrant {
    pub(crate) fn into_parts(self) -> (AuthorityScope, NonZeroU64) {
        (self.scope, self.generation)
    }
}

type Confirmation = oneshot::Sender<()>;

pub(crate) struct ViewerAuthority(Owner);

enum Owner {
    Local(AuthorityLease),
    Main {
        scope: AuthorityScope,
        check: AuthorityCheck,
        terminal: Option<AuthorityTerminalGuard>,
        confirm: Option<oneshot::Sender<Confirmation>>,
    },
}

impl ViewerAuthority {
    #[cfg(test)]
    pub(crate) fn from_local_lease(lease: AuthorityLease) -> Self {
        Self(Owner::Local(lease))
    }

    pub(crate) fn terminal_guard(&self) -> Result<AuthorityTerminalGuard, AuthorityError> {
        match &self.0 {
            Owner::Local(lease) => Ok(lease.terminal_guard()),
            Owner::Main { terminal, .. } => terminal
                .as_ref()
                .map(AuthorityTerminalGuard::terminal_guard)
                .ok_or(AuthorityError::Denied),
        }
    }

    pub(crate) fn attach_terminal(
        &self,
        action: impl FnOnce(NonZeroU64) + Send + 'static,
    ) -> Result<(), AuthorityError> {
        match &self.0 {
            Owner::Local(lease) => lease.attach_terminal(action),
            Owner::Main { terminal, .. } => terminal
                .as_ref()
                .ok_or(AuthorityError::Denied)?
                .attach_terminal(action),
        }
    }

    pub(crate) fn scope(&self) -> &AuthorityScope {
        match &self.0 {
            Owner::Local(lease) => lease.scope(),
            Owner::Main { scope, .. } => scope,
        }
    }

    pub(crate) fn check(&self) -> AuthorityCheck {
        match &self.0 {
            Owner::Local(lease) => lease.check(),
            Owner::Main { check, .. } => check.clone(),
        }
    }

    pub(crate) async fn confirm_current(&mut self) -> ResultType<()> {
        if let Owner::Main {
            confirm, terminal, ..
        } = &mut self.0
        {
            // Cancelling a pending login confirmation also retires this attachment.
            let guard = terminal
                .take()
                .ok_or_else(|| anyhow!("Main authority expired"))?;
            let (tx, rx) = oneshot::channel();
            confirm
                .take()
                .ok_or_else(|| anyhow!("Authority confirmation already used"))?
                .send(tx)
                .map_err(|_| anyhow!("Main authority reader closed"))?;
            timeout(RESPONSE, rx).await??;
            *terminal = Some(guard);
        }
        ensure!(self.check().current().is_some(), "Authority expired");
        Ok(())
    }
}

pub(crate) async fn subscribe(
    target: String,
    purpose: Purpose,
    relay: SocketAddr,
    profile: ProfileFingerprint,
    deadline: Instant,
) -> ResultType<ViewerAuthority> {
    let slot = AuthorityReservation::local()?;
    let scope = AuthorityScope::viewer(target.clone(), purpose, relay, profile)?;
    #[cfg(target_os = "macos")]
    if matches!(purpose, Purpose::Desktop | Purpose::Files) {
        ensure!(unsafe { hbb_common::libc::geteuid() } != 0, "macOS viewer requires the primary user");
    }
    if crate::is_server_running() {
        let lease = match purpose {
            Purpose::Desktop => {
                subscribe_desktop(slot, scope, deadline.min(Instant::now() + RESPONSE)).await?
            }
            Purpose::Files => {
                subscribe_files(slot, scope, deadline.min(Instant::now() + RESPONSE)).await?
            }
        };
        return Ok(ViewerAuthority(Owner::Local(lease)));
    }
    let pipe = timeout(RESPONSE, connect_main()).await??;
    let mut pipe = WatchPipe::new(pipe, &slot)?;
    let request = Record::SubscribeV1 {
        target,
        purpose: match purpose {
            Purpose::Desktop => 1,
            Purpose::Files => 2,
        },
        relay,
        flowinfo: match relay {
            SocketAddr::V4(_) => 0,
            SocketAddr::V6(addr) => addr.flowinfo(),
        },
        profile_fingerprint: profile.0,
    };
    let response = if matches!(purpose, Purpose::Desktop | Purpose::Files) {
        RESPONSE.min(deadline.saturating_duration_since(Instant::now()))
    } else {
        RESPONSE
    };
    timeout(response, async {
        pipe.send_subscription(request).await?;
        accept_grant(pipe, scope, slot).await
    })
    .await?
}

async fn accept_grant<T>(
    mut pipe: WatchPipe<T>,
    scope: AuthorityScope,
    slot: AuthorityReservation,
) -> ResultType<ViewerAuthority>
where
    T: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let (scope_fingerprint, generation) = match read_record(&mut pipe.reader).await? {
        Record::GrantedV1 {
            scope_fingerprint,
            generation,
        } => (scope_fingerprint, generation),
        Record::RefusedV1 {
            scope_fingerprint,
            reason,
        } => {
            ensure!(
                scope_fingerprint == scope.fingerprint(),
                "Main refused a different authority scope"
            );
            pipe.require_quiet().await?;
            return Err(AuthorityError::Unqualified(reason.into()).into());
        }
        _ => bail!("Expected an authority grant"),
    };
    ensure!(
        scope_fingerprint == scope.fingerprint(),
        "Main granted a different authority scope"
    );
    let lease = slot.from_main_grant(VerifiedMainGrant { scope, generation })?;
    let (tx, rx) = oneshot::channel();
    let owner = ViewerAuthority(Owner::Main {
        scope: lease.scope().clone(),
        check: lease.check(),
        terminal: Some(lease.terminal_guard()),
        confirm: Some(tx),
    });
    let (started, listening) = oneshot::channel();
    // The task owns the lease even before its first poll. Every exit retires the local latch.
    tokio::spawn(run_reader(pipe, lease, started, rx));
    listening.await?;
    ensure!(
        owner.check().current().is_some(),
        "Main authority reader closed"
    );
    Ok(owner)
}

async fn run_reader<T: AsyncRead + AsyncWrite + Unpin>(
    mut pipe: WatchPipe<T>,
    lease: AuthorityLease,
    started: oneshot::Sender<()>,
    rx: oneshot::Receiver<Confirmation>,
) {
    let check = lease.check();
    let generation = match check.current() {
        Some(g) => g,
        None => return,
    };
    if pipe.require_quiet().await.is_err() || started.send(()).is_err() {
        return;
    }
    let run = async {
        let reply: Confirmation = tokio::select! {
            biased;
            _ = unexpected_input(&mut pipe.reader) => return Ok(()),
            request = rx => request?,
        };
        timeout(RESPONSE, async {
            let confirm = (Record::ConfirmV1 { generation }).bytes()?;
            pipe.require_quiet().await?;
            // Main can reply as soon as it receives Confirm, even while our flush is pending.
            let send =
                async { Ok::<_, hbb_common::anyhow::Error>(pipe.writer.send(confirm).await?) };
            let (_, response) = tokio::try_join!(send, read_record(&mut pipe.reader))?;
            ensure!(
                matches!(response, Record::CurrentV1 { generation: g } if g == generation),
                "Main did not confirm this generation"
            );
            pipe.require_quiet().await
        })
        .await??;
        if reply.send(()).is_ok() {
            unexpected_input(&mut pipe.reader).await;
        }
        Ok::<_, hbb_common::anyhow::Error>(())
    };
    tokio::select! {
        biased;
        _ = check.revoked() => {}
        result = run => if let Err(error) = result {
            hbb_common::log::trace!("Main authority reader closed: {error}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::transport_v1::authority::isolated_reservation;
    use hbb_common::tokio::{
        io::{AsyncWriteExt, DuplexStream},
        sync::Semaphore,
    };

    fn scope() -> AuthorityScope {
        AuthorityScope::viewer(
            "peer".into(),
            Purpose::Files,
            "[fe80::1%3]:21119".parse().unwrap(),
            ProfileFingerprint([3; 32]),
        )
        .unwrap()
    }

    fn request() -> Record {
        Record::SubscribeV1 {
            target: "peer".into(),
            purpose: 2,
            relay: "[fe80::1%3]:21119".parse().unwrap(),
            flowinfo: 0,
            profile_fingerprint: [3; 32],
        }
    }

    async fn accept_client(
        viewer: ConnectionTmpl<DuplexStream>,
        slots: &Arc<Semaphore>,
    ) -> ResultType<ViewerAuthority> {
        let slot = isolated_reservation(slots);
        accept_grant(WatchPipe::new(viewer, &slot)?, scope(), slot).await
    }

    #[tokio::test]
    async fn main_refusal_returns_the_missing_publisher() {
        let slots = Arc::new(Semaphore::new(2));
        let (main, viewer) = tokio::io::duplex(FRAME_BYTES);
        let main_slot = isolated_reservation(&slots);
        let viewer_slot = isolated_reservation(&slots);
        let mut main = ConnectionTmpl::new(main);
        let mut viewer = WatchPipe::new(ConnectionTmpl::new(viewer), &viewer_slot).unwrap();
        viewer.send_subscription(request()).await.unwrap();
        assert!(matches!(
            main.next().await.unwrap(),
            Some(Data::WatchTransportV1Authority)
        ));
        let main = WatchPipe::new(main, &main_slot).unwrap();
        let (served, result) = tokio::join!(
            serve_subscription(main, main_slot, None),
            accept_grant(viewer, scope(), viewer_slot),
        );
        served.unwrap();
        assert!(matches!(
            result,
            Err(error) if matches!(
                error.downcast_ref::<AuthorityError>(),
                Some(AuthorityError::Unqualified(MissingPublisher::SystemRouteAndTrust))
            )
        ));
        assert_eq!(slots.available_permits(), 2);
    }

    #[tokio::test]
    async fn invalid_refusals_remain_settings_errors() {
        let refusal = |scope_fingerprint| Record::RefusedV1 {
            scope_fingerprint,
            reason: RefusalReason::SystemRouteAndTrust,
        };
        let valid = refusal(scope().fingerprint()).bytes().unwrap();
        let mut invalid: serde_json::Value = serde_json::from_slice(&valid).unwrap();
        invalid["reason"] = "Denied".into();
        let unknown_reason = serde_json::to_vec(&invalid).unwrap().into();
        invalid["reason"] = "SystemRouteAndTrust".into();
        invalid["extra"] = true.into();
        let extra_field = serde_json::to_vec(&invalid).unwrap().into();
        let cases: [(Option<Bytes>, Option<&[u8]>); 6] = [
            (None, None),
            (Some(valid.clone()), None),
            (Some(valid), Some(&[0x01])),
            (Some(refusal([0; 32]).bytes().unwrap()), Some(&[])),
            (Some(unknown_reason), Some(&[])),
            (Some(extra_field), Some(&[])),
        ];
        for (response, tail) in cases {
            let slots = Arc::new(Semaphore::new(1));
            let (main, viewer) = tokio::io::duplex(FRAME_BYTES);
            let mut main = ConnectionTmpl::new(main);
            if let Some(response) = response {
                main.send_raw(response).await.unwrap();
            }
            if let Some(tail) = tail {
                main.inner.get_mut().write_all(tail).await.unwrap();
            } else {
                drop(main);
            }
            let result = timeout(RESPONSE, accept_client(ConnectionTmpl::new(viewer), &slots))
                .await
                .unwrap();
            assert!(
                matches!(result, Err(error) if error.downcast_ref::<AuthorityError>().is_none())
            );
            assert_eq!(slots.available_permits(), 1);
        }
    }

    #[tokio::test]
    async fn confirmed_viewer_grant_retires_on_main_revocation() {
        let slots = Arc::new(Semaphore::new(2));
        let (main, viewer) = tokio::io::duplex(FRAME_BYTES);
        // Synthetic issuer for the wire contract. Production Main obtains its lease from settings.
        let generation = NonZeroU64::new(17).unwrap();
        let slot = isolated_reservation(&slots);
        let viewer_slot = isolated_reservation(&slots);
        let mut viewer = WatchPipe::new(ConnectionTmpl::new(viewer), &viewer_slot).unwrap();
        let mut main = ConnectionTmpl::new(main);
        viewer.send_subscription(request()).await.unwrap();
        assert!(matches!(
            main.next().await.unwrap(),
            Some(Data::WatchTransportV1Authority)
        ));
        let mut main = WatchPipe::new(main, &slot).unwrap();
        let requested = timeout(RESPONSE, read_record(&mut main.reader))
            .await
            .unwrap()
            .unwrap()
            .into_scope()
            .unwrap();
        let lease = slot
            .from_main_grant(VerifiedMainGrant {
                scope: requested,
                generation,
            })
            .unwrap();
        let retire_main = lease.terminal_guard();
        let issuer = tokio::spawn(serve_lease(main, lease));
        let mut owner = accept_grant(viewer, scope(), viewer_slot).await.unwrap();
        assert_eq!(owner.scope(), &scope());
        owner.confirm_current().await.unwrap();
        let check = owner.check();
        assert_eq!(check.current(), Some(generation));
        drop(retire_main);
        assert_eq!(timeout(RESPONSE, check.revoked()).await.unwrap().get(), 18);
        issuer.await.unwrap().unwrap();
        assert!(check.with_current(|_| ()).is_none());
        assert_eq!(slots.available_permits(), 2);
    }

    #[tokio::test]
    async fn stale_or_malformed_login_confirmation_retires_the_grant() {
        let generation = NonZeroU64::new(17).unwrap();
        for response in [
            None,
            Some(r#"{"record":"CurrentV1","generation":19}"#),
            Some(r#"{"record":"CurrentV1","generation":17,"extra":false}"#),
        ] {
            let slots = Arc::new(Semaphore::new(1));
            let (main, viewer) = tokio::io::duplex(FRAME_BYTES);
            let mut main = ConnectionTmpl::new(main);
            main.send_raw(
                (Record::GrantedV1 {
                    scope_fingerprint: scope().fingerprint(),
                    generation,
                })
                .bytes()
                .unwrap(),
            )
            .await
            .unwrap();
            let mut owner = accept_client(ConnectionTmpl::new(viewer), &slots)
                .await
                .unwrap();
            let Some(response) = response else {
                main.inner.get_mut().write_u8(0x01).await.unwrap();
                timeout(RESPONSE, owner.check().revoked()).await.unwrap();
                continue;
            };
            let (confirmed, ()) = tokio::join!(owner.confirm_current(), async {
                assert!(
                    matches!(serde_json::from_slice(&main.next_raw().await.unwrap()).unwrap(), Record::ConfirmV1 { generation: g } if g == generation)
                );
                main.send_raw(Bytes::from_static(response.as_bytes()))
                    .await
                    .unwrap();
            });
            assert!(confirmed.is_err());
            assert!(owner.check().current().is_none());
        }
    }

    #[tokio::test]
    async fn wrong_scope_eof_or_partial_input_cannot_publish_a_grant() {
        let slots = Arc::new(Semaphore::new(1));
        let (main, _viewer) = tokio::io::duplex(FRAME_BYTES);
        let slot = isolated_reservation(&slots);
        let pipe = WatchPipe::new(ConnectionTmpl::new(main), &slot).unwrap();
        assert!(matches!(
            slot.subscribe(scope()),
            Err(crate::transport_v1::authority::AuthorityError::Unqualified(
                _
            ))
        ));
        assert_eq!(slots.available_permits(), 0);
        drop(pipe);
        assert_eq!(slots.available_permits(), 1);

        let (mut main, viewer) = tokio::io::duplex(FRAME_BYTES);
        main.write_u8(0x01).await.unwrap();
        let slot = isolated_reservation(&slots);
        let mut pipe = WatchPipe::new(ConnectionTmpl::new(viewer), &slot).unwrap();
        assert!(pipe.send_subscription(request()).await.is_err());
        drop(pipe);
        drop(slot);

        let fingerprint = scope().fingerprint();
        let cases: &[([u8; 32], Option<&[u8]>)] = &[
            ([0; 32], Some(&[])),
            (fingerprint, None),
            (fingerprint, Some(&[0x01])),
            (fingerprint, Some(&[0x08, b'{'])),
        ];
        for &(scope_fingerprint, tail) in cases {
            let (main, viewer) = tokio::io::duplex(FRAME_BYTES);
            let mut main = ConnectionTmpl::new(main);
            main.send_raw(
                (Record::GrantedV1 {
                    scope_fingerprint,
                    generation: NonZeroU64::new(17).unwrap(),
                })
                .bytes()
                .unwrap(),
            )
            .await
            .unwrap();
            if let Some(tail) = tail {
                main.inner.get_mut().write_all(tail).await.unwrap();
            } else {
                drop(main);
            }
            assert!(
                timeout(RESPONSE, accept_client(ConnectionTmpl::new(viewer), &slots))
                    .await
                    .unwrap()
                    .is_err()
            );
            assert_eq!(slots.available_permits(), 1);
        }
    }
}
