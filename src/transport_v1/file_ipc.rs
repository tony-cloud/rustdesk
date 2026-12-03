//! Local file records on the authenticated connection-manager pipe.

mod controls;
mod requests;

use super::{
    authority::AuthorityCheck,
    host::HostAdmission,
    recovery::{guarded_file, FileStop, Terminal},
    session::{RecordBudget, RecordClass, RecordPermit},
};
use base::{fs::FILE_BLOCK_SIZE, message_proto::LoginRequest};
use hbb_common::{
    anyhow::{anyhow, ensure, Context},
    bytes::BytesMut,
    futures::FutureExt,
    tokio::{
        self,
        io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
        sync::{mpsc, oneshot, watch},
        time::{self, Instant},
    },
    transport_v1::quic::LegControl,
    ResultType, Stream,
};
use serde::{Deserialize, Serialize};
use std::{
    future::{self, Future},
    io::{self, Cursor},
    pin::Pin,
    sync::{Arc, Mutex},
    task::Poll,
    time::Duration,
};

const VERSION: u32 = 1;
const RECOVERY_VERSION: u32 = 2;
const CONTROL_QUEUE: usize = 4 + 1; // Four critical controls and one optional presentation log.
const DESCRIPTOR_MAX: usize = 16 * 1024;
const METADATA_MAX: usize = 1024 * 1024;
const BLOCK_MAX: usize = FILE_BLOCK_SIZE + 64;
const ACK_TIMEOUT: Duration = Duration::from_millis(100);

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Binding {
    connection: i32,
    generation: u64,
}

/// Constructed by the host after matching the signed purpose to ordinary file login.
pub(crate) struct FileBinding {
    wire: Binding,
    leg: LegControl,
    budget: RecordBudget,
    pub(crate) selected_user_session: u32,
    recovery: Option<(FileStop, AuthorityCheck)>,
}

impl FileBinding {
    pub(crate) fn new(
        connection: i32,
        selected_user_session: u32,
        stream: &Stream,
        budget: RecordBudget,
        admission: &HostAdmission,
        login: &LoginRequest,
    ) -> ResultType<Self> {
        ensure!(
            connection > 0 && admission.current() && admission.matches_login(login, true, false),
            "Unverified file login"
        );
        budget.check_stream(stream)?;
        let leg = stream
            .quic_control()
            .context("Missing file transport leg")?
            .clone();
        Ok(Self {
            wire: Binding {
                connection,
                generation: hbb_common::rand::random(),
            },
            leg,
            budget,
            selected_user_session,
            recovery: None,
        })
    }

