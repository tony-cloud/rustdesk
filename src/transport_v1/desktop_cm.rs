//! Connection-manager records for the selected Desktop recovery profile.

use super::{
    admission::RecoveryHandoff,
    authority::{AuthorityCheck, HostPermission},
    file_ipc::NativePipe,
    host::{DesktopHostProfile, HostAdmission},
    policy::Purpose,
    recovery::FileStop,
    session::RecordBudget,
};
use crate::{
    ipc::{self, Data, DesktopIoProbe as Probe},
    ui_cm_interface::{set_file_click_time, ConnectionManager, DesktopCmSink, InvokeUiCM},
};
use base::message_proto::LoginRequest;
use hbb_common::{
    anyhow::{anyhow, ensure, Context},
    bytes::{Bytes, BytesMut},
    bytes_codec::BytesCodec,
    futures::{FutureExt, SinkExt, StreamExt},
    rand::{rngs::OsRng, RngCore},
    tokio::{
        self,
        io::{AsyncRead, AsyncReadExt, AsyncWrite},
        sync::{mpsc, oneshot, watch, OwnedSemaphorePermit, Semaphore},
        time::{self, Instant},
    },
    tokio_util::codec::{FramedRead, FramedWrite},
    transport_v1::quic::LegControl,
    ResultType, Stream,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    future::pending,
    io::Cursor,
    sync::{Arc, Mutex},
    time::Duration,
};

const VERSION: u32 = 1;
const FRAME_BYTES: usize = 16 * 1024;
const DESCRIPTOR_BYTES: usize = 512;
const PENDING_BODIES: usize = 4;
const RESPONSE_TIMEOUT: Duration = Duration::from_secs(1);
const KEYBOARD: u16 = 1;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct DesktopCmCeilings(u16);

impl DesktopCmCeilings {
    pub(crate) fn from_profile(profile: &DesktopHostProfile) -> ResultType<Self> {
        let requirements = profile.requirements();
        ensure!(
            HostPermission::ALL.into_iter().all(|permission| {
                matches!(permission, HostPermission::Keyboard) || !requirements.permits(permission)
            }) && !requirements.host_to_viewer_clipboard()
                && !requirements.host_to_viewer_files(),
            "Selected Desktop CM has an unsupported permission ceiling"
        );
        Ok(Self(if requirements.permits(HostPermission::Keyboard) {
            KEYBOARD
        } else {
            0
        }))
    }
}

impl Probe {
    fn validate(self, seat: u32) -> ResultType<()> {
        #[cfg(unix)]
        ensure!(seat != 0, "Desktop CM requires a user seat");
        ensure!(
            self.version == VERSION
                && self.connection > 0
                && self.selected_user_session == seat
                && self.generation != 0
                && self.ceilings & !KEYBOARD == 0
                && self.frame_bytes as usize == FRAME_BYTES
                && self.pending_bodies as usize == PENDING_BODIES,
            "Unsupported Desktop CM probe"
        );
        Ok(())
    }
}

pub(crate) struct DesktopBinding {
    probe: Probe,
    host: HostFence,
}

impl DesktopBinding {
    pub(crate) fn new(
        connection: i32,
        selected_user_session: u32,
        stream: &Stream,
        budget: RecordBudget,
        admission: &HostAdmission,
        login: &LoginRequest,
        handoff: &RecoveryHandoff,
        stop: FileStop,
    ) -> ResultType<Self> {
        ensure!(
            connection > 0
                && admission.current()
                && admission.matches_login(login, false, true)
                && handoff.verified.purpose() == Purpose::Desktop
                && handoff.matches_leg(stream),
            "Unverified Desktop CM login"
        );
        budget.check_stream(stream)?;
        let authority = &handoff.setup.authority;
        let check = authority.check();
        ensure!(check.current().is_some(), "Desktop CM authority expired");
        let profile = authority
            .desktop_host_profile()
            .context("Missing Desktop CM authority profile")?;
        let ceilings = DesktopCmCeilings::from_profile(profile)?;
        let leg = stream
            .quic_control()
            .context("Missing Desktop transport leg")?
            .clone();
        let mut nonce = [0; 8];
        OsRng
            .try_fill_bytes(&mut nonce)
            .context("Desktop CM nonce unavailable")?;
        let generation = u64::from_le_bytes(nonce);
        ensure!(generation != 0, "Invalid Desktop CM nonce");
        Ok(Self {
            probe: Probe {
                version: VERSION,
                connection,
                selected_user_session,
                generation,
                ceilings: ceilings.0,
                frame_bytes: FRAME_BYTES as u32,
                pending_bodies: PENDING_BODIES as u8,
            },
            host: HostFence {
                login: login_digest(&login.my_id),
                stop,
                check,
                leg,
            },
        })
    }
}