    pub(crate) fn attach_recovery(&mut self, stop: FileStop, check: AuthorityCheck) {
        self.recovery = Some((stop, check));
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Limits {
    metadata: u32,
    block: u32,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            metadata: METADATA_MAX as u32,
            block: BLOCK_MAX as u32,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Probe {
    version: u32,
    binding: Binding,
    limits: Limits,
}

impl Probe {
    fn matches_ready(self, bytes: &[u8]) -> bool {
        matches!(serde_json::from_slice(bytes), Ok(Descriptor::Ready(ready)) if ready == self)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub(crate) enum Operation {
    List,
    EmptyDirs,
    RecursiveList,
    OpenRead,
    OpenWindow,
    ReadStep,
    NewWrite,
    WriteBlock,
    WriteDone,
    WriteError,
    WriteOffset,
    CheckDigest,
    Confirm,
    ConfirmRead,
    NextWindow,
    StopWindow,
    CancelWrite,
    CancelRead,
    CreateDir,
    Rename,
    RemoveDir,
    RemoveFile,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub(crate) enum ResultKind {
    None,
    Directory,
    EmptyDirs,
    Block,
    Digest,
    Done,
    Error,
    Confirm,
}

impl Operation {
    fn producer_bytes(self, output: usize) -> usize {
        match self {
            Self::List
            | Self::EmptyDirs
            | Self::RecursiveList
            | Self::OpenRead
            | Self::OpenWindow => 4 * METADATA_MAX + output,
            Self::RemoveDir => 2 * METADATA_MAX + output,
            _ => 2 * output,
        }
    }

    fn opens_job(self) -> bool {
        matches!(self, Self::NewWrite | Self::OpenRead | Self::OpenWindow)
    }

    fn result_bound(self, limits: Limits) -> usize {
        match self {
            Self::List
            | Self::EmptyDirs
            | Self::RecursiveList
            | Self::OpenRead
            | Self::OpenWindow => limits.metadata as usize,
            Self::ReadStep => limits.block as usize,
            _ => DESCRIPTOR_MAX,
        }
    }

    fn input_bound(self, limits: Limits) -> usize {
        match self {
            Self::NewWrite => limits.metadata as usize,
            Self::WriteBlock => limits.block as usize,
            _ => DESCRIPTOR_MAX,
        }
    }

    fn allows(self, kind: ResultKind) -> bool {
        use ResultKind::*;
        if kind == Error {
            return true;
        }
        match self {
            Self::List | Self::RecursiveList | Self::OpenRead | Self::OpenWindow => {
                kind == Directory
            }
            Self::EmptyDirs => kind == EmptyDirs,
            Self::ReadStep => matches!(kind, None | Block | Done | Digest),
            Self::CheckDigest => matches!(kind, None | Confirm | Digest),
            Self::CreateDir
            | Self::Rename
            | Self::RemoveDir
            | Self::RemoveFile
            | Self::WriteDone => matches!(kind, Done | None),
            _ => kind == None,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Grant {
    binding: Binding,
    sequence: u64,
    epoch: u64,
    pub(crate) operation: Operation,
    pub(crate) job: i32,
    pub(crate) file: i32,
    input: u32,
    plaintext: u32,
    retained: u32,
}

impl Grant {
    pub(crate) fn connection(&self) -> i32 {
        self.binding.connection
    }

    pub(crate) fn plaintext_limit(&self) -> usize {
        self.plaintext as usize
    }
    pub(crate) fn producer_memory_limit(&self) -> usize {
        self.operation.producer_bytes(self.plaintext_limit())
    }

    fn new(
        binding: Binding,
        sequence: u64,
        epoch: u64,
        operation: Operation,
        job: i32,
        file: i32,
        input: usize,
        limits: Limits,
    ) -> ResultType<Self> {
        ensure!(
            sequence > 0 && input <= operation.input_bound(limits),
            "Invalid CM file request size"
        );
        let output = operation.result_bound(limits);
        // Both endpoints retain staging. The producer allowance also covers bounded
        // enumeration/compression and the result's serialization before IPC handoff.
        let retained = operation.producer_bytes(output)
            + 2 * output
            + 2 * input
            + 2 * DESCRIPTOR_MAX
            + match operation {
                Operation::NewWrite => METADATA_MAX,
                Operation::WriteBlock => super::FILE_WRITE_WORKSPACE_BYTES,
                _ => 0,
            };
        Ok(Self {
            binding,
            sequence,
            epoch,
            operation,
            job,
            file,
            input: u32::try_from(input)?,
            plaintext: u32::try_from(output)?,
            retained: u32::try_from(retained)?,
        })
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub(crate) enum Disposition {
    Flushed,
    Discarded,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub(crate) enum CloseReason {
    Peer,
    Disconnected,
    WindowClosed,
    ControlLost,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
enum Descriptor {
    Ready(Probe),
    Login(u32),
    FileLog(u32),
    Authorize,
    ClickTime(i64),
    Request(Grant),
    Cancel(Grant),
    CancelJob(Grant),
    Cancelled(Grant),
    Result {
        grant: Grant,
        kind: ResultKind,
        length: u32,
    },
    Release {
        grant: Grant,
        outcome: Disposition,
    },
    Narrow(u64),
    FenceAck(u64),
    Enable(u64),
    Close(CloseReason),
}

fn frame_header(length: usize) -> ResultType<([u8; 4], usize)> {
    let count = match length {
        0..=63 => 1,
        64..=16383 => 2,
        16384..=4194303 => 3,
        4194304..=1073741823 => 4,
        _ => return Err(anyhow!("Oversized file IPC frame")),
    };
    let value = ((length as u32) << 2) | (count as u32 - 1);
    Ok((value.to_le_bytes(), count))
}

async fn frame_length(reader: &mut (impl AsyncRead + Unpin)) -> ResultType<usize> {
    let mut bytes = [0; 4];
    reader.read_exact(&mut bytes[..1]).await?;
    let count = usize::from(bytes[0] & 3) + 1;
    reader.read_exact(&mut bytes[1..count]).await?;
    Ok((u32::from_le_bytes(bytes) >> 2) as usize)
}

async fn read_descriptor(
    reader: &mut (impl AsyncRead + Unpin),
    storage: &mut [u8],
) -> ResultType<Descriptor> {
    let length = frame_length(reader).await?;
    let bytes = storage
        .get_mut(..length)
        .context("Oversized file IPC descriptor")?;
    reader.read_exact(bytes).await?;
    Ok(serde_json::from_slice(bytes)?)
}

async fn read_body(
    reader: &mut (impl AsyncRead + Unpin),
    length: usize,
    mut storage: Vec<u8>,
) -> ResultType<Vec<u8>> {
    ensure!(
        length <= storage.capacity() && frame_length(reader).await? == length,
        "File IPC body exceeds its grant"
    );
    storage.resize(length, 0);
    reader.read_exact(&mut storage).await?;
    Ok(storage)
}

async fn write_frame(writer: &mut (impl AsyncWrite + Unpin), bytes: &[u8]) -> ResultType<()> {
    let (header, count) = frame_header(bytes.len())?;
    writer.write_all(&header[..count]).await?;
    writer.write_all(bytes).await?;
    Ok(())
}

struct Packet {
    descriptor: Descriptor,
    body: Option<Vec<u8>>,
}

impl Packet {
    fn control(descriptor: Descriptor) -> Self {
        Self {
            descriptor,
            body: None,
        }
    }

    fn control_wire(self) -> ResultType<Vec<u8>> {
        let descriptor = serde_json::to_vec(&self.descriptor)?;
        let body_len = self.body.as_ref().map_or(0, Vec::len);
        ensure!(
            descriptor.len() <= DESCRIPTOR_MAX && body_len <= DESCRIPTOR_MAX,
            "Oversized file IPC control"
        );
        // Mio retains a submitted pipe write until IOCP reports completion.
        // Submit the complete bounded control together, including both frame headers.
        let mut wire = Vec::with_capacity(8 + descriptor.len() + body_len);
        for frame in std::iter::once(descriptor.as_slice()).chain(self.body.as_deref()) {
            let (header, count) = frame_header(frame.len())?;
            wire.extend_from_slice(&header[..count]);
            wire.extend_from_slice(frame);
        }
        Ok(wire)
    }

    async fn write_control(self, writer: &mut (impl AsyncWrite + Unpin)) -> ResultType<()> {
        writer.write_all(&self.control_wire()?).await?;
        writer.flush().await?;
        Ok(())
    }

    async fn write_record(
        self,
        writer: &mut (impl AsyncWrite + Unpin),
        endpoint: &Endpoint,
        control: &Control,
    ) -> ResultType<()> {
        let (grant, slot) = match (self.descriptor, endpoint) {
            (Descriptor::Request(grant), Endpoint::Host { slot }) => (grant, Some(slot)),
            (Descriptor::Result { grant, .. }, Endpoint::Cm { .. }) => (grant, None),
            _ => return Err(anyhow!("Unexpected outgoing file record")),
        };
        let descriptor = serde_json::to_vec(&self.descriptor)?;
        ensure!(
            descriptor.len() <= DESCRIPTOR_MAX,
            "Oversized file IPC descriptor"
        );
        let (header, count) = frame_header(descriptor.len())?;
        let mut wake = control.wake.subscribe();
        let first = loop {
            // Linearize the first accepted byte with a local permission change. A
            // Pending first write leaves the record entirely withdrawable.
            let start = std::future::poll_fn(|cx| {
                let mut submit = || {
                    let slot = slot.map(|slot| slot.lock().unwrap());
                    let mut fence = control.fence.lock().unwrap();
                    if fence.terminal.is_some() {
                        return Poll::Ready(Err(anyhow!("File IPC writer closed")));
                    }
                    if let Some(slot) = &slot {
                        let Some(active) = slot.as_ref().filter(|s| s.grant == grant) else {
                            return Poll::Ready(Err(anyhow!("Missing unsent file grant")));
                        };
                        if active.revoked {
                            return Poll::Ready(Ok(None));
                        }
                    }
                    if fence.denied || grant.epoch != fence.sequence {
                        return Poll::Ready(Ok(None));
                    }
                    match Pin::new(&mut *writer).poll_write(cx, &header[..count]) {
                        Poll::Ready(Ok(0)) => Poll::Ready(Err(anyhow!("File IPC writer closed"))),
                        Poll::Ready(Ok(n)) => {
                            fence.writing = Writing::Record;
                            Poll::Ready(Ok(Some(n)))
                        }
                        Poll::Ready(Err(error)) => Poll::Ready(Err(error.into())),
                        Poll::Pending => Poll::Pending,
                    }
                };
                match control.recovery.as_ref() {
                    Some((_, check)) => check
                        .with_current(|_| submit())
                        .unwrap_or_else(|| Poll::Ready(Err(Terminal::Revoked.into()))),
                    None => submit(),
                }
            });
            tokio::select! {
                biased;
                n = start => break n?,
                _ = wake.changed() => {}
            }
        };
        let Some(first) = first else {
            if let Some(slot) = slot {
                let mut slot = slot.lock().unwrap();
                ensure!(
                    slot.as_ref()
                        .is_some_and(|s| s.grant == grant && !s.delivered),
                    "Missing retired file grant"
                );
                slot.take();
            } else {
                control.urgent(Descriptor::Cancelled(grant))?;
            }
            return Ok(());
        };
        writer.write_all(&header[first..count]).await?;
        writer.write_all(&descriptor).await?;
        if let Some(body) = self.body {
            write_frame(writer, &body).await?;
        }
        writer.flush().await?;
        let mut fence = control.fence.lock().unwrap();
        fence.writing = Writing::Idle;
        if slot.is_some() {
            fence.last_grant_written = grant.sequence;
        }
        Ok(())
    }

    #[cfg(test)]
    async fn write(self, writer: &mut (impl AsyncWrite + Unpin)) -> ResultType<()> {
        let bytes = serde_json::to_vec(&self.descriptor)?;
        ensure!(
            bytes.len() <= DESCRIPTOR_MAX,
            "Oversized local file descriptor"
        );
        write_frame(writer, &bytes).await?;
        if let Some(body) = self.body {
            write_frame(writer, &body).await?;
        }
        writer.flush().await?;
        Ok(())
    }
}

pub(crate) trait NativePipe: AsyncRead + AsyncWrite + Unpin + Send + 'static {
    fn abort(&self) -> io::Result<()>;
}

#[cfg(unix)]
impl NativePipe for parity_tokio_ipc::Connection {
    fn abort(&self) -> io::Result<()> {
        use std::os::fd::AsRawFd;
        let result =
            unsafe { hbb_common::libc::shutdown(self.as_raw_fd(), hbb_common::libc::SHUT_RDWR) };
        if result == 0 {
            return Ok(());
        }
        let error = io::Error::last_os_error();
        if error.kind() == io::ErrorKind::NotConnected {
            Ok(())
        } else {
            Err(error)
        }
    }
}

#[cfg(windows)]
impl NativePipe for parity_tokio_ipc::Connection {
    fn abort(&self) -> io::Result<()> {
        match self.disconnect() {
            Err(error)
                if error.raw_os_error()
                    == Some(windows::Win32::Foundation::ERROR_PIPE_NOT_CONNECTED.0 as i32) =>
            {
                Ok(())
            }
            result => result,
        }
    }
}

#[cfg(windows)]
impl NativePipe for parity_tokio_ipc::ConnectionClient {
    fn abort(&self) -> io::Result<()> {
        use std::os::windows::io::AsRawHandle;
        use windows::Win32::{
            Foundation::{ERROR_NOT_FOUND, HANDLE},
            System::IO::CancelIoEx,
        };
        match unsafe { CancelIoEx(HANDLE(self.as_raw_handle()), None) } {
            Ok(()) => Ok(()),
            Err(error) if error.code() == windows::core::HRESULT::from_win32(ERROR_NOT_FOUND.0) => {
                Ok(())
            }
            Err(error) => Err(io::Error::other(error)),
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Writing {
    Idle,
    Control,
    Record,
}

#[derive(Clone, Copy)]
struct PendingAck {
    deadline: Instant,
    previous_epoch: u64,
}

type Priority = (Instant, Packet);

struct Fence {
    terminal: Option<CloseReason>,
    denied: bool,
    sequence: u64,
    awaiting_ack: Option<PendingAck>,
    writing: Writing,
    last_grant_written: u64,
    acked: bool,
    enable_after_ack: bool,
}

#[derive(Clone)]
pub(crate) struct Control {
    binding: Binding,
    fence: Arc<Mutex<Fence>>,
    wake: watch::Sender<u64>,
    priority: mpsc::Sender<Priority>,
    leg: Option<LegControl>,
    recovery: Option<(FileStop, AuthorityCheck)>,
    selected_recovery: bool,
}

impl Control {
    pub(crate) fn abort(&self, reason: CloseReason) {
        if let Some((stop, _)) = &self.recovery {
            stop.retire();
        }
        let mut fence = self.fence.lock().unwrap();
        if fence.terminal.is_none() {
            fence.terminal = Some(reason);
            if let Some(leg) = &self.leg {
                leg.close();
            }
            self.wake
                .send_modify(|value| *value = value.wrapping_add(1));
        }
    }

    fn recovery_check(&self) -> Option<&AuthorityCheck> {
        self.recovery.as_ref().map(|(_, check)| check)
    }

    pub(crate) fn admits_files(&self) -> bool {
        self.file_epoch().is_some()
    }

    fn file_epoch(&self) -> Option<u64> {
        let fence = self.fence.lock().unwrap();
        (fence.terminal.is_none()
            && !fence.denied
            && !self.leg.as_ref().is_some_and(LegControl::is_closed))
        .then_some(fence.sequence)
    }

    pub(crate) fn grant_admitted(&self, grant: Grant) -> bool {
        self.binding == grant.binding && self.file_epoch() == Some(grant.epoch)
    }

    pub(crate) fn selected_recovery(&self) -> bool {
        self.selected_recovery
    }

    pub(crate) fn with_grant<T>(&self, grant: Grant, submit: impl FnOnce() -> T) -> Option<T> {
        if !self.selected_recovery() {
            return self.grant_admitted(grant).then(submit);
        }
        let fence = self.fence.lock().unwrap();
        (self.binding == grant.binding
            && fence.terminal.is_none()
            && !fence.denied
            && fence.sequence == grant.epoch
            && !self.leg.as_ref().is_some_and(LegControl::is_closed))
        .then(submit)
    }

    pub(crate) fn same_attachment(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.fence, &other.fence)
    }

    fn queue_control(&self, packet: Packet) -> ResultType<()> {
        self.priority
            .try_send((Instant::now() + ACK_TIMEOUT, packet))
            .map_err(|_| anyhow!("File IPC control queue unavailable"))
    }

    fn queue_log(&self, bytes: Vec<u8>) {
        // Serialize optional senders so at most one queued log occupies the fifth slot.
        let fence = self.fence.lock().unwrap();
        if fence.terminal.is_none()
            && fence.writing == Writing::Idle
            && self.priority.capacity() == CONTROL_QUEUE
        {
            let _ = self.queue_control(Packet {
                descriptor: Descriptor::FileLog(bytes.len() as u32),
                body: Some(bytes),
            });
        }
    }

    fn urgent(&self, descriptor: Descriptor) -> ResultType<()> {
        if let Err(error) = self.queue_control(Packet::control(descriptor)) {
            // Some callers still own their grant lock. The pipe driver observes this close
            // and retires the recovery authority after the grant lock is released.
            match (&self.recovery, &self.leg) {
                (Some(_), Some(leg)) => leg.close(),
                _ => self.abort(CloseReason::ControlLost),
            }
            return Err(error);
        }
        Ok(())
    }

    pub(crate) fn narrow(&self, sequence: u64) -> ResultType<()> {
        self.permission(false, Some(sequence))
    }

    fn permission(&self, enabled: bool, explicit: Option<u64>) -> ResultType<()> {
        let mut fence = self.fence.lock().unwrap();
        ensure!(fence.terminal.is_none(), "CM file attachment closed");
        let descriptor = if enabled {
            if !fence.denied {
                return Ok(());
            }
            if fence.awaiting_ack.is_some() && explicit.is_none() {
                fence.enable_after_ack = true;
                return Ok(());
            }
            ensure!(
                fence.acked
                    && fence.awaiting_ack.is_none()
                    && explicit.map_or(true, |n| n == fence.sequence),
                "File permission acknowledgment is pending"
            );
            fence.denied = false;
            Descriptor::Enable(fence.sequence)
        } else {
            if fence.denied {
                fence.enable_after_ack = false;
                return Ok(());
            }
            let sequence = explicit
                .or_else(|| fence.sequence.checked_add(1))
                .context("CM permission numbers exhausted")?;
            ensure!(sequence > fence.sequence, "Stale file permission sequence");
            fence.awaiting_ack = Some(PendingAck {
                deadline: Instant::now() + ACK_TIMEOUT,
                previous_epoch: fence.sequence,
            });
            fence.denied = true;
            fence.sequence = sequence;
            fence.acked = false;
            Descriptor::Narrow(sequence)
        };
        let queued = fence.writing != Writing::Record
            && self.queue_control(Packet::control(descriptor)).is_ok();
        drop(fence);
        if !queued {
            self.abort(CloseReason::ControlLost);
            return Err(anyhow!(
                "File permission transition could not reach a frame boundary"
            ));
        }
        self.wake.send_modify(|n| *n = n.wrapping_add(1));
        Ok(())
    }

    /// The host calls this after revoking admission to protected work and retiring
    /// uncommitted output. If it cannot withdraw committed output it calls abort.
    pub(crate) fn acknowledge(&self, sequence: u64) -> ResultType<()> {
        let mut fence = self.fence.lock().unwrap();
        ensure!(
            fence.terminal.is_none()
                && fence.denied
                && fence.sequence == sequence
                && fence.awaiting_ack.is_none()
                && !fence.acked,
            "Stale file IPC fence acknowledgment"
        );
        fence.acked = true;
        drop(fence);
        self.urgent(Descriptor::FenceAck(sequence))
    }

    pub(crate) fn enable(&self, sequence: u64) -> ResultType<()> {
        self.permission(true, Some(sequence))
    }

    pub(crate) async fn terminal(&self) -> CloseReason {
        let mut wake = self.wake.subscribe();
        loop {
            let (terminal, deadline) = {
                let fence = self.fence.lock().unwrap();
                (fence.terminal, fence.awaiting_ack.map(|ack| ack.deadline))
            };
            if let Some(reason) = terminal {
                return reason;
            }
            let timeout = async {
                match deadline {
                    Some(deadline) => time::sleep_until(deadline).await,
                    None => std::future::pending::<()>().await,
                }
            };
            let leg_closed = async {
                if let Some(leg) = &self.leg {
                    leg.closed().await;
                } else {
                    std::future::pending::<()>().await;
                }
            };
            let authority_revoked = async {
                match self.recovery_check() {
                    Some(check) => {
                        check.revoked().await;
                    }
                    None => future::pending().await,
                }
            };
            tokio::select! {
                _ = wake.changed() => {},
                _ = leg_closed => self.abort(CloseReason::ControlLost),
                _ = authority_revoked => self.abort(CloseReason::ControlLost),
                _ = timeout => {
                    let timed_out = self.fence.lock().unwrap().awaiting_ack.is_some_and(|ack| ack.deadline <= Instant::now());
                    if timed_out { self.abort(CloseReason::ControlLost); }
                },
            }
        }
    }
}

pub(crate) enum ControlEvent {
    CancelJob(Grant),
    Narrow(u64),
    Acknowledged(u64),
    Enabled(u64),
    Ui(crate::ipc::Data),
}

struct HostSlot {
    grant: Grant,
    storage: Option<Vec<u8>>,
    permit: Option<RecordPermit>,
    result: Option<oneshot::Sender<GrantedResult>>,
    revoked: bool,
    delivered: bool,
}

pub(crate) struct GrantedResult {
    pub(crate) grant: Grant,
    pub(crate) kind: ResultKind,
    pub(crate) bytes: Vec<u8>,
    pub(crate) permit: RecordPermit,
}

pub(crate) struct HostIo {
    probe: Probe,
    selected_user_session: u32,
    budget: RecordBudget,
    sequence: u64,
    slot: Arc<Mutex<Option<HostSlot>>>,
    writer: mpsc::Sender<Packet>,
    pub(crate) control: Control,
    pub(crate) events: mpsc::Receiver<ControlEvent>,
}

impl HostIo {
    pub(crate) fn generation(&self) -> u64 {
        self.probe.binding.generation
    }

    pub(crate) fn matches_owner(&self, connection: i32, selected_user_session: u32) -> bool {
        self.probe.binding.connection == connection
            && self.selected_user_session == selected_user_session
            && self.control.admits_files()
    }

    pub(crate) fn idle(&self) -> bool {
        self.slot.lock().unwrap().is_none()
    }

    /// The builder runs only after reserving both input and result credit. The owner
    /// supplies an already charged request if one was retained pending admission.
    fn try_grant(
        &mut self,
        operation: Operation,
        job: i32,
        file: i32,
        input: usize,
        build: impl FnOnce() -> ResultType<Vec<u8>>,
    ) -> ResultType<(Grant, oneshot::Receiver<GrantedResult>)> {
        let epoch = self
            .control
            .file_epoch()
            .context("CM file work is fenced")?;
        let sequence = self
            .sequence
            .checked_add(1)
            .context("CM file request numbers exhausted")?;
        let grant = Grant::new(
            self.probe.binding,
            sequence,
            epoch,
            operation,
            job,
            file,
            input,
            self.probe.limits,
        )?;
        let delivery = self
            .writer
            .try_reserve()
            .context("CM file request queue unavailable")?;
        ensure!(
            self.slot.lock().unwrap().is_none(),
            "CM file grant already outstanding"
        );
        let permit = self.budget.try_reserve(
            RecordClass::Ordinary,
            grant.retained as usize,
            grant.plaintext as usize,
        )?;
        let mut storage = Vec::new();
        storage.try_reserve_exact(grant.plaintext as usize)?;
        let bytes = build()?;
        ensure!(
            bytes.len() == input && bytes.capacity() <= input,
            "CM file request differs from reservation"
        );
        ensure!(self.control.grant_admitted(grant), "CM file work is fenced");
        let authority = self.control.recovery_check().cloned();
        let submit = || {
            ensure!(self.control.grant_admitted(grant), "CM file work is fenced");
            let (sender, receiver) = oneshot::channel();
            *self.slot.lock().unwrap() = Some(HostSlot {
                grant,
                storage: Some(storage),
                permit: Some(permit),
                result: Some(sender),
                revoked: false,
                delivered: false,
            });
            self.sequence = sequence;
            delivery.send(Packet {
                descriptor: Descriptor::Request(grant),
                body: Some(bytes),
            });
            Ok((grant, receiver))
        };
        match authority.as_ref() {
            Some(check) => check.with_current(|_| submit()).ok_or(Terminal::Revoked)?,
            None => submit(),
        }
    }

    pub(crate) fn cancel_current(&self, grant: Grant) -> ResultType<()> {
        let mut slot_guard = self.slot.lock().unwrap();
        let Some(slot) = slot_guard
            .as_mut()
            .filter(|s| s.grant == grant && !s.revoked)
        else {
            return Ok(());
        };
        if !self.control.grant_admitted(grant) {
            return Ok(());
        }
        slot.revoked = true;
        drop(slot.result.take());
        let fence = self.control.fence.lock().unwrap();
        if fence.last_grant_written != grant.sequence {
            if fence.writing != Writing::Record {
                self.control.wake.send_modify(|n| *n = n.wrapping_add(1));
                return Ok(());
            }
            drop(fence);
            drop(slot_guard);
            self.control.abort(CloseReason::ControlLost);
            return Err(anyhow!(
                "File request cancellation before its frame boundary"
            ));
        }
        drop(fence);
        self.control.urgent(Descriptor::Cancel(grant))
    }

    pub(crate) fn cancel_job(&self, origin: Grant) -> ResultType<()> {
        ensure!(
            origin.binding == self.probe.binding
                && origin.operation.opens_job()
                && origin.sequence <= self.sequence,
            "Stale CM file job"
        );
        self.control.urgent(Descriptor::CancelJob(origin))
    }

    pub(crate) fn current(&self, grant: Grant) -> bool {
        self.control.grant_admitted(grant)
            && self
                .slot
                .lock()
                .unwrap()
                .as_ref()
                .is_some_and(|s| s.grant == grant && !s.revoked)
    }

    pub(crate) fn discard_delivered(&mut self, grant: Grant) -> ResultType<bool> {
        let delivered = self
            .slot
            .lock()
            .unwrap()
            .as_ref()
            .is_some_and(|s| s.grant == grant && s.delivered);
        if delivered {
            // Only the host owner releases a delivered slot.
            self.finish(grant, Disposition::Discarded)?;
        }
        Ok(delivered)
    }

    pub(crate) fn finish(&mut self, grant: Grant, outcome: Disposition) -> ResultType<()> {
        let mut slot = self.slot.lock().unwrap();
        ensure!(
            slot.as_ref().is_some_and(|s| s.grant == grant
                && s.delivered
                && ((!s.revoked && self.control.grant_admitted(grant))
                    || outcome == Disposition::Discarded)),
            "Stale CM file receipt"
        );
        self.control
            .urgent(Descriptor::Release { grant, outcome })?;
        slot.take();
        Ok(())
    }
}

impl Drop for HostIo {
    fn drop(&mut self) {
        self.control.abort(CloseReason::ControlLost);
    }
}

struct CmState {
    staging: Option<Vec<u8>>,
    sequence: u64,
    active: Option<Grant>,
    responded: bool,
    cancelled: bool,
}

pub(crate) struct CmRequest {
    pub(crate) grant: Grant,
    bytes: Vec<u8>,
}

pub(crate) enum CmEvent {
    Request(CmRequest),
    Released(Grant, Disposition, bool),
}

pub(crate) struct CmIo {
    state: Arc<Mutex<CmState>>,
    writer: mpsc::Sender<Packet>,
    pub(crate) control: Control,
    pub(crate) events: mpsc::Receiver<CmEvent>,
    pub(crate) controls: mpsc::Receiver<ControlEvent>,
}

#[derive(Clone)]
pub(crate) struct CmGrantGuard {
    state: Arc<Mutex<CmState>>,
    control: Control,
    grant: Grant,
}

impl CmGrantGuard {
    pub(crate) fn selected_recovery(&self) -> bool {
        self.control.selected_recovery()
    }

    pub(crate) fn submit<T>(&self, submit: impl FnOnce() -> T) -> ResultType<T> {
        if !self.selected_recovery() {
            return Ok(submit());
        }
        let state = self.state.lock().unwrap();
        ensure!(
            state.active == Some(self.grant) && !state.cancelled && !state.responded,
            "CM file request revoked"
        );
        self.control
            .with_grant(self.grant, submit)
            .context("CM file request revoked")
    }

    pub(crate) async fn submit_async<T>(
        &self,
        operation: impl Future<Output = T>,
    ) -> ResultType<T> {
        if !self.selected_recovery() {
            return Ok(operation.await);
        }
        let mut operation = std::pin::pin!(operation);
        future::poll_fn(|cx| match self.submit(|| operation.as_mut().poll(cx)) {
            Ok(Poll::Ready(value)) => Poll::Ready(Ok(value)),
            Ok(Poll::Pending) => Poll::Pending,
            Err(error) => Poll::Ready(Err(error)),
        })
        .await
    }

    pub(crate) fn current(&self) -> bool {
        let state = self.state.lock().unwrap();
        state.active == Some(self.grant)
            && !state.cancelled
            && !state.responded
            && self.control.grant_admitted(self.grant)
    }
}

impl CmIo {
    pub(crate) fn guard(&self, grant: Grant) -> CmGrantGuard {
        CmGrantGuard {
            state: self.state.clone(),
            control: self.control.clone(),
            grant,
        }
    }

    pub(crate) fn current(&self, grant: Grant) -> bool {
        self.guard(grant).current()
    }

    pub(crate) fn discard(&self, mut request: CmRequest) -> ResultType<()> {
        let grant = request.grant;
        let mut state = self.state.lock().unwrap();
        ensure!(
            state.active == Some(grant)
                && !state.responded
                && (state.cancelled || !self.control.grant_admitted(grant)),
            "Discarding a live file request"
        );
        request.bytes.clear();
        state.staging = Some(request.bytes);
        state.responded = true;
        self.control.urgent(Descriptor::Cancelled(grant))
    }

    pub(crate) fn respond(
        &self,
        mut request: CmRequest,
        kind: ResultKind,
        body: Vec<u8>,
    ) -> ResultType<()> {
        let grant = request.grant;
        ensure!(
            grant.operation.allows(kind)
                && body.capacity() <= grant.plaintext as usize
                && (kind != ResultKind::None || body.is_empty()),
            "CM file response exceeds its grant"
        );
        validate_result(grant, kind, &body)?;
        let mut state = self.state.lock().unwrap();
        ensure!(
            state.active == Some(grant) && !state.responded,
            "CM file response has been fenced"
        );
        request.bytes.clear();
        state.staging = Some(request.bytes);
        state.responded = true;
        if state.cancelled || !self.control.grant_admitted(grant) {
            return self.control.urgent(Descriptor::Cancelled(grant));
        }
        let packet = Packet {
            descriptor: Descriptor::Result {
                grant,
                kind,
                length: body.len() as u32,
            },
            body: Some(body),
        };
        if self.writer.try_send(packet).is_err() {
            self.control.abort(CloseReason::ControlLost);
            return Err(anyhow!("CM file result queue unavailable"));
        }
        Ok(())
    }
}

impl Drop for CmIo {
    fn drop(&mut self) {
        self.control.abort(CloseReason::ControlLost);
    }
}

struct Channels {
    control: Control,
    priority: mpsc::Receiver<Priority>,
    writer: mpsc::Sender<Packet>,
    records: mpsc::Receiver<Packet>,
    event_tx: mpsc::Sender<ControlEvent>,
    event_rx: mpsc::Receiver<ControlEvent>,
}

impl Channels {
    fn new(binding: Binding, leg: Option<LegControl>) -> Self {
        let (urgent, priority) = mpsc::channel(CONTROL_QUEUE);
        let (writer, records) = mpsc::channel(1);
        let (event_tx, event_rx) = mpsc::channel(CONTROL_QUEUE);
        let (wake, _) = watch::channel(0);
        Self {
            control: Control {
                binding,
                fence: Arc::new(Mutex::new(Fence {
                    terminal: None,
                    denied: false,
                    sequence: 0,
                    awaiting_ack: None,
                    writing: Writing::Idle,
                    last_grant_written: 0,
                    acked: false,
                    enable_after_ack: false,
                })),
                wake,
                priority: urgent,
                leg,
                recovery: None,
                selected_recovery: false,
            },
            priority,
            writer,
            records,
            event_tx,
            event_rx,
        }
    }
}

/// The owner retains the original handle until native abort has been issued. Dropping
/// this guard also covers runtime shutdown or task cancellation during negotiation.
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
                "File IPC native abort failed: {error}"
            );
        }
    }
}

struct Driver {
    control: Control,
    priority: mpsc::Receiver<Priority>,
    records: mpsc::Receiver<Packet>,
    events: mpsc::Sender<ControlEvent>,
}

enum Endpoint {
    Host {
        slot: Arc<Mutex<Option<HostSlot>>>,
    },
    Cm {
        state: Arc<Mutex<CmState>>,
        events: mpsc::Sender<CmEvent>,
    },
}

impl Endpoint {
    async fn read(
        &self,
        reader: &mut (impl AsyncRead + Unpin),
        probe: Probe,
        control: &Control,
        controls: &mpsc::Sender<ControlEvent>,
    ) -> ResultType<()> {
        let mut descriptor = vec![0; DESCRIPTOR_MAX];
        loop {
            let incoming = read_descriptor(reader, &mut descriptor).await?;
            match (self, incoming) {
                (Self::Cm { .. }, Descriptor::Login(length) | Descriptor::FileLog(length)) => {
                    let length = length as usize;
                    ensure!(
                        length <= DESCRIPTOR_MAX && frame_length(reader).await? == length,
                        "Invalid CM file login body"
                    );
                    reader.read_exact(&mut descriptor[..length]).await?;
                    let login = matches!(incoming, Descriptor::Login(_));
                    if login || controls.capacity() == CONTROL_QUEUE {
                        let data = controls::decode_ui(
                            &descriptor[..length],
                            probe.binding.connection,
                            login,
                        )?;
                        if login {
                            controls
                                .try_send(ControlEvent::Ui(data))
                                .context("CM file UI owner unavailable")?;
                        } else {
                            let _ = controls.try_send(ControlEvent::Ui(data));
                        }
                    }
                }
                (Self::Cm { state, .. }, Descriptor::CancelJob(origin)) => {
                    ensure!(
                        origin.binding == probe.binding
                            && origin.operation.opens_job()
                            && origin.sequence <= state.lock().unwrap().sequence,
                        "Invalid CM file job cancellation"
                    );
                    controls
                        .try_send(ControlEvent::CancelJob(origin))
                        .context("File job owner unavailable")?;
                }
                (Self::Host { .. }, Descriptor::Authorize) => {
                    controls
                        .try_send(ControlEvent::Ui(crate::ipc::Data::Authorize))
                        .context("File authorization owner unavailable")?;
                }
                (_, Descriptor::ClickTime(value)) => {
                    controls
                        .try_send(ControlEvent::Ui(crate::ipc::Data::ClickTime(value)))
                        .context("File UI owner unavailable")?;
                }
                (_, Descriptor::Close(reason)) => {
                    control.abort(reason);
                    return Ok(());
                }
                (Self::Host { .. }, Descriptor::Narrow(sequence)) => {
                    if control.recovery.is_some() {
                        {
                            let fence = control.fence.lock().unwrap();
                            ensure!(
                                fence.terminal.is_none()
                                    && !fence.denied
                                    && sequence > fence.sequence,
                                "Duplicate file permission revoke"
                            );
                        }
                        control.abort(CloseReason::ControlLost);
                        return Ok(());
                    }
                    let active_write = {
                        let mut fence = control.fence.lock().unwrap();
                        ensure!(
                            !fence.denied && sequence > fence.sequence,
                            "Duplicate file permission revoke"
                        );
                        fence.denied = true;
                        fence.sequence = sequence;
                        fence.acked = false;
                        fence.writing == Writing::Record
                    };
                    ensure!(!active_write, "File grant was partially written at revoke");
                    control.wake.send_modify(|n| *n = n.wrapping_add(1));
                    controls
                        .try_send(ControlEvent::Narrow(sequence))
                        .context("File permission owner unavailable")?;
                }
                (Self::Cm { .. }, Descriptor::FenceAck(sequence)) => {
                    let mut fence = control.fence.lock().unwrap();
                    ensure!(
                        fence.sequence == sequence
                            && fence
                                .awaiting_ack
                                .take()
                                .is_some_and(|ack| Instant::now() < ack.deadline),
                        "Stale file fence acknowledgment"
                    );
                    control.wake.send_modify(|n| *n = n.wrapping_add(1));
                    fence.acked = true;
                    if std::mem::take(&mut fence.enable_after_ack) {
                        control
                            .queue_control(Packet::control(Descriptor::Enable(sequence)))
                            .context("File permission owner unavailable")?;
                        fence.denied = false;
                    }
                    controls
                        .try_send(ControlEvent::Acknowledged(sequence))
                        .context("File permission owner unavailable")?;
                }
                (Self::Host { .. }, Descriptor::Enable(sequence)) => {
                    let mut fence = control.fence.lock().unwrap();
                    ensure!(
                        fence.terminal.is_none()
                            && fence.denied
                            && fence.acked
                            && fence.sequence == sequence,
                        "Unacknowledged CM file permission enable"
                    );
                    fence.denied = false;
                    controls
                        .try_send(ControlEvent::Enabled(sequence))
                        .context("File permission owner unavailable")?;
                }
                (Self::Cm { state, .. }, Descriptor::Cancel(grant)) => {
                    let mut state = state.lock().unwrap();
                    ensure!(
                        state.active == Some(grant) && !state.cancelled,
                        "Invalid CM file cancellation"
                    );
                    state.cancelled = true;
                }
                (Self::Host { slot }, Descriptor::Cancelled(grant)) => {
                    let mut guard = slot.lock().unwrap();
                    ensure!(
                        guard.as_ref().is_some_and(|s| s.grant == grant
                            && !s.delivered
                            && (s.revoked || !control.grant_admitted(grant))),
                        "Unexpected CM file cancellation receipt"
                    );
                    control.urgent(Descriptor::Release {
                        grant,
                        outcome: Disposition::Discarded,
                    })?;
                    guard.take();
                }
                (
                    Self::Host { slot },
                    Descriptor::Result {
                        grant,
                        kind,
                        length,
                    },
                ) => {
                    ensure!(
                        grant.operation.allows(kind)
                            && length <= grant.plaintext
                            && (kind != ResultKind::None || length == 0),
                        "Invalid granted result"
                    );
                    let staging = slot
                        .lock()
                        .unwrap()
                        .as_mut()
                        .filter(|s| s.grant == grant)
                        .and_then(|s| s.storage.take())
                        .context("Unexpected CM file result")?;
                    let bytes = read_body(reader, length as usize, staging).await?;
                    validate_result(grant, kind, &bytes)?;
                    let publish = || -> ResultType<()> {
                        let mut guard = slot.lock().unwrap();
                        let active = guard
                            .as_mut()
                            .filter(|s| s.grant == grant)
                            .context("File grant lost while reading body")?;
                        if active.revoked || !control.grant_admitted(grant) {
                            control.urgent(Descriptor::Release {
                                grant,
                                outcome: Disposition::Discarded,
                            })?;
                            guard.take();
                        } else {
                            let result = GrantedResult {
                                grant,
                                kind,
                                bytes,
                                permit: active.permit.take().context("Consumed CM file permit")?,
                            };
                            active.delivered = true;
                            ensure!(
                                active
                                    .result
                                    .take()
                                    .context("Consumed CM file result slot")?
                                    .send(result)
                                    .is_ok(),
                                "File result owner disappeared"
                            );
                        }
                        Ok(())
                    };
                    match control.recovery_check() {
                        Some(check) => check
                            .with_current(|_| publish())
                            .ok_or(Terminal::Revoked)??,
                        None => publish()?,
                    }
                }
                (Self::Cm { state, events }, Descriptor::Request(grant)) => {
                    ensure!(
                        grant
                            == Grant::new(
                                probe.binding,
                                grant.sequence,
                                grant.epoch,
                                grant.operation,
                                grant.job,
                                grant.file,
                                grant.input as usize,
                                probe.limits
                            )?,
                        "Invalid file grant"
                    );
                    let staging = {
                        let mut state = state.lock().unwrap();
                        let fence = control.fence.lock().unwrap();
                        // A request sent before the host observed Narrow arrives before
                        // its FenceAck on this pipe. Drain only that retired epoch.
                        ensure!(
                            fence.terminal.is_none()
                                && ((!fence.denied && grant.epoch == fence.sequence)
                                    || fence
                                        .awaiting_ack
                                        .is_some_and(|ack| grant.epoch == ack.previous_epoch
                                            && Instant::now() < ack.deadline)),
                            "Invalid file grant epoch"
                        );
                        ensure!(
                            state.active.is_none() && grant.sequence > state.sequence,
                            "Duplicate CM file request"
                        );
                        state.sequence = grant.sequence;
                        state.active = Some(grant);
                        state.responded = false;
                        state.cancelled = false;
                        state.staging.take().context("No CM file input credit")?
                    };
                    let bytes = read_body(reader, grant.input as usize, staging).await?;
                    events
                        .try_send(CmEvent::Request(CmRequest { grant, bytes }))
                        .map_err(|_| anyhow!("CM file input slot unavailable"))?;
                }
                (Self::Cm { state, events }, Descriptor::Release { grant, outcome }) => {
                    let mut state = state.lock().unwrap();
                    ensure!(
                        state.active == Some(grant) && state.responded,
                        "Unexpected CM file release"
                    );
                    let admitted = !state.cancelled && control.grant_admitted(grant);
                    let outcome = if !admitted {
                        Disposition::Discarded
                    } else {
                        outcome
                    };
                    events
                        .try_send(CmEvent::Released(grant, outcome, admitted))
                        .map_err(|_| anyhow!("CM file receipt slot unavailable"))?;
                    state.active = None;
                }
                _ => return Err(anyhow!("Unexpected file IPC descriptor")),
            }
            tokio::task::yield_now().await;
        }
    }
}

async fn finish_before_control(
    writing: impl std::future::Future<Output = ResultType<()>>,
    priority: &mut mpsc::Receiver<Priority>,
) -> ResultType<Option<Priority>> {
    tokio::pin!(writing);
    loop {
        tokio::select! {
            biased;
            result = &mut writing => {
                result?;
                return Ok(None);
            },
            urgent = priority.recv() => {
                let (deadline, packet) = urgent.context("File IPC control writer closed")?;
                if matches!(packet.descriptor, Descriptor::FileLog(_)) {
                    continue;
                }
                time::timeout_at(deadline, &mut writing)
                    .await.context("File IPC write blocked a control")??;
                return Ok(Some((deadline, packet)));
            }
        }
    }
}

async fn write_packets(
    writer: &mut (impl AsyncWrite + Unpin),
    control: &Control,
    endpoint: &Endpoint,
    mut priority: mpsc::Receiver<Priority>,
    mut records: mpsc::Receiver<Packet>,
) -> ResultType<()> {
    let mut next_control = None;
    loop {
        let (mut packet, mut deadline) = match next_control.take() {
            Some((deadline, packet)) => (packet, Some(deadline)),
            None => tokio::select! {
                biased;
                urgent = priority.recv() => {
                    let (deadline, packet) = urgent.context("File IPC control writer closed")?;
                    (packet, Some(deadline))
                },
                packet = records.recv() => (packet.context("File IPC writer closed")?, None),
            },
        };
        if matches!(packet.descriptor, Descriptor::FileLog(_)) {
            if !priority.is_empty() {
                continue;
            }
            if let Ok(record) = records.try_recv() {
                packet = record;
                deadline = None;
            } else if deadline.is_some_and(|at| Instant::now() >= at) {
                continue;
            }
        }
        if let Some(deadline) = deadline {
            {
                let mut fence = control.fence.lock().unwrap();
                ensure!(fence.terminal.is_none(), "File IPC writer closed");
                fence.writing = Writing::Control;
            }
            if matches!(packet.descriptor, Descriptor::FileLog(_)) {
                let wire = packet.control_wire()?;
                if let Some(first) = guarded_file(control.recovery_check(), || true, async {
                    Ok(writer.write(&wire).await?)
                })
                .now_or_never()
                {
                    let first = first?;
                    ensure!(first > 0, "File IPC writer closed");
                    let finish = async {
                        writer.write_all(&wire[first..]).await?;
                        writer.flush().await?;
                        Ok(())
                    };
                    next_control = finish_before_control(finish, &mut priority).await?;
                }
            } else {
                ensure!(Instant::now() < deadline, "File IPC control expired");
                let authority = match packet.descriptor {
                    Descriptor::Release {
                        outcome: Disposition::Flushed,
                        ..
                    } => control.recovery_check(),
                    _ => None,
                };
                time::timeout_at(
                    deadline,
                    guarded_file(authority, || true, packet.write_control(writer)),
                )
                .await
                .context("File IPC control stalled")??;
            }
            control.fence.lock().unwrap().writing = Writing::Idle;
        } else {
            next_control = finish_before_control(
                packet.write_record(writer, endpoint, control),
                &mut priority,
            )
            .await?;
        }
        tokio::task::yield_now().await;
    }
}

impl Driver {
    async fn run<P: NativePipe>(
        self,
        mut owner: PipeOwner<P>,
        ahead: BytesMut,
        probe: Probe,
        endpoint: Endpoint,
    ) {
        let (read, mut write) = tokio::io::split(&mut owner.pipe);
        let mut read = Cursor::new(ahead).chain(read);
        let result = tokio::select! {
            biased;
            reason = self.control.terminal() => Ok(Some(reason)),
            res = endpoint.read(&mut read, probe, &self.control, &self.events) => res.map(|()| None),
            res = write_packets(&mut write, &self.control, &endpoint, self.priority, self.records) => res.map(|()| None),
        };
        match result {
            Ok(Some(reason)) if self.control.fence.lock().unwrap().writing == Writing::Idle => {
                // A clean terminal reason is best effort. Dropping an unwritable or
                // partial attempt still invokes native abort on this same instance.
                let _ = Packet::control(Descriptor::Close(reason))
                    .write_control(&mut write)
                    .now_or_never();
            }
            Err(error) => {
                self.control.abort(CloseReason::ControlLost);
                hbb_common::throttled_log!(
                    Duration::from_secs(5),
                    warn,
                    "File IPC stopped: {error}"
                );
            }
            _ => {}
        }
    }
}

pub(crate) async fn begin_file_io(
    connection: crate::ipc::ConnectionTmpl<parity_tokio_ipc::ConnectionClient>,
    binding: FileBinding,
    limits: Limits,
    deadline: Instant,
) -> ResultType<HostIo> {
    let (pipe, ahead) = connection
        .into_file_client(binding.selected_user_session)
        .map_err(|error| {
            binding.leg.close();
            error
        })?;
    begin_authenticated(pipe, ahead, binding, limits, deadline).await
}

async fn begin_authenticated<P: NativePipe>(
    pipe: P,
    ahead: BytesMut,
    binding: FileBinding,
    limits: Limits,
    deadline: Instant,
) -> ResultType<HostIo> {
    let Channels {
        mut control,
        priority,
        records,
        writer,
        event_tx,
        event_rx,
    } = Channels::new(binding.wire, Some(binding.leg));
    control.recovery = binding.recovery;
    control.selected_recovery = control.recovery.is_some();
    let mut owner = PipeOwner {
        pipe,
        control: control.clone(),
    };
    let probe = Probe {
        version: if control.selected_recovery() {
            RECOVERY_VERSION
        } else {
            VERSION
        },
        binding: binding.wire,
        limits,
    };
    ensure!(limits == Limits::default(), "Unsupported CM file limits");
    let handshake = async {
        let bytes = serde_json::to_vec(&crate::ipc::Data::FileIoProbe {
            version: probe.version,
            connection: probe.binding.connection,
            generation: probe.binding.generation,
            metadata: limits.metadata,
            block: limits.block,
        })?;
        write_frame(&mut owner.pipe, &bytes).await?;
        owner.pipe.flush().await?;
        let mut input = Cursor::new(ahead).chain(&mut owner.pipe);
        let mut storage = vec![0; DESCRIPTOR_MAX];
        let mut startup_seen = false;
        loop {
            let n = frame_length(&mut input).await?;
            let bytes = storage
                .get_mut(..n)
                .context("Oversized CM readiness frame")?;
            input.read_exact(bytes).await?;
            if probe.matches_ready(bytes) {
                break;
            }
            #[cfg(windows)]
            if !startup_seen
                && bytes
                    == serde_json::to_vec(&crate::ipc::Data::ClipboardFile(
                        clipboard::ClipboardFile::MonitorReady,
                    ))?
            {
                startup_seen = true;
                continue;
            }
            let _ = &mut startup_seen;
            return Err(anyhow!("Incompatible CM file protocol"));
        }
        let (cursor, _) = input.into_inner();
        let consumed = usize::try_from(cursor.position())?;
        let mut ahead = cursor.into_inner();
        Ok(ahead.split_off(consumed))
    };
    let ahead = tokio::select! {
        res = time::timeout_at(deadline, handshake) => res.context("CM file probe timed out")??,
        _ = control.terminal() => return Err(anyhow!("File attachment closed during CM readiness")),
    };
    let slot = Arc::new(Mutex::new(None));
    let driver = Driver {
        control: control.clone(),
        priority,
        records,
        events: event_tx,
    };
    tokio::spawn(driver.run(owner, ahead, probe, Endpoint::Host { slot: slot.clone() }));
    Ok(HostIo {
        probe,
        selected_user_session: binding.selected_user_session,
        budget: binding.budget,
        sequence: 0,
        slot,
        writer,
        control,
        events: event_rx,
    })
}

pub(crate) async fn accept_file_io(
    stream: crate::ipc::Connection,
    version: u32,
    connection: i32,
    generation: u64,
    metadata: u32,
    block: u32,
    deadline: Instant,
) -> ResultType<CmIo> {
    let (pipe, ahead) = stream.into_file_server()?;
    accept_authenticated(
        pipe,
        ahead,
        Probe {
            version,
            binding: Binding {
                connection,
                generation,
            },
            limits: Limits { metadata, block },
        },
        deadline,
    )
    .await
}

async fn accept_authenticated<P: NativePipe>(
    pipe: P,
    ahead: BytesMut,
    probe: Probe,
    deadline: Instant,
) -> ResultType<CmIo> {
    let Channels {
        mut control,
        priority,
        records,
        writer,
        event_tx,
        event_rx,
    } = Channels::new(probe.binding, None);
    control.selected_recovery = probe.version == RECOVERY_VERSION;
    let mut owner = PipeOwner {
        pipe,
        control: control.clone(),
    };
    ensure!(
        matches!(probe.version, VERSION | RECOVERY_VERSION)
            && probe.binding.connection > 0
            && probe.limits == Limits::default(),
        "Unsupported CM file probe"
    );
    let mut staging = Vec::new();
    staging.try_reserve_exact(METADATA_MAX)?;
    let state = Arc::new(Mutex::new(CmState {
        staging: Some(staging),
        sequence: 0,
        active: None,
        responded: false,
        cancelled: false,
    }));
    let (events, rx) = mpsc::channel(2);
    time::timeout_at(
        deadline,
        Packet::control(Descriptor::Ready(probe)).write_control(&mut owner.pipe),
    )
    .await??;
    let driver = Driver {
        control: control.clone(),
        priority,
        records,
        events: event_tx,
    };
    tokio::spawn(driver.run(
        owner,
        ahead,
        probe,
        Endpoint::Cm {
            state: state.clone(),
            events,
        },
    ));
    Ok(CmIo {
        state,
        writer,
        control,
        events: rx,
        controls: event_rx,
    })
}

/// Inspect only the protobuf envelopes and identity scalars. Directory entries
/// and block data stay in their precharged serialized buffer all the way to QUIC.
fn validate_result(grant: Grant, kind: ResultKind, bytes: &[u8]) -> ResultType<()> {
    use hbb_common::protobuf::{rt::WireType, CodedInputStream};
    if kind == ResultKind::None {
        ensure!(bytes.is_empty(), "Unexpected file result body");
        return Ok(());
    }
    fn only_message(bytes: &[u8], expected: u32) -> ResultType<&[u8]> {
        let mut wire = CodedInputStream::from_bytes(bytes);
        ensure!(
            wire.read_raw_tag_or_eof()? == Some(expected),
            "Wrong CM file response family"
        );
        let length = usize::try_from(wire.read_raw_varint32()?)?;
        let payload = &bytes[usize::try_from(wire.pos())?..];
        ensure!(
            payload.len() == length,
            "Invalid nested CM file response length"
        );
        Ok(payload)
    }
    let (family, subtype) = match kind {
        ResultKind::Directory => (18, 1),
        ResultKind::Block => (18, 2),
        ResultKind::Error => (18, 3),
        ResultKind::Done => (18, 4),
        ResultKind::Digest => (18, 5),
        ResultKind::EmptyDirs => (18, 6),
        ResultKind::Confirm => (17, 9),
        ResultKind::None => unreachable!(),
    };
    let body = only_message(only_message(bytes, family * 8 + 2)?, subtype * 8 + 2)?;
    let mut wire = CodedInputStream::from_bytes(body);
    let (mut job, mut file) = (None, None);
    let file_number_tag = match kind {
        ResultKind::Block | ResultKind::Done | ResultKind::Digest | ResultKind::Confirm => Some(16),
        ResultKind::Error => Some(24),
        _ => None,
    };
    while let Some(tag) = wire.read_raw_tag_or_eof()? {
        if tag == 8 && kind != ResultKind::EmptyDirs {
            ensure!(job.is_none(), "Duplicate job ID in CM file response");
            job = Some(wire.read_int32()?);
        } else if Some(tag) == file_number_tag {
            ensure!(file.is_none(), "Duplicate file number in CM file response");
            file = Some(wire.read_sint32()?);
        } else {
            let ty = WireType::new(tag & 7).context("Invalid CM file response field")?;
            ensure!(
                matches!(
                    ty,
                    WireType::Varint
                        | WireType::LengthDelimited
                        | WireType::Fixed32
                        | WireType::Fixed64
                ),
                "Unexpected CM file response group"
            );
            wire.skip_field(ty)?;
        }
    }
    ensure!(
        job.unwrap_or_default() == grant.job
            && (file_number_tag.is_none() || file.unwrap_or_default() == grant.file),
        "CM file result differs from its job or file"
    );
    Ok(())
}

#[cfg(test)]
pub(in crate::transport_v1) mod tests {
    use super::*;
    use hbb_common::futures::StreamExt as _;
    use parity_tokio_ipc::{ConnectionClient, Endpoint};

    async fn cm_pair() -> (ConnectionClient, CmIo, Probe) {
        cm_pair_for(VERSION).await
    }

    async fn cm_pair_for(version: u32) -> (ConnectionClient, CmIo, Probe) {
        let id = uuid::Uuid::new_v4();
        #[cfg(unix)]
        let name = format!("/tmp/rustdesk-file-{id}");
        #[cfg(windows)]
        let name = format!(r"\\.\pipe\rustdesk-file-{id}");
        let mut incoming = Endpoint::new(name.clone()).incoming().unwrap();
        let (client, server) = tokio::join!(Endpoint::connect(&name), incoming.next());
        #[cfg(unix)]
        std::fs::remove_file(name).unwrap();
        let mut client = client.unwrap();
        let probe = Probe {
            version,
            binding: Binding {
                connection: 7,
                generation: 91,
            },
            limits: Limits::default(),
        };
        let cm = accept_authenticated(
            server.unwrap().unwrap(),
            BytesMut::new(),
            probe,
            Instant::now() + Duration::from_secs(1),
        )
        .await
        .unwrap();
        assert!(
            matches!(read_descriptor(&mut client, &mut [0; 512]).await.unwrap(), Descriptor::Ready(ready) if ready == probe)
        );
        (client, cm, probe)
    }

    #[tokio::test]
    async fn selected_cm_probe_requires_the_original_version() {
        time::timeout(Duration::from_secs(5), async {
            let (_pipe, cm, probe) = cm_pair_for(RECOVERY_VERSION).await;
            assert!(cm.control.selected_recovery());
            let base = Probe {
                version: VERSION,
                ..probe
            };
            let reply = serde_json::to_vec(&Descriptor::Ready(base)).unwrap();
            assert!(!probe.matches_ready(&reply));
            assert!(base.matches_ready(&reply));

            let (_pipe, cm, _) = cm_pair().await;
            assert!(!cm.control.selected_recovery());
        })
        .await
        .unwrap();
    }

    pub(in crate::transport_v1) struct CmFixture {
        client: ConnectionClient,
        probe: Probe,
        sequence: u64,
    }

    impl CmFixture {
        pub(in crate::transport_v1) async fn new() -> (Self, CmIo) {
            let (client, cm, probe) = cm_pair().await;
            (
                Self {
                    client,
                    probe,
                    sequence: 0,
                },
                cm,
            )
        }

        pub(in crate::transport_v1) async fn request(&mut self, command: &crate::ipc::FS) -> Grant {
            let (operation, job, file, body) =
                requests::fixture_input(command, self.probe.binding.connection);
            self.grant(operation, job, file, body).await
        }

        pub(in crate::transport_v1) async fn step(&mut self, job: i32, file: i32) -> Grant {
            self.grant(Operation::ReadStep, job, file, Vec::new()).await
        }

        async fn grant(
            &mut self,
            operation: Operation,
            job: i32,
            file: i32,
            body: Vec<u8>,
        ) -> Grant {
            self.sequence += 1;
            let grant = Grant::new(
                self.probe.binding,
                self.sequence,
                0,
                operation,
                job,
                file,
                body.len(),
                self.probe.limits,
            )
            .unwrap();
            Packet {
                descriptor: Descriptor::Request(grant),
                body: Some(body),
            }
            .write(&mut self.client)
            .await
            .unwrap();
            grant
        }

        pub(in crate::transport_v1) async fn result(&mut self) -> (Grant, ResultKind, Vec<u8>) {
            let Descriptor::Result {
                grant,
                kind,
                length,
            } = read_descriptor(&mut self.client, &mut [0; 512])
                .await
                .unwrap()
            else {
                panic!("expected file result")
            };
            let bytes = read_body(
                &mut self.client,
                length as usize,
                Vec::with_capacity(grant.plaintext_limit()),
            )
            .await
            .unwrap();
            validate_result(grant, kind, &bytes).unwrap();
            (grant, kind, bytes)
        }

        pub(in crate::transport_v1) async fn release(
            &mut self,
            grant: Grant,
            outcome: Disposition,
        ) {
            Packet::control(Descriptor::Release { grant, outcome })
                .write(&mut self.client)
                .await
                .unwrap();
        }

        pub(in crate::transport_v1) async fn cancel_job(&mut self, origin: Grant) {
            Packet::control(Descriptor::CancelJob(origin))
                .write(&mut self.client)
                .await
                .unwrap();
        }
    }

    #[tokio::test]
    async fn precredited_upload_does_not_block_peer_close() {
        time::timeout(Duration::from_secs(3), async {
            let (mut host, mut cm, probe) = cm_pair().await;
            let grant = Grant::new(
                probe.binding,
                1,
                0,
                Operation::WriteBlock,
                3,
                0,
                FILE_BLOCK_SIZE + 1,
                probe.limits,
            )
            .unwrap();
            let mut bytes = vec![91; FILE_BLOCK_SIZE + 1];
            bytes[0] = 0;
            Packet {
                descriptor: Descriptor::Request(grant),
                body: Some(bytes.clone()),
            }
            .write(&mut host)
            .await
            .unwrap();
            Packet::control(Descriptor::Close(CloseReason::Peer))
                .write(&mut host)
                .await
                .unwrap();
            assert_eq!(cm.control.terminal().await, CloseReason::Peer);
            let CmEvent::Request(request) = cm.events.recv().await.unwrap() else {
                panic!("missing staged upload")
            };
            let Some(crate::ipc::FS::WriteBlock {
                data, compressed, ..
            }) = request.decode_fs().unwrap()
            else {
                panic!("missing upload bytes")
            };
            assert_eq!(&data[..], &bytes[1..]);
            assert!(!compressed);
            assert!(!cm.current(request.grant));
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn oversized_nested_header_ends_the_pipe_without_waiting_for_its_body() {
        time::timeout(Duration::from_secs(3), async {
            let (mut host, cm, probe) = cm_pair().await;
            let grant = Grant::new(
                probe.binding,
                1,
                0,
                Operation::WriteBlock,
                3,
                0,
                16,
                probe.limits,
            )
            .unwrap();
            Packet::control(Descriptor::Request(grant))
                .write(&mut host)
                .await
                .unwrap();
            let (header, n) = frame_header(METADATA_MAX).unwrap();
            host.write_all(&header[..n]).await.unwrap();
            assert_eq!(cm.control.terminal().await, CloseReason::ControlLost);
            assert!(match host.read(&mut [0u8; 1]).await {
                Ok(n) => n == 0,
                Err(e) => matches!(
                    e.kind(),
                    io::ErrorKind::BrokenPipe | io::ErrorKind::ConnectionReset
                ),
            });
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn bounded_control_survives_partial_pipe_writes_and_expires_on_stall() {
        let binding = Binding {
            connection: 7,
            generation: 91,
        };
        let channels = Channels::new(binding, None);
        let endpoint = super::Endpoint::Host {
            slot: Arc::new(Mutex::new(None)),
        };
        let (mut writer, mut reader) = tokio::io::duplex(2);
        let body = b"control body";
        channels.control.queue_log(body.to_vec());
        let writing = write_packets(
            &mut writer,
            &channels.control,
            &endpoint,
            channels.priority,
            channels.records,
        );
        let reading = async {
            let first = reader.read_u8().await.unwrap();
            for _ in 0..16 {
                channels.control.queue_log(b"optional".to_vec());
            }
            time::sleep(ACK_TIMEOUT + Duration::from_millis(20)).await;
            let mut reader = Cursor::new([first]).chain(&mut reader);
            assert!(
                matches!(read_descriptor(&mut reader, &mut [0; 128]).await.unwrap(),
                Descriptor::FileLog(n) if n as usize == body.len())
            );
            assert_eq!(
                read_body(&mut reader, body.len(), Vec::with_capacity(body.len()))
                    .await
                    .unwrap(),
                body
            );
            channels.control.urgent(Descriptor::Authorize).unwrap();
            assert!(matches!(
                read_descriptor(&mut reader, &mut [0; 128]).await.unwrap(),
                Descriptor::Authorize
            ));
            channels.control.urgent(Descriptor::ClickTime(2)).unwrap();
        };
        let (result, ()) = time::timeout(Duration::from_secs(3), async {
            tokio::join!(writing, reading)
        })
        .await
        .unwrap();
        assert!(result
            .unwrap_err()
            .to_string()
            .contains("File IPC control stalled"));
    }

    #[tokio::test]
    async fn request_crossing_clean_revoke_keeps_the_pipe_for_reenable() {
        time::timeout(Duration::from_secs(3), async {
            let (mut host, mut cm, probe) = cm_pair().await;
            let grant = Grant::new(probe.binding, 1, 0, Operation::List, 0, 0, 1, probe.limits).unwrap();
            cm.control.narrow(7).unwrap();
            Packet { descriptor: Descriptor::Request(grant), body: Some(vec![0xff]) }.write(&mut host).await.unwrap();
            let Some(CmEvent::Request(request)) = cm.events.recv().await else { panic!("missing crossed request") };
            assert!(!cm.current(grant));
            cm.discard(request).unwrap();
            assert!(matches!(read_descriptor(&mut host, &mut [0; 512]).await.unwrap(), Descriptor::Narrow(7)));
            assert!(matches!(read_descriptor(&mut host, &mut [0; 512]).await.unwrap(), Descriptor::Cancelled(id) if id == grant));
            Packet::control(Descriptor::Release { grant, outcome: Disposition::Discarded }).write(&mut host).await.unwrap();
            Packet::control(Descriptor::FenceAck(7)).write(&mut host).await.unwrap();
            assert!(matches!(cm.events.recv().await, Some(CmEvent::Released(id, Disposition::Discarded, false)) if id == grant));
            assert!(matches!(cm.controls.recv().await, Some(ControlEvent::Acknowledged(7))));
            cm.control.enable(7).unwrap();
            assert!(matches!(read_descriptor(&mut host, &mut [0; 512]).await.unwrap(), Descriptor::Enable(7)));
        }).await.unwrap();
    }

    #[tokio::test]
    async fn revoke_requires_matching_ack_before_enable() {
        time::timeout(Duration::from_secs(3), async {
            let (mut host, mut cm, probe) = cm_pair().await;
            let grant = Grant::new(probe.binding, 1, 0, Operation::ReadStep, 3, 0, 0, probe.limits).unwrap();
            Packet { descriptor: Descriptor::Request(grant), body: Some(Vec::new()) }.write(&mut host).await.unwrap();
            let Some(CmEvent::Request(request)) = cm.events.recv().await else { panic!("missing delegated read step") };
            assert!(cm.current(grant));
            cm.control.narrow(1).unwrap();
            assert!(!cm.control.admits_files());
            assert!(cm.control.enable(1).is_err());
            assert!(matches!(
                read_descriptor(&mut host, &mut [0; 512]).await.unwrap(),
                Descriptor::Narrow(1)
            ));
            Packet::control(Descriptor::FenceAck(1))
                .write(&mut host)
                .await
                .unwrap();
            assert!(matches!(
                cm.controls.recv().await,
                Some(ControlEvent::Acknowledged(1))
            ));
            cm.control.enable(1).unwrap();
            assert!(matches!(
                read_descriptor(&mut host, &mut [0; 512]).await.unwrap(),
                Descriptor::Enable(1)
            ));
            assert!(!cm.current(grant));
            cm.discard(request).unwrap();
            assert!(matches!(read_descriptor(&mut host, &mut [0; 512]).await.unwrap(), Descriptor::Cancelled(id) if id == grant));
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn authenticated_cm_process_releases_one_host_writer_record() {
        use super::super::session::{tests::secured_pair, Commit, SessionWriter};
        use hbb_common::protobuf::Message as _;
        const CHILD: &str = "RUSTDESK_TEST_FILE_IPC_CHILD";
        const TEST: &str = "transport_v1::file_ipc::tests::authenticated_cm_process_releases_one_host_writer_record";
        let child = std::env::var(CHILD)
            .ok()
            .map(|s| uuid::Uuid::parse_str(&s).unwrap());
        let instance = child.unwrap_or_else(uuid::Uuid::new_v4);
        #[cfg(unix)]
        let name = format!("/tmp/rustdesk-file-{instance}");
        #[cfg(windows)]
        let name = format!(r"\\.\pipe\rustdesk-file-{instance}");
        let deadline = Instant::now() + Duration::from_secs(10);
        time::timeout_at(deadline, async {
            if child.is_some() {
                let mut incoming = Endpoint::new(name.clone()).incoming().unwrap();
                let mut stream = crate::ipc::Connection::new(incoming.next().await.unwrap().unwrap());
                #[cfg(unix)]
                std::fs::remove_file(&name).unwrap();
                let Some(crate::ipc::Data::FileIoProbe {version, connection, generation, metadata, block}) = stream.next().await.unwrap() else { panic!("expected file probe") };
                let mut cm = accept_file_io(stream, version, connection, generation, metadata, block, deadline).await.unwrap();
                let Some(CmEvent::Request(cancelled)) = cm.events.recv().await else { panic!("expected cancellable request") };
                cm.control.cm_ui(&crate::ipc::Data::ClickTime(1)).unwrap();
                assert!(matches!(cm.controls.recv().await, Some(ControlEvent::Ui(crate::ipc::Data::ClickTime(2)))));
                let retired = cancelled.grant;
                assert!(!cm.current(retired));
                cm.discard(cancelled).unwrap();
                assert!(matches!(cm.events.recv().await, Some(CmEvent::Released(id, Disposition::Discarded, false)) if id == retired));
                cm.control.cm_ui(&crate::ipc::Data::ClickTime(3)).unwrap();
                let Some(CmEvent::Request(request)) = cm.events.recv().await else { panic!("expected file listing request") };
                let Some(crate::ipc::FS::ReadDir {dir, include_hidden: false}) = request.decode_fs().unwrap() else { panic!("unexpected request") };
                let grant = request.grant;
                let listing = base::fs::new_dir(0, dir, Vec::new()).write_to_bytes().unwrap();
                cm.respond(request, ResultKind::Directory, listing).unwrap();
                assert!(matches!(cm.events.recv().await, Some(CmEvent::Released(id, Disposition::Flushed, true)) if id == grant));
                cm.control.abort(CloseReason::Peer);
                tokio::task::yield_now().await;
                return;
            }
            let mut command = tokio::process::Command::new(std::env::current_exe().unwrap());
            #[cfg(unix)]
            let session = unsafe { hbb_common::libc::geteuid() };
            #[cfg(target_os = "linux")]
            let session = match std::env::var("RUSTDESK_TEST_FILE_CM_UID") {
                Ok(value) => {
                    let uid = value.parse::<u32>().unwrap();
                    assert_eq!(session, 0);
                    assert_ne!(uid, 0);
                    command.gid(uid).uid(uid);
                    uid
                }
                Err(std::env::VarError::NotPresent) => session,
                Err(error) => panic!("invalid fixture UID: {error}"),
            };
            let mut process = command.args(["--exact", TEST, "--nocapture"])
                .env(CHILD, instance.to_string()).kill_on_drop(true).spawn().unwrap();
            let client = loop {
                match Endpoint::connect(&name).await {
                    Ok(pipe) => break pipe,
                    Err(err)
                        if matches!(
                            err.kind(),
                            io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
                        ) =>
                    {
                        // Unix bind exposes the socket path before listen succeeds.
                        if let Some(status) = process.try_wait().unwrap() {
                            panic!("CM fixture exited before accepting connections: {status}");
                        }
                        time::sleep(Duration::from_millis(10)).await;
                    }
                    Err(err) => panic!("failed to connect to CM fixture: {err}"),
                }
            };
            let mut pair = secured_pair().await;
            let leg = pair.client.quic_control().unwrap().clone();
            let budget = RecordBudget::for_stream(&pair.client).unwrap();
            #[cfg(windows)]
            let session = crate::platform::windows::get_current_process_session_id().unwrap();
            let binding = FileBinding { wire: Binding {connection: 7, generation: 91}, leg: leg.clone(), selected_user_session: session, budget: budget.clone(), recovery: None };
            let mut host = begin_file_io(crate::ipc::ConnectionTmpl::new(client), binding, Limits::default(), deadline).await.unwrap();
            let command = crate::ipc::FS::ReadDir { dir: "fixture".to_owned(), include_hidden: false };
            let (retired, cancelled) = host.try_fs(&command).unwrap();
            assert!(matches!(host.events.recv().await, Some(ControlEvent::Ui(crate::ipc::Data::ClickTime(1)))));
            host.cancel_current(retired).unwrap();
            assert!(cancelled.await.is_err());
            assert!(!host.discard_delivered(retired).unwrap());
            host.cancel_current(retired).unwrap();
            host.send_ui(&crate::ipc::Data::ClickTime(2)).unwrap();
            assert!(matches!(host.events.recv().await, Some(ControlEvent::Ui(crate::ipc::Data::ClickTime(3)))));
            let (grant, result) = host.try_fs(&command).unwrap();
            assert!(host.try_fs(&command).is_err());
            let result = result.await.unwrap();
            assert_eq!(result.grant, grant);
            assert_eq!(result.kind, ResultKind::Directory);
            let (mut writer, task) = SessionWriter::start_with_budget(&mut pair.client, budget).unwrap();
            let network = tokio::spawn(task.run());
            writer.offer(result.permit, result.bytes, grant).unwrap();
            assert_eq!(writer.commit_next(&mut pair.client, |g| host.current(*g), Ok).unwrap(), Commit::Started);
            let expected = base::fs::new_dir(0, "fixture".to_owned(), Vec::new()).write_to_bytes().unwrap();
            assert_eq!(&pair.peer.next().await.unwrap().unwrap()[..], expected);
            let receipt = writer.write_done().await.unwrap();
            assert_eq!(receipt, grant);
            let start = Instant::now();
            host.finish(receipt, Disposition::Flushed).unwrap();
            time::timeout(Duration::from_millis(250), leg.closed()).await.unwrap();
            eprintln!("CM release through process close to host leg closure: {:?}", start.elapsed());
            assert!(process.wait().await.unwrap().success());
            drop(writer);
            network.await.unwrap();
        }).await.unwrap();
    }
}