fn login_digest(peer_id: &str) -> [u8; 32] {
    let mut hash = Sha256::new();
    hash.update(b"RustDesk selected Desktop CM keyboard and display\0");
    hash.update(peer_id.as_bytes());
    hash.finalize().into()
}

struct HostFence {
    login: [u8; 32],
    stop: FileStop,
    check: AuthorityCheck,
    leg: LegControl,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub(crate) enum CloseReason {
    Peer,
    Disconnected,
    WindowClosed,
    PermissionChanged,
    ControlLost,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
enum Kind {
    Login,
    Authorize,
    ClickTime,
    ChatMessage,
    SwitchPermission,
}

impl Kind {
    fn of(data: &Data) -> ResultType<Self> {
        match data {
            Data::Login { .. } => Ok(Self::Login),
            Data::Authorize => Ok(Self::Authorize),
            Data::ClickTime(_) => Ok(Self::ClickTime),
            Data::ChatMessage { .. } => Ok(Self::ChatMessage),
            Data::SwitchPermission { .. } => Ok(Self::SwitchPermission),
            _ => Err(anyhow!("Unsupported selected Desktop CM action")),
        }
    }

    fn allows_sender(self, host: bool) -> bool {
        match self {
            Self::Login => host,
            Self::Authorize => !host,
            _ => true,
        }
    }

    fn body_limit(self) -> usize {
        match self {
            Self::Login | Self::ChatMessage => FRAME_BYTES,
            _ => DESCRIPTOR_BYTES,
        }
    }

    fn decode(self, bytes: &[u8]) -> ResultType<Data> {
        #[derive(Deserialize)]
        struct Tag {
            t: Kind,
        }
        ensure!(
            serde_json::from_slice::<Tag>(bytes)?.t == self,
            "Desktop CM body differs from its grant"
        );
        Ok(serde_json::from_slice(bytes)?)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Grant {
    generation: u64,
    sequence: u64,
    kind: Kind,
    bytes: u32,
}

impl Grant {
    fn verify(self, probe: Probe, sequence: u64, from_host: bool) -> ResultType<()> {
        ensure!(
            self.generation == probe.generation
                && self.sequence == sequence
                && self.kind.allows_sender(from_host)
                && self.bytes > 0
                && self.bytes as usize <= self.kind.body_limit(),
            "Invalid Desktop CM body grant"
        );
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
enum Descriptor {
    Ready(Probe),
    Grant(Grant),
    Return(Grant),
    Close(CloseReason),
}

fn verify_ready(bytes: &[u8], expected: Probe) -> ResultType<()> {
    ensure!(
        serde_json::from_slice::<Descriptor>(bytes)? == Descriptor::Ready(expected),
        "Mismatched Desktop CM Ready"
    );
    Ok(())
}

#[derive(Default)]
struct LoginState {
    presented: bool,
    authorized: bool,
    authorize_sent: bool,
    keyboard: bool,
}

struct Shared {
    probe: Probe,
    host: Option<HostFence>,
    decision: Mutex<Option<CloseReason>>,
    terminal: watch::Sender<Option<CloseReason>>,
    login: Mutex<LoginState>,
    credits: Arc<Semaphore>,
    outgoing: mpsc::Sender<Body>,
}

#[derive(Clone)]
pub(crate) struct Control(Arc<Shared>);

impl Control {
    fn local_open(&self) -> bool {
        let open = self.0.decision.lock().unwrap().is_none();
        open && self
            .0
            .host
            .as_ref()
            .map_or(true, |host| !host.leg.is_closed())
    }

    pub(crate) fn current(&self) -> bool {
        self.local_open()
            && self
                .0
                .host
                .as_ref()
                .map_or(true, |host| host.check.current().is_some())
    }

    /// Commit a short local effect that cannot re-enter the CM or authority.
    pub(crate) fn with_open_decision<T>(&self, apply: impl FnOnce() -> T) -> Option<T> {
        let decision = self.0.decision.lock().unwrap();
        decision.is_none().then(apply)
    }

    fn apply_click_time(&self, ms: i64) -> bool {
        self.with_open_decision(|| set_file_click_time(ms))
            .is_some()
    }

    pub(crate) fn matches_owner(&self, id: i32, seat: u32, generation: u64) -> bool {
        self.matches_owner_at_submission(id, seat, generation) && self.current()
    }

    /// Call under the original authority latch at host promotion.
    pub(crate) fn matches_owner_at_submission(&self, id: i32, seat: u32, generation: u64) -> bool {
        self.0.host.is_some() && self.matches_probe(id, seat, generation) && self.local_open()
    }

    fn matches_probe(&self, id: i32, seat: u32, generation: u64) -> bool {
        let probe = self.0.probe;
        (
            probe.connection,
            probe.selected_user_session,
            probe.generation,
        ) == (id, seat, generation)
    }

    /// Call under the original authority latch. Submit only the final native input effect.
    pub(crate) fn with_keyboard_at_submission<T>(
        &self,
        id: i32,
        seat: u32,
        generation: u64,
        submit: impl FnOnce() -> T,
    ) -> Option<T> {
        let host = self.0.host.as_ref()?;
        let login = self.0.login.lock().unwrap();
        let decision = self.0.decision.lock().unwrap();
        if self.matches_probe(id, seat, generation)
            && login.authorized
            && login.keyboard
            && decision.is_none()
            && !host.leg.is_closed()
        {
            Some(submit())
        } else {
            None
        }
    }

    pub(crate) fn same_attachment(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }

    pub(crate) fn abort(&self, reason: CloseReason) {
        {
            let mut decision = self.0.decision.lock().unwrap();
            if decision.is_some() {
                return;
            }
            *decision = Some(reason);
        }
        if let Some(host) = &self.0.host {
            host.stop.retire();
            host.leg.close();
        }
        self.0.terminal.send_replace(Some(reason));
    }

    pub(crate) async fn terminal(&self) -> CloseReason {
        let mut terminal = self.0.terminal.subscribe();
        tokio::select! {
            biased;
            _ = terminal.wait_for(Option::is_some) => {},
            _ = async {
                match &self.0.host {
                    Some(host) => tokio::select! {
                        _ = host.leg.closed() => {},
                        _ = host.check.revoked() => {},
                    },
                    None => pending::<()>().await,
                }
            } => self.abort(CloseReason::ControlLost),
        }
        let retired = terminal.wait_for(Option::is_some).await;
        retired
            .ok()
            .and_then(|reason| *reason)
            .unwrap_or(CloseReason::ControlLost)
    }

    pub(crate) fn permits_keyboard(&self) -> bool {
        self.0.probe.ceilings & KEYBOARD != 0
    }

    fn queue(&self, data: &Data) -> ResultType<()> {
        ensure!(self.current(), "Desktop CM attachment closed");
        let kind = Kind::of(data)?;
        ensure!(
            kind.allows_sender(self.0.host.is_some()),
            "Desktop CM action has the wrong sender"
        );
        let credit = self
            .0
            .credits
            .clone()
            .try_acquire_owned()
            .context("Desktop CM body budget unavailable")?;
        let mut bytes = vec![0; kind.body_limit()];
        let mut output = Cursor::new(&mut bytes[..]);
        serde_json::to_writer(&mut output, data)?;
        let written = output.position() as usize;
        bytes.truncate(written);
        self.0
            .outgoing
            .try_send(Body {
                kind,
                bytes,
                credit,
            })
            .map_err(|_| anyhow!("Desktop CM writer unavailable"))
    }

    fn checked_login(&self, data: &Data) -> ResultType<()> {
        let Data::Login {
            id,
            peer_id,
            is_file_transfer,
            is_view_camera,
            is_terminal,
            port_forward,
            authorized,
            keyboard,
            clipboard,
            audio,
            file,
            file_transfer_enabled,
            restart,
            recording,
            block_input,
            privacy_mode,
            from_switch,
            #[cfg(windows)]
            probe_windowed_read,
            #[cfg(target_os = "linux")]
            hardware_kvm,
            ..
        } = data
        else {
            return Err(anyhow!("Expected a Desktop CM login"));
        };
        #[cfg(windows)]
        ensure!(
            probe_windowed_read.is_none(),
            "File read probe on Desktop CM"
        );
        #[cfg(target_os = "linux")]
        ensure!(hardware_kvm.is_none(), "Hardware KVM on Desktop CM");
        let mut login = self.0.login.lock().unwrap();
        ensure!(
            *id == self.0.probe.connection
                && !(*is_file_transfer || *is_view_camera || *is_terminal || *from_switch)
                && port_forward.is_empty()
                && !(*clipboard
                    || *audio
                    || *file
                    || *file_transfer_enabled
                    || *restart
                    || *recording
                    || *block_input
                    || *privacy_mode)
                && self
                    .0
                    .host
                    .as_ref()
                    .map_or(true, |host| host.login == login_digest(peer_id))
                && (!login.authorized || *authorized)
                && (!*keyboard || self.permits_keyboard()),
            "CM login differs from the selected Desktop attachment"
        );
        self.with_open_decision(|| {
            login.presented = true;
            login.authorized = *authorized;
            login.keyboard |= *keyboard;
        })
        .context("Desktop CM attachment closed")?;
        Ok(())
    }

    pub(crate) fn cm_ui(&self, data: &Data) -> ResultType<()> {
        ensure!(
            self.0.host.is_none(),
            "Desktop action requires the CM endpoint"
        );
        let result = self.cm_decision(data);
        if result.is_err() {
            self.abort(CloseReason::ControlLost);
        }
        result
    }

    fn cm_decision(&self, data: &Data) -> ResultType<()> {
        match data {
            Data::Close => self.abort(CloseReason::Peer),
            #[cfg(target_os = "linux")]
            Data::CmWindowClosed => self.abort(CloseReason::WindowClosed),
            Data::SwitchPermission { name, enabled } => {
                if name != "keyboard" || !self.permits_keyboard() {
                    return Ok(());
                }
                let mut login = self.0.login.lock().unwrap();
                if !*enabled && login.keyboard {
                    self.abort(CloseReason::PermissionChanged);
                } else if *enabled && !login.keyboard {
                    self.queue(data)?;
                    // A disable can race the host's acceptance of this request.
                    login.keyboard = true;
                }
            }
            Data::Authorize => {
                let mut login = self.0.login.lock().unwrap();
                if login.presented && !login.authorized && !login.authorize_sent {
                    self.queue(data)?;
                    login.authorize_sent = true;
                }
            }
            Data::ClickTime(_) | Data::ChatMessage { .. } => self.queue(data)?,
            _ => return Err(anyhow!("Unsupported selected Desktop CM decision")),
        }
        Ok(())
    }

    fn check_peer_action(&self, data: &Data) -> ResultType<()> {
        let mut login = self.0.login.lock().unwrap();
        ensure!(login.presented, "Desktop CM action arrived before login");
        match data {
            Data::Authorize => {
                ensure!(
                    !login.authorize_sent,
                    "Desktop CM authorization already submitted"
                );
                login.authorize_sent = true;
            }
            Data::SwitchPermission { name, enabled } => ensure!(
                name == "keyboard" && *enabled && self.permits_keyboard(),
                "Desktop CM action exceeds the permission ceiling"
            ),
            _ => {}
        }
        Ok(())
    }
}

struct Body {
    kind: Kind,
    bytes: Vec<u8>,
    credit: OwnedSemaphorePermit,
}

pub(crate) struct Event {
    data: Option<Data>,
    grant: Grant,
    returns: mpsc::Sender<Grant>,
    control: Control,
}

impl Event {
    /// Keep the event until dispatch finishes so the producer retains its charge.
    pub(crate) fn take_data(&mut self) -> Option<Data> {
        if self.control.current() {
            self.data.take()
        } else {
            None
        }
    }
}

impl Drop for Event {
    fn drop(&mut self) {
        drop(self.data.take());
        if self.control.current() && self.returns.try_send(self.grant).is_err() {
            self.control.abort(CloseReason::ControlLost);
        }
    }
}

pub(crate) struct HostDesktopCm {
    pub(crate) control: Control,
    pub(crate) events: mpsc::Receiver<Event>,
}

impl HostDesktopCm {
    pub(crate) fn ready(&self) -> bool {
        self.control.current()
    }

    pub(crate) fn generation(&self) -> u64 {
        self.control.0.probe.generation
    }

    pub(crate) fn matches_owner(&self, id: i32, seat: u32, generation: u64) -> bool {
        self.control.matches_owner(id, seat, generation)
    }

    pub(crate) fn send_ui(&self, data: &Data) -> ResultType<()> {
        let send = || match data {
            Data::Login { .. } => {
                self.control.checked_login(data)?;
                self.control.queue(data)
            }
            Data::SwitchPermission { name, enabled } => {
                ensure!(
                    name == "keyboard" && *enabled && self.control.permits_keyboard(),
                    "Unsupported Desktop CM permission update"
                );
                self.control.queue(data)?;
                self.control.0.login.lock().unwrap().keyboard = true;
                Ok(())
            }
            Data::ClickTime(_) | Data::ChatMessage { .. } => self.control.queue(data),
            Data::Close => {
                self.control.abort(CloseReason::Peer);
                Ok(())
            }
            Data::Disconnected => {
                self.control.abort(CloseReason::Disconnected);
                Ok(())
            }
            _ => Err(anyhow!("Unsupported Desktop CM host action")),
        };
        let result = send();
        if result.is_err() {
            self.control.abort(CloseReason::ControlLost);
        }
        result
    }
}

impl Drop for HostDesktopCm {
    fn drop(&mut self) {
        self.control.abort(CloseReason::ControlLost);
    }
}

struct Driver {
    control: Control,
    outgoing: mpsc::Receiver<Body>,
    events: mpsc::Sender<Event>,
}

impl Driver {
    fn new(probe: Probe, host: Option<HostFence>) -> (Self, mpsc::Receiver<Event>) {
        let (outgoing, bodies) = mpsc::channel(PENDING_BODIES);
        let (events, incoming) = mpsc::channel(1);
        let (terminal, _) = watch::channel(None);
        let control = Control(Arc::new(Shared {
            probe,
            host,
            decision: Mutex::default(),
            terminal,
            login: Mutex::default(),
            credits: Arc::new(Semaphore::new(PENDING_BODIES)),
            outgoing,
        }));
        (
            Self {
                control,
                outgoing: bodies,
                events,
            },
            incoming,
        )
    }

    async fn run<R, W>(
        mut self,
        mut read: FramedRead<R, BytesCodec>,
        mut write: FramedWrite<W, BytesCodec>,
    ) where
        R: AsyncRead + Unpin,
        W: AsyncWrite + Unpin,
    {
        let (return_tx, mut returns) = mpsc::channel(1);
        let (ack_tx, mut acks) = mpsc::channel(1);
        let incoming = Mutex::new(None);
        let mut writing = false;
        let control = self.control.clone();
        let result = tokio::select! {
            biased;
            reason = control.terminal() => Ok(Some(reason)),
            result = read_records(&mut read, &control, &self.events, return_tx, ack_tx, &incoming) => result.map(|()| None),
            result = write_records(&mut write, control.0.probe, &mut self.outgoing, &mut returns, &mut acks, &incoming, &mut writing) => result.map(|()| None),
            () = self.events.closed() => Err(anyhow!("Desktop CM event owner closed")),
        };
        match result {
            Ok(Some(reason)) if !writing => {
                // EOF still signals retirement when the reason cannot be written immediately.
                if let Some(Err(error)) =
                    write_descriptor(&mut write, Descriptor::Close(reason)).now_or_never()
                {
                    hbb_common::log::trace!("Desktop CM close notice failed: {error}");
                }
            }
            Err(error) => {
                control.abort(CloseReason::ControlLost);
                hbb_common::throttled_log!(
                    Duration::from_secs(5),
                    warn,
                    "Desktop CM pipe stopped: {error}"
                );
            }
            _ => {}
        }
    }
}

async fn read_records<R: AsyncRead + Unpin>(
    reader: &mut FramedRead<R, BytesCodec>,
    control: &Control,
    events: &mpsc::Sender<Event>,
    returns: mpsc::Sender<Grant>,
    acks: mpsc::Sender<Grant>,
    incoming: &Mutex<Option<Grant>>,
) -> ResultType<()> {
    let mut sequence = 0_u64;
    loop {
        reader.decoder_mut().set_max_packet_length(DESCRIPTOR_BYTES);
        let bytes = next_frame(reader).await?;
        match serde_json::from_slice(&bytes)? {
            Descriptor::Close(reason) => {
                control.abort(reason);
                return Ok(());
            }
            Descriptor::Grant(grant) => {
                sequence = sequence
                    .checked_add(1)
                    .context("Desktop CM grants exhausted")?;
                grant.verify(control.0.probe, sequence, control.0.host.is_none())?;
                {
                    let mut active = incoming.lock().unwrap();
                    ensure!(active.is_none(), "Desktop CM grant arrived before return");
                    *active = Some(grant);
                }
                reader
                    .decoder_mut()
                    .set_max_packet_length(grant.bytes as usize);
                let body = time::timeout(RESPONSE_TIMEOUT, next_frame(reader)).await??;
                ensure!(
                    body.len() == grant.bytes as usize,
                    "Invalid Desktop CM body size"
                );
                let data = grant.kind.decode(&body)?;
                if control.0.host.is_some() {
                    control.check_peer_action(&data)?;
                }
                events
                    .try_send(Event {
                        data: Some(data),
                        grant,
                        returns: returns.clone(),
                        control: control.clone(),
                    })
                    .map_err(|_| anyhow!("Desktop CM event owner unavailable"))?;
            }
            Descriptor::Return(grant) => acks
                .try_send(grant)
                .map_err(|_| anyhow!("Unexpected Desktop CM grant return"))?,
            Descriptor::Ready(_) => return Err(anyhow!("Unexpected Desktop CM readiness")),
        }
    }
}

async fn write_records<W: AsyncWrite + Unpin>(
    writer: &mut FramedWrite<W, BytesCodec>,
    probe: Probe,
    outgoing: &mut mpsc::Receiver<Body>,
    returns: &mut mpsc::Receiver<Grant>,
    acknowledgements: &mut mpsc::Receiver<Grant>,
    incoming: &Mutex<Option<Grant>>,
    writing: &mut bool,
) -> ResultType<()> {
    let mut sequence = 0_u64;
    let mut in_flight: Option<(Grant, OwnedSemaphorePermit)> = None;
    loop {
        tokio::select! {
            biased;
            returned = returns.recv() => {
                let grant = returned.context("Desktop CM consumer closed")?;
                *writing = true;
                time::timeout(RESPONSE_TIMEOUT, write_descriptor(writer, Descriptor::Return(grant))).await??;
                return_grant(&mut incoming.lock().unwrap(), grant)?;
                *writing = false;
            }
            acknowledgement = acknowledgements.recv() => {
                let grant = acknowledgement.context("Desktop CM input closed")?;
                ensure!(
                    matches!(&in_flight, Some((expected, _)) if *expected == grant),
                    "Desktop CM return does not match the outstanding grant"
                );
                in_flight = None;
            }
            body = outgoing.recv(), if in_flight.is_none() => {
                let Body { kind, bytes, credit } = body.context("Desktop CM producer closed")?;
                sequence = sequence.checked_add(1).context("Desktop CM grants exhausted")?;
                let grant = Grant { generation: probe.generation, sequence, kind, bytes: bytes.len() as u32 };
                *writing = true;
                time::timeout(RESPONSE_TIMEOUT, async {
                    write_descriptor(writer, Descriptor::Grant(grant)).await?;
                    Ok::<_, hbb_common::anyhow::Error>(writer.send(bytes.into()).await?)
                }).await??;
                *writing = false;
                in_flight = Some((grant, credit));
            }
        }
    }
}

fn return_grant(active: &mut Option<Grant>, grant: Grant) -> ResultType<()> {
    ensure!(
        *active == Some(grant),
        "Desktop CM return has no matching grant"
    );
    *active = None;
    Ok(())
}

async fn next_frame<R: AsyncRead + Unpin>(
    reader: &mut FramedRead<R, BytesCodec>,
) -> ResultType<BytesMut> {
    Ok(reader.next().await.context("Desktop CM pipe closed")??)
}

async fn write_descriptor<W: AsyncWrite + Unpin>(
    writer: &mut FramedWrite<W, BytesCodec>,
    descriptor: Descriptor,
) -> ResultType<()> {
    let bytes = serde_json::to_vec(&descriptor)?;
    ensure!(
        bytes.len() <= DESCRIPTOR_BYTES,
        "Oversized Desktop CM descriptor"
    );
    writer.send(Bytes::from(bytes)).await?;
    Ok(())
}

struct PipeOwner<P: NativePipe> {
    pipe: P,
    control: Control,
}

impl<P: NativePipe> Drop for PipeOwner<P> {
    fn drop(&mut self) {
        self.control.abort(CloseReason::ControlLost);
        if let Err(error) = self.pipe.abort() {
            hbb_common::throttled_log!(
                Duration::from_secs(5),
                warn,
                "Desktop CM native abort failed: {error}"
            );
        }
    }
}

fn descriptor_codec() -> BytesCodec {
    let mut codec = BytesCodec::new();
    codec.set_max_packet_length(DESCRIPTOR_BYTES);
    codec
}

pub(crate) async fn begin(
    connection: ipc::ConnectionTmpl<parity_tokio_ipc::ConnectionClient>,
    binding: DesktopBinding,
    deadline: Instant,
) -> ResultType<HostDesktopCm> {
    let probe = binding.probe;
    let (driver, events) = Driver::new(probe, Some(binding.host));
    let control = driver.control.clone();
    let (pipe, ahead) = match connection.into_file_client(probe.selected_user_session) {
        Ok(parts) => parts,
        Err(error) => {
            control.abort(CloseReason::ControlLost);
            return Err(error);
        }
    };
    let (ready, received) = oneshot::channel();
    tokio::spawn(async move {
        let control = driver.control.clone();
        let mut owner = PipeOwner {
            pipe,
            control: control.clone(),
        };
        let (read, write) = tokio::io::split(&mut owner.pipe);
        let mut reader = FramedRead::new(Cursor::new(ahead).chain(read), descriptor_codec());
        let mut writer = FramedWrite::new(write, BytesCodec::new());
        let handshake = async {
            writer
                .send(Bytes::from(serde_json::to_vec(&Data::DesktopIoProbe(
                    probe,
                ))?))
                .await?;
            let bytes = next_frame(&mut reader).await?;
            #[cfg(windows)]
            let bytes = if bytes.as_ref()
                == serde_json::to_vec(&Data::ClipboardFile(clipboard::ClipboardFile::MonitorReady))?
            {
                next_frame(&mut reader).await?
            } else {
                bytes
            };
            verify_ready(&bytes, probe)
        };
        let result = tokio::select! {
            biased;
            _ = control.terminal() => Err(anyhow!("Desktop CM closed during readiness")),
            result = time::timeout_at(deadline, handshake) => result.context("Desktop CM readiness timed out").and_then(|result| result),
        };
        if result.is_err() {
            control.abort(CloseReason::ControlLost);
            let _ = ready.send(result);
            return;
        }
        if ready.send(Ok(())).is_ok() {
            driver.run(reader, writer).await;
        }
    });
    received
        .await
        .context("Desktop CM readiness interrupted")??;
    ensure!(control.current(), "Desktop CM closed during readiness");
    Ok(HostDesktopCm { control, events })
}

pub(crate) async fn run<T: InvokeUiCM>(
    connection: ipc::Connection,
    mut ui: ConnectionManager<T>,
    probe: Probe,
) {
    if let Err(error) = run_cm(connection, &mut ui, probe).await {
        hbb_common::throttled_log!(
            Duration::from_secs(5),
            warn,
            "Desktop CM negotiation ended: {error}"
        );
    }
}

async fn run_cm<T: InvokeUiCM>(
    connection: ipc::Connection,
    ui: &mut ConnectionManager<T>,
    probe: Probe,
) -> ResultType<()> {
    let (pipe, ahead) = connection.into_file_server()?;
    let (driver, mut events) = Driver::new(probe, None);
    let control = driver.control.clone();
    let mut owner = PipeOwner {
        pipe,
        control: control.clone(),
    };
    #[cfg(unix)]
    let seat = unsafe { hbb_common::libc::geteuid() };
    #[cfg(windows)]
    let seat =
        crate::platform::get_current_process_session_id().context("Missing Desktop CM seat")?;
    probe.validate(seat)?;
    let sink = ui
        .desktop_sink()
        .context("Missing selected Desktop CM UI sink")?;

    let (read, write) = tokio::io::split(&mut owner.pipe);
    let reader = FramedRead::new(Cursor::new(ahead).chain(read), descriptor_codec());
    let mut writer = FramedWrite::new(write, BytesCodec::new());
    time::timeout(
        RESPONSE_TIMEOUT,
        write_descriptor(&mut writer, Descriptor::Ready(probe)),
    )
    .await??;
    let mut row = false;
    let result = tokio::select! {
        biased;
        () = driver.run(reader, writer) => Ok(()),
        result = drive_ui(ui, &sink, &control, &mut events, &mut row) => result,
    };
    if result.is_err() {
        control.abort(CloseReason::ControlLost);
    }
    drop(owner);
    if row {
        let close = *control.0.terminal.borrow() != Some(CloseReason::Disconnected);
        ui.remove_desktop_connection(&sink, probe.connection, &control, close);
    }
    result
}

async fn drive_ui<T: InvokeUiCM>(
    ui: &mut ConnectionManager<T>,
    sink: &DesktopCmSink,
    control: &Control,
    events: &mut mpsc::Receiver<Event>,
    row: &mut bool,
) -> ResultType<()> {
    loop {
        let mut event = events.recv().await.context("Desktop CM driver closed")?;
        let Some(data) = event.take_data() else {
            return Ok(());
        };
        match data {
            Data::Login { .. } => {
                control.checked_login(&data)?;
                ui.desktop_login(sink, data, control.clone(), *row)?;
                *row = true;
            }
            Data::SwitchPermission { name, enabled } => {
                ensure!(
                    name == "keyboard" && enabled && control.permits_keyboard(),
                    "Desktop CM update exceeds the permission ceiling"
                );
                let mut login = control.0.login.lock().unwrap();
                if control
                    .with_open_decision(|| login.keyboard = true)
                    .is_none()
                {
                    return Ok(());
                }
            }
            Data::ClickTime(ms) => {
                if !control.apply_click_time(ms) {
                    return Ok(());
                }
            }
            Data::ChatMessage { text } => {
                ui.desktop_chat(sink, control.0.probe.connection, control, text)?;
            }
            _ => return Err(anyhow!("Unexpected Desktop CM host event")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn probe() -> Probe {
        Probe {
            version: VERSION,
            connection: 6,
            selected_user_session: 501,
            generation: 41,
            ceilings: KEYBOARD,
            frame_bytes: FRAME_BYTES as u32,
            pending_bodies: PENDING_BODIES as u8,
        }
    }

    #[test]
    fn readiness_requires_the_same_version_seat_lifetime_and_limits() {
        let expected = probe();
        assert!(expected.validate(501).is_ok());
        assert!(expected.validate(502).is_err());
        let unsupported = Probe {
            version: VERSION + 1,
            ..expected
        };
        assert!(unsupported.validate(501).is_err());
        let ready = |probe| serde_json::to_vec(&Descriptor::Ready(probe)).unwrap();
        assert!(verify_ready(&ready(expected), expected).is_ok());
        for other in [
            unsupported,
            Probe {
                connection: 7,
                ..expected
            },
            Probe {
                selected_user_session: 502,
                ..expected
            },
            Probe {
                generation: 42,
                ..expected
            },
            Probe {
                ceilings: 0,
                ..expected
            },
            Probe {
                frame_bytes: expected.frame_bytes - 1,
                ..expected
            },
            Probe {
                pending_bodies: expected.pending_bodies - 1,
                ..expected
            },
        ] {
            assert!(verify_ready(&ready(other), expected).is_err());
        }
    }

    #[test]
    fn stale_grant_cannot_transfer_or_return_a_body() {
        let probe = probe();
        let grant = Grant {
            generation: probe.generation,
            sequence: 1,
            kind: Kind::Authorize,
            bytes: 20,
        };
        assert!(grant.verify(probe, 1, false).is_ok());
        assert!(grant.verify(probe, 2, false).is_err());
        assert!(grant.verify(probe, 1, true).is_err());
        let stale = Grant {
            generation: probe.generation - 1,
            ..grant
        };
        assert!(stale.verify(probe, 1, false).is_err());
        let mut outstanding = Some(grant);
        assert!(return_grant(&mut outstanding, stale).is_err());
        assert!(return_grant(&mut outstanding, grant).is_ok());
        assert!(return_grant(&mut outstanding, grant).is_err());
        assert!(Kind::Authorize
            .decode(br#"{"t":"RawMessage","c":[]}"#)
            .is_err());
    }

    #[tokio::test]
    async fn accepted_permission_loss_retires_before_dispatch_with_a_full_body_queue() {
        let (driver, _events) = Driver::new(probe(), None);
        let control = driver.control;
        let permission = |enabled| Data::SwitchPermission {
            name: "keyboard".to_owned(),
            enabled,
        };
        control.cm_ui(&permission(false)).unwrap();
        assert!(control.current());
        control.cm_ui(&permission(true)).unwrap();
        for _ in 1..PENDING_BODIES {
            control.cm_ui(&Data::ClickTime(0)).unwrap();
        }
        let (returns, mut receipt) = mpsc::channel(1);
        let previous_click_time = crate::ui_cm_interface::get_click_time();
        let mut queued = Event {
            data: Some(Data::ClickTime(previous_click_time.wrapping_add(1))),
            grant: Grant {
                generation: probe().generation,
                sequence: 1,
                kind: Kind::ClickTime,
                bytes: 32,
            },
            returns,
            control: control.clone(),
        };
        let Some(Data::ClickTime(taken)) = queued.take_data() else {
            panic!("Expected an admitted click time");
        };
        control.cm_ui(&permission(false)).unwrap();
        assert_eq!(control.terminal().await, CloseReason::PermissionChanged);
        assert!(!control.apply_click_time(taken));
        assert_eq!(
            crate::ui_cm_interface::get_click_time(),
            previous_click_time
        );
        drop(queued);
        assert!(receipt.try_recv().is_err());
    }
}
