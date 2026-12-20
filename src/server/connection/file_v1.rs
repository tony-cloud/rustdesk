use super::*;
use crate::transport_v1::{
    admission::RecoveryHandoff,
    authority::AuthorityCheck,
    file_ipc::{
        self, CloseReason, ControlEvent, Disposition, FileBinding, Grant, GrantedResult, HostIo,
        Operation, ResultKind,
    },
    file_pump::{FilePump, FileReceipt, FileRecord},
    host::HostAdmission,
    policy::{files_recovery_enabled, Purpose},
    recovery::{
        guarded_file, queue_controls, FileStop, HostStop, Recovery, RecoveryControl, Terminal,
    },
    session::{Commit, RecordBudget, RecordClass, RecordPermit, SessionWriter},
};
use hbb_common::{
    anyhow::{anyhow, ensure, Context},
    futures_util::FutureExt,
    protobuf::{rt::WireType, CodedInputStream, Message as _},
    sodiumoxide::crypto::secretbox::MACBYTES,
    tokio::{sync::oneshot, task::JoinHandle},
    transport_v1::quic::LegControl,
};
use std::{collections::VecDeque, future::pending, mem::size_of};

const METADATA: usize = 1024 * 1024;
const CONTROL: usize = 16 * 1024;
const PATH: usize = 16 * 1024;
// The host owner parses one record at a time even when the ordinary writer budget is full.
// Preflight bounds the frame, copied payloads and repeated vectors before the parser allocates.
const INBOUND_SCRATCH_BYTES: usize = 9 * METADATA;
const STAGED_REQUEST_BYTES: usize = 768 * 1024;
const ACTIVE_JOBS: usize = 64;

enum Body {
    Message(Message),
    Encoded(Vec<u8>),
}

impl Body {
    fn encode(self) -> ResultType<Vec<u8>> {
        match self {
            Self::Message(message) => Ok(message.write_to_bytes()?),
            Self::Encoded(bytes) => Ok(bytes),
        }
    }
}

pub(super) enum Fence {
    Control,
    Login,
    Recovery(RecoveryControl),
    QosReply,
    QosRequest,
    Local {
        job: i32,
        receipt: Option<FileReceipt>,
    },
    Cm {
        grant: Grant,
        effect: CmEffect,
    },
}

impl Fence {
    fn protected(&self) -> bool {
        matches!(self, Self::Local { .. } | Self::Cm { .. })
    }

    fn job(&self) -> Option<i32> {
        match self {
            Self::Local { job, .. } => Some(*job),
            Self::Cm { grant, .. } => Some(grant.job),
            _ => None,
        }
    }
}

#[derive(Default)]
pub(super) enum CmEffect {
    #[default]
    None,
    OpenRead,
    OpenWindow,
    AdvanceRead,
    WaitForConfirm,
    RetireRead,
}

enum Request {
    Action(FileAction),
    Response(FileResponse),
}

impl Request {
    fn job(&self) -> Option<i32> {
        use file_action::Union as A;
        use file_response::Union as R;
        match self {
            Self::Action(action) => Some(match action.union.as_ref()? {
                A::ReadDir(_) | A::ReadEmptyDirs(_) => return None,
                A::AllFiles(job) => job.id,
                A::Send(job) | A::OpenWindowedRead(job) => job.id,
                A::Receive(job) => job.id,
                A::Cancel(job) => job.id,
                A::SendConfirm(job) => job.id,
                A::NextReadWindow(job) => job.id,
                A::Create(job) => job.id,
                A::RemoveDir(job) => job.id,
                A::RemoveFile(job) => job.id,
                A::Rename(job) => job.id,
                _ => return None,
            }),
            Self::Response(response) => Some(match response.union.as_ref()? {
                R::Block(job) => job.id,
                R::Done(job) => job.id,
                R::Error(job) => job.id,
                R::Digest(job) => job.id,
                _ => return None,
            }),
        }
    }
}

struct DelegatedRead {
    origin: Grant,
    file: i32,
    waiting: bool,
    window: Option<fs::ReadWindow>,
}

impl DelegatedRead {
    fn eligible(&self) -> bool {
        !self.waiting && self.window.as_ref().map_or(true, fs::ReadWindow::available)
    }
}

#[derive(Default)]
struct LocalFiles {
    jobs: Vec<fs::TransferJob>,
    pump: FilePump,
}

struct InitialListing {
    path: String,
    include_hidden: bool,
    permit: RecordPermit,
}

enum LocalResult {
    None,
    Listing {
        request: ipc::FS,
        permit: RecordPermit,
    },
    Header {
        job: Option<fs::TransferJob>,
        path: String,
        message: Message,
        permit: RecordPermit,
        id: i32,
    },
    Record(FileRecord),
}

pub(super) struct Work {
    state: LocalFiles,
    output: ResultType<LocalResult>,
}

struct Worker {
    task: JoinHandle<Work>,
    cancelled: Arc<AtomicBool>,
    job: Option<i32>,
    owned_jobs: Vec<i32>,
    cancelled_jobs: HashSet<i32>,
}

type Writer = SessionWriter<Body, Fence>;

pub(super) enum CmStartup {
    Selected(u32),
    Ready(HostIo),
}

pub(super) struct FileIo {
    leg: LegControl,
    budget: RecordBudget,
    deadline: Instant,
    login_deadline: Instant,
    cm_start: Option<JoinHandle<ResultType<CmStartup>>>,
    cm: Option<HostIo>,
    pending_login: Option<ipc::Data>,
    resume_login: bool,
    writer: Option<Writer>,
    login_flushed: bool,
    login_committed: bool,
    login_permit: Option<RecordPermit>,
    pending_recovery: Option<RecoveryHandoff>,
    recovery: Option<Recovery>,
    recovery_stop: Option<FileStop>,
    _host_stop: Option<HostStop>,
    cm_login: Option<([u8; 32], u32)>,
    qos_reply: bool,
    qos_request: bool,
    qos_sent: bool,
    initial_listing: Option<InitialListing>,
    requests: VecDeque<(Request, RecordPermit, usize)>,
    cm_grant: Option<Grant>,
    cm_result: Option<oneshot::Receiver<GrantedResult>>,
    cm_reads: HashMap<i32, DelegatedRead>,
    cm_writes: HashMap<i32, Grant>,
    last_window: i32,
    window: Option<i32>,
    window_advertised: bool,
    local: Option<LocalFiles>,
    local_record_pending: Option<i32>,
    next_local_progress: Instant,
    worker: Option<Worker>,
    renew_policy_at: Instant,
    policy_check: Option<JoinHandle<bool>>,
    retired: bool,
}

impl FileIo {
    pub(super) fn prepare(
        stream: &mut Stream,
        admission: Option<&HostAdmission>,
        id: i32,
    ) -> ResultType<Option<Self>> {
        let Some(admission) = admission.filter(|admission| admission.is_files()) else {
            return Ok(None);
        };
        let pending_recovery = admission.take_verified_recovery(Purpose::Files, stream)?;
        if pending_recovery.is_none() {
            return Ok(None);
        }
        ensure!(
            files_recovery_enabled(),
            "Transport V1 recovery requires the bounded file writer"
        );
        let recovery_stop = pending_recovery
            .as_ref()
            .map(|handoff| FileStop::new(&handoff.setup.authority))
            .transpose()?;
        let budget = RecordBudget::for_files(stream, pending_recovery.is_some())?;
        let host_stop = recovery_stop
            .as_ref()
            .map(|stop| HostStop::register(id, stop));
        let leg = stream
            .quic_control()
            .context("Missing QUIC file leg")?
            .clone();
        stream.set_max_packet_length(MAX_UNAUTHORIZED_MESSAGE);
        Ok(Some(Self {
            leg,
            budget,
            deadline: Instant::now(),
            login_deadline: Instant::now(),
            cm_start: None,
            cm: None,
            pending_login: None,
            resume_login: false,
            writer: None,
            login_flushed: false,
            login_committed: false,
            login_permit: None,
            pending_recovery,
            recovery: None,
            recovery_stop,
            _host_stop: host_stop,
            cm_login: None,
            qos_reply: false,
            qos_request: false,
            qos_sent: false,
            initial_listing: None,
            requests: VecDeque::new(),
            cm_grant: None,
            cm_result: None,
            cm_reads: HashMap::new(),
            cm_writes: HashMap::new(),
            last_window: 0,
            window: None,
            window_advertised: false,
            local: Some(LocalFiles::default()),
            local_record_pending: None,
            next_local_progress: Instant::now(),
            worker: None,
            renew_policy_at: Instant::now(),
            policy_check: None,
            retired: false,
        }))
    }

    pub(super) fn set_login_deadline(&mut self, deadline: Instant) {
        self.deadline = deadline;
        self.login_deadline = deadline;
    }

    pub(super) fn defer_authorization(&mut self) -> bool {
        self.resume_login = self.cm.is_none();
        self.resume_login
    }

    pub(super) fn authorization_pending(&self) -> bool {
        self.resume_login
    }

    pub(super) fn promote(&mut self, stream: &mut Stream) -> ResultType<()> {
        ensure!(
            self.cm.as_ref().is_some_and(|cm| cm.control.admits_files()),
            "QUIC file connection manager is unavailable"
        );
        stream.set_max_packet_length(METADATA + MACBYTES);
        let (writer, driver) = Writer::start_with_budget(stream, self.budget.clone())?;
        tokio::spawn(driver.run());
        self.writer = Some(writer);
        Ok(())
    }

    pub(super) fn selected_recovery(&self) -> bool {
        self.recovery_stop.is_some()
    }

    fn authority(&self) -> Option<AuthorityCheck> {
        self.recovery.as_ref().map(Recovery::check).or_else(|| {
            self.pending_recovery
                .as_ref()
                .map(|handoff| handoff.setup.authority.check())
        })
    }

    fn drive_recovery(&mut self) -> ResultType<()> {
        if let Some(recovery) = &mut self.recovery {
            recovery.drive()?;
        }
        if self.selected_recovery() {
            self.budget.check_open()?;
        }
        Ok(())
    }

    async fn promote_recovery(&mut self, conn: &mut Connection<'_>) -> ResultType<()> {
        let mut handoff = self
            .pending_recovery
            .take()
            .context("Missing file recovery handoff")?;
        let cm = self
            .cm
            .as_ref()
            .context("Missing file connection manager")?;
        let (login, selected) = self.cm_login.context("Missing file CM login binding")?;
        let control = cm.control.clone();
        ensure!(
            conn.login_scope == Some(login)
                && conn.transport_v1_login_ready()
                && conn.file
                && conn.file_v1_permission_allows()
                && !conn.one_way_file_transfer()
                && cm.matches_owner(conn.inner.id(), selected)
                && handoff.verified.matches_leg(&conn.stream),
            "File recovery login is unavailable"
        );
        let admission = conn
            .transport_v1
            .as_ref()
            .context("Missing original file admission")?;
        let installed = tokio::select! {
            biased;
            _ = unauthorized_evicted(&conn.unauthorized_id) => bail!("File login was evicted"),
            _ = time::sleep_until(self.login_deadline) => bail!("File login timed out"),
            _ = admission.registration_closed() => bail!("File registration ended before login"),
            installed = async {
                handoff.setup.authority.confirm_current().await?;
                handoff.setup.inspect().await
            } => installed?,
        };
        ensure!(
            conn.transport_v1_login_ready()
                && conn.file_v1_permission_allows()
                && selected_user_session()? == selected,
            "File recovery authorization changed"
        );
        let stop = self
            .recovery_stop
            .clone()
            .context("Missing recovery stop handle")?;
        let mut recovery = Some(Recovery::start(
            handoff.verified,
            handoff.setup,
            cm.generation(),
            false,
            stop,
        )?);
        let permit = self.budget.try_reserve(
            RecordClass::Control,
            CONTROL + size_of::<Message>(),
            CONTROL,
        )?;
        conn.stream.set_max_packet_length(METADATA + MACBYTES);
        let (writer, driver) = Writer::start_with_budget(&mut conn.stream, self.budget.clone())?;
        let mut writer = Some(writer);
        installed.submit(|| {
            ensure!(
                control.admits_files()
                    && Instant::now() < self.login_deadline
                    && !conn
                        .unauthorized_id
                        .as_ref()
                        .is_some_and(UnauthorizedID::is_evicted)
                    && admission.registration_closed().now_or_never().is_none(),
                "File recovery authorization changed"
            );
            self.writer = writer.take();
            self.recovery = recovery.take();
            self.login_permit = Some(permit);
            conn.authorized = true;
            conn.last_test_delay = None;
            Ok::<_, hbb_common::anyhow::Error>(())
        })??;
        tokio::spawn(driver.run());
        Ok(())
    }

    pub(super) fn permits_qos_request(&self) -> bool {
        !self.selected_recovery() || !self.qos_request
    }

    pub(super) fn absorb_prelogin_delay(&self, message: &Message) -> bool {
        self.selected_recovery()
            && matches!(message.union.as_ref(), Some(message::Union::TestDelay(delay)) if delay.time < 0)
    }

    pub(super) fn promoted(&self) -> bool {
        self.writer.is_some()
    }

    pub(super) fn closed(&self) -> bool {
        self.leg.is_closed()
    }

    pub(super) fn initial_listing(&mut self, path: String, include_hidden: bool) -> ResultType<()> {
        let retained = path
            .capacity()
            .checked_add(size_of::<LocalResult>())
            .context("Initial file listing path exceeds staging limit")?;
        let permit = self
            .budget
            .try_reserve(RecordClass::Ordinary, retained, 0)?;
        self.initial_listing = Some(InitialListing {
            path,
            include_hidden,
            permit,
        });
        Ok(())
    }

    pub(super) fn send_ui(&mut self, data: ipc::Data) {
        if matches!(&data, ipc::Data::FileTransferLog((_, log)) if log.len() > 6 * 1024) {
            return;
        }
        if let Some(cm) = &self.cm {
            if let Err(error) = cm.send_ui(&data) {
                log::trace!("QUIC file CM control failed: {error}");
                if !matches!(data, ipc::Data::FileTransferLog(_)) {
                    cm.control.abort(CloseReason::ControlLost);
                }
            }
        } else if matches!(data, ipc::Data::Login { .. }) {
            self.pending_login = Some(data);
        }
    }

    fn offer(&mut self, permit: RecordPermit, body: Body, fence: Fence) -> ResultType<()> {
        self.writer
            .as_mut()
            .context("Missing QUIC file writer")?
            .offer(permit, body, fence)
    }

    pub(super) fn send_control(&mut self, message: Message) {
        let bounded = match &message.union {
            Some(message::Union::LoginResponse(response)) if response.has_peer_info() => {
                Some(Fence::Login)
            }
            Some(message::Union::TestDelay(delay)) if self.selected_recovery() => {
                if delay.time < 0
                    || (delay.from_client && self.qos_reply)
                    || (!delay.from_client && self.qos_request)
                {
                    return;
                }
                if delay.from_client {
                    Some(Fence::QosReply)
                } else {
                    Some(Fence::QosRequest)
                }
            }
            Some(message::Union::LoginResponse(_) | message::Union::TestDelay(_)) => {
                Some(Fence::Control)
            }
            Some(message::Union::Misc(misc))
                if matches!(
                    misc.union,
                    Some(misc::Union::PermissionInfo(_) | misc::Union::CloseReason(_))
                ) =>
            {
                Some(Fence::Control)
            }
            Some(message::Union::FileResponse(response))
                if matches!(
                    response.union,
                    Some(file_response::Union::WindowedReadSupported(_))
                ) =>
            {
                Some(Fence::Control)
            }
            _ => None,
        };
        let Some(fence) = bounded else {
            self.leg.close();
            return;
        };
        let result = (|| {
            let size = usize::try_from(message.compute_size())?;
            let permit = if matches!(fence, Fence::Login) && self.selected_recovery() {
                ensure!(
                    size <= CONTROL,
                    "File login response exceeds its reserved control"
                );
                self.login_permit
                    .take()
                    .context("Missing reserved file login response")?
            } else {
                self.budget
                    .try_reserve(RecordClass::Control, size + size_of::<Message>(), size)?
            };
            let qos_reply = matches!(fence, Fence::QosReply);
            let qos_request = matches!(fence, Fence::QosRequest);
            self.offer(permit, Body::Message(message), fence)?;
            self.qos_reply |= qos_reply;
            self.qos_request |= qos_request;
            Ok::<_, hbb_common::anyhow::Error>(())
        })();
        if let Err(error) = result {
            log::trace!("QUIC file control rejected: {error}");
            self.leg.close();
        }
    }

    fn send_file_error(&mut self, job: i32, file: i32, error: impl ToString) -> ResultType<()> {
        let permit = self
            .budget
            .try_reserve(RecordClass::Ordinary, CONTROL, CONTROL)?;
        self.offer(
            permit,
            Body::Message(fs::new_error(job, error, file)),
            Fence::Local { job, receipt: None },
        )
    }

    pub(super) async fn send_close(&mut self, stream: &mut Stream, message: Message) {
        if self.selected_recovery() {
            if let Some(stop) = &self.recovery_stop {
                stop.retire();
            }
            return;
        }
        if let Some(writer) = self.writer.as_mut() {
            if writer.in_flight_fence().is_some() {
                return;
            }
            writer.discard_uncommitted(|_| false);
            self.send_control(message);
            if let Some(writer) = self.writer.as_mut() {
                if writer.commit_next(stream, |_| true, Body::encode).is_ok() {
                    let _ = time::timeout(Duration::from_millis(25), writer.write_done()).await;
                }
            }
        } else {
            let _ = time::timeout(Duration::from_millis(25), stream.send(&message)).await;
        }
    }

    fn close(&mut self, disconnected: bool) {
        if self.retired {
            return;
        }
        self.retired = true;
        if let Some(stop) = &self.recovery_stop {
            stop.retire();
        }
        if let Some(cm) = &self.cm {
            let reason = if disconnected {
                CloseReason::Disconnected
            } else {
                CloseReason::Peer
            };
            cm.control.abort(reason);
        }
        if let Some(task) = self.cm_start.take() {
            task.abort();
        }
        if let Some(task) = self.policy_check.take() {
            task.abort();
        }
        if let Some(worker) = self.worker.take() {
            worker.cancelled.store(true, Ordering::Release);
            worker.task.abort();
        }
        if let Some(writer) = self.writer.as_mut() {
            writer.close();
        }
        self.leg.close();
    }

    fn enqueue(&mut self, request: Request) -> ResultType<()> {
        let retained = match &request {
            Request::Action(FileAction {
                union: Some(file_action::Union::Receive(receive)),
                ..
            }) => receive.files.iter().fold(
                receive.path.capacity() + receive.files.capacity() * size_of::<FileEntry>(),
                |retained, file| retained + file.name.capacity(),
            ),
            Request::Action(action) => usize::try_from(action.compute_size())? * 2,
            Request::Response(response) => usize::try_from(response.compute_size())? * 2,
        };
        let retained = retained + size_of::<Request>();
        // Keep enough of the shared byte budget free for a fully staged metadata grant.
        let queued: usize = self.requests.iter().map(|(_, _, bytes)| *bytes).sum();
        ensure!(
            queued == 0 || queued + retained <= STAGED_REQUEST_BYTES,
            "QUIC file request staging is full"
        );
        let permit = self
            .budget
            .try_reserve(RecordClass::Ordinary, retained, 0)?;
        self.requests.push_back((request, permit, retained));
        Ok(())
    }

    fn current(&self) -> bool {
        !self.leg.is_closed()
            && self
                .authority()
                .map_or(true, |check| check.current().is_some())
            && self.cm.as_ref().is_some_and(|cm| cm.control.admits_files())
    }

    fn check_recovery(&self) -> ResultType<()> {
        if self.selected_recovery() {
            ensure!(self.current(), "QUIC file recovery authorization changed");
        }
        Ok(())
    }

    fn start_cm(&mut self) {
        if self.cm_start.is_some() || self.cm.is_some() {
            return;
        }
        self.deadline = self.deadline.min(Instant::now() + Duration::from_secs(15));
        self.cm_start = Some(tokio::task::spawn_blocking(|| {
            selected_user_session().map(CmStartup::Selected)
        }));
    }

    fn connect_cm(&mut self, conn: &Connection, selected: u32) -> ResultType<()> {
        let admission = conn
            .transport_v1
            .as_ref()
            .context("Missing signed file admission")?;
        let mut binding = FileBinding::new(
            conn.inner.id(),
            selected,
            &conn.stream,
            self.budget.clone(),
            admission,
            &conn.lr,
        )?;
        if let Some(stop) = &self.recovery_stop {
            let login = conn.login_scope.context("Missing matched file login")?;
            binding.attach_recovery(
                stop.clone(),
                self.authority().context("Missing file authority")?,
            );
            self.cm_login = Some((login, selected));
        }
        let deadline = self.deadline;
        self.cm_start = Some(tokio::spawn(async move {
            let pipe = time::timeout_at(deadline, connect_cm(selected))
                .await
                .context("QUIC file connection manager startup timed out")??;
            let result =
                file_ipc::begin_file_io(pipe, binding, file_ipc::Limits::default(), deadline).await;
            if let Err(error) = &result {
                hbb_common::throttled_log!(
                    Duration::from_secs(5),
                    warn,
                    "QUIC file CM negotiation failed: {error}"
                );
            }
            result.map(CmStartup::Ready)
        }));
        Ok(())
    }
}

impl Drop for FileIo {
    fn drop(&mut self) {
        self.close(false);
    }
}

pub(super) enum Event {
    CmStarted(ResultType<CmStartup>),
    CmControl(Option<ControlEvent>),
    Terminal(CloseReason),
    Result(Result<GrantedResult, oneshot::error::RecvError>),
    Worker(Result<Work, tokio::task::JoinError>),
    Flushed(std::io::Result<Fence>),
    Recovery,
    PolicyTick,
    PolicyChecked(Result<bool, tokio::task::JoinError>),
}

pub(super) async fn next_event(file: &mut Option<FileIo>) -> Event {
    let Some(file) = file else {
        return pending().await;
    };
    let control = file.cm.as_ref().map(|cm| cm.control.clone());
    let leg = file.leg.clone();
    tokio::select! {
        biased;
        reason = async {
            match control {
                Some(control) => control.terminal().await,
                None => {
                    leg.closed().await;
                    CloseReason::ControlLost
                }
            }
        } => Event::Terminal(reason),
        _ = async {
            match &mut file.recovery {
                Some(recovery) => recovery.wake().await,
                None => pending().await,
            }
        } => Event::Recovery,
        control = async {
            match file.cm.as_mut() {
                Some(cm) => cm.events.recv().await,
                None => pending().await,
            }
        } => Event::CmControl(control),
        _ = time::sleep_until(file.renew_policy_at) => Event::PolicyTick,
        result = async {
            match file.policy_check.as_mut() {
                Some(check) => check.await,
                None => pending().await,
            }
        } => Event::PolicyChecked(result),
        ready = async {
            match file.cm_start.as_mut() {
                Some(task) => task.await.context("QUIC file CM startup interrupted")?,
                None => pending().await,
            }
        } => Event::CmStarted(ready),
        result = async {
            match file.cm_result.as_mut() {
                Some(result) => result.await,
                None => pending().await,
            }
        } => Event::Result(result),
        result = async {
            match file.worker.as_mut() {
                Some(worker) => (&mut worker.task).await,
                None => pending().await,
            }
        } => Event::Worker(result),
        result = async {
            match file.writer.as_mut() {
                Some(writer) => writer.write_done().await,
                None => pending().await,
            }
        } => Event::Flushed(result),
    }
}

pub(super) fn selected_user_session() -> ResultType<u32> {
    #[cfg(windows)]
    return crate::platform::get_current_process_session_id()
        .context("Missing QUIC file user session");
    #[cfg(unix)]
    {
        let effective_uid = unsafe { hbb_common::libc::geteuid() };
        if effective_uid != 0 {
            return Ok(effective_uid);
        }
        #[cfg(target_os = "linux")]
        let uid = crate::platform::linux::get_active_userid_fresh();
        #[cfg(target_os = "macos")]
        let uid = crate::platform::get_active_userid();
        let uid = uid
            .trim()
            .parse::<u32>()
            .context("Missing QUIC file user session")?;
        ensure!(uid != 0, "Missing non-root QUIC file user session");
        Ok(uid)
    }
}

pub(super) async fn connect_cm(
    selected: u32,
) -> ResultType<ipc::ConnectionTmpl<parity_tokio_ipc::ConnectionClient>> {
    async fn connect(
        selected: u32,
    ) -> ResultType<ipc::ConnectionTmpl<parity_tokio_ipc::ConnectionClient>> {
        #[cfg(unix)]
        return ipc::connect_for_uid(1000, selected, "_cm").await;
        #[cfg(windows)]
        {
            let _ = selected;
            ipc::connect(1000, "_cm").await
        }
    }
    if let Ok(pipe) = connect(selected).await {
        return Ok(pipe);
    }
    tokio::task::spawn_blocking(move || -> ResultType<()> {
        let args = vec!["--cm"];
        if crate::platform::is_root() {
            #[cfg(target_os = "linux")]
            let task = crate::platform::run_as_user(args, None, None::<(&str, &str)>)?;
            #[cfg(not(target_os = "linux"))]
            let task = crate::platform::run_as_user(args)?;
            if let Some(task) = task {
                super::super::CHILD_PROCESS.lock().unwrap().push(task);
            }
        } else {
            super::super::CHILD_PROCESS
                .lock()
                .unwrap()
                .push(crate::run_me(args)?);
        }
        Ok(())
    })
    .await??;
    loop {
        time::sleep(Duration::from_millis(300)).await;
        if let Ok(pipe) = connect(selected).await {
            return Ok(pipe);
        }
    }
}

impl Connection<'_> {
    pub(super) fn begin_file_v1_cm(&mut self) {
        if let Some(file) = self.file_v1.as_mut() {
            file.start_cm();
        }
    }

    fn file_v1_permission_allows(&self) -> bool {
        let key = keys::OPTION_ENABLE_FILE_TRANSFER;
        Self::is_permission_enabled_locally(key) && Self::permission(key, &self.control_permissions)
    }

    pub(super) async fn promote_file_v1(&mut self) -> ResultType<()> {
        let Some(mut file) = self.file_v1.take() else {
            return Ok(());
        };
        let result = if file.selected_recovery() {
            file.promote_recovery(self).await
        } else {
            file.promote(&mut self.stream)
        };
        self.file_v1 = Some(file);
        result
    }

    pub(super) fn advance_file_v1(&mut self) -> ResultType<()> {
        let Some(mut file) = self.file_v1.take() else {
            return Ok(());
        };
        let result = file.advance(self);
        self.file_v1 = Some(file);
        result
    }

    pub(super) async fn handle_file_v1_event(&mut self, event: Event) -> ResultType<bool> {
        let mut file = self.file_v1.take().context("Missing QUIC file session")?;
        if let Err(error) = file.drive_recovery() {
            self.file_v1 = Some(file);
            return Err(error);
        }
        // The authorization path and its UI notifications use the ordinary Connection entry points.
        let authorize = match event {
            Event::CmStarted(result) => {
                file.cm_start.take();
                match result {
                    Ok(CmStartup::Selected(selected)) => {
                        file.connect_cm(self, selected).map(|_| false)
                    }
                    Ok(CmStartup::Ready(cm)) => {
                        file.cm = Some(cm);
                        let login = file.pending_login.take();
                        if !file.resume_login {
                            if let Some(login) = login {
                                file.send_ui(login);
                            }
                        }
                        Ok(file.resume_login)
                    }
                    Err(error) => {
                        self.file_v1 = Some(file);
                        self.send_login_error(format!(
                            "File connection manager unavailable: {error}"
                        ))
                        .await;
                        return Err(error);
                    }
                }
            }
            Event::CmControl(Some(ControlEvent::Ui(ipc::Data::Authorize))) => {
                let ready = !self.authorized
                    && self.login_scope.is_some()
                    && self.transport_v1_login_ready();
                if ready {
                    self.set_conn_audit_primary_auth(ConnAuditPrimaryAuth::Click);
                    self.trusted_device = None;
                    self.require_2fa.take();
                }
                Ok(ready)
            }
            Event::CmControl(Some(ControlEvent::Ui(ipc::Data::ClickTime(_)))) => {
                file.send_ui(ipc::Data::ClickTime(CLICK_TIME.load(Ordering::SeqCst)));
                Ok(false)
            }
            Event::CmControl(Some(ControlEvent::Narrow(sequence))) => {
                self.file = false;
                file.revoke().and_then(|()| {
                    file.cm
                        .as_ref()
                        .context("Missing file connection manager")?
                        .control
                        .acknowledge(sequence)?;
                    file.advertise_window(false);
                    file.send_permission(false);
                    Ok(false)
                })
            }
            Event::CmControl(Some(ControlEvent::Enabled(_))) => {
                self.file = self.file_v1_permission_allows();
                file.send_permission(self.file);
                Ok(false)
            }
            Event::CmControl(Some(_)) => Ok(false),
            Event::CmControl(None) => Err(anyhow!("QUIC file connection manager closed")),
            Event::Terminal(reason) => {
                Err(anyhow!("QUIC file connection manager ended: {reason:?}"))
            }
            Event::Result(result) => file.result(self, result).map(|_| false),
            Event::Worker(result) => file.worker_done(self, result).map(|_| false),
            Event::Flushed(result) => result
                .map_err(Into::into)
                .and_then(|receipt| file.flushed(receipt))
                .map(|_| false),
            Event::Recovery => Ok(false),
            Event::PolicyTick => {
                file.renew_policy_at = Instant::now() + Duration::from_millis(50);
                if file.cm_start.is_some() && Instant::now() >= file.deadline {
                    Err(anyhow!("QUIC file connection manager startup timed out"))
                } else if self.authorized && self.file && !self.file_v1_permission_allows() {
                    Err(anyhow!("QUIC file permission changed"))
                } else if !self.authorized
                    && self.login_scope.is_some()
                    && !self.transport_v1_login_ready()
                {
                    Err(anyhow!("QUIC file authorization changed"))
                } else {
                    if self.authorized && file.policy_check.is_none() {
                        let captured_denials = self.managed_denials;
                        let captured_one_way = self.one_way_file_transfer();
                        file.policy_check = Some(tokio::task::spawn_blocking(move || {
                            let (denials, directions) =
                                crate::managed_policy::host::SessionRestrictions::admit();
                            (!denials.blocks_switch("file")
                                || captured_denials.blocks_switch("file"))
                                && (!directions.one_way_file_transfer || captured_one_way)
                        }));
                    }
                    Ok(false)
                }
            }
            Event::PolicyChecked(result) => {
                file.policy_check.take();
                match result {
                    Ok(true) => Ok(false),
                    Ok(false) => Err(anyhow!("QUIC file policy changed")),
                    Err(error) => Err(error.into()),
                }
            }
        };
        self.file_v1 = Some(file);
        if authorize? {
            if !self.send_logon_response_and_keep_alive().await {
                return Ok(false);
            }
            self.try_start_cm(
                self.lr.my_id.clone(),
                self.lr.my_name.clone(),
                self.authorized,
            );
        }
        Ok(true)
    }

    pub(super) async fn route_file_v1_message(&mut self, message: Message) -> ResultType<bool> {
        let permission = self.file && self.file_v1_permission_allows();
        let file = self.file_v1.as_mut().context("Missing QUIC file session")?;
        file.drive_recovery()?;
        ensure!(!file.leg.is_closed(), "QUIC file session closed");
        let request = match message.union {
            Some(message::Union::FileAction(action)) => {
                let file_type = match action.union.as_ref() {
                    Some(
                        file_action::Union::Send(request)
                        | file_action::Union::OpenWindowedRead(request),
                    ) => Some(request.file_type),
                    _ => None,
                };
                if file_type.is_some_and(|file_type| {
                    file_type.enum_value() != Ok(file_transfer_send_request::FileType::Generic)
                }) {
                    return Ok(self
                        .handle_authorized_scope_violation("file action type")
                        .await);
                }
                if let Some(file_action::Union::Cancel(cancel)) = &action.union {
                    file.cancel(cancel.id)?;
                    return Ok(true);
                }
                if self.delayed_read_dir.is_some() {
                    if permission && file.current() {
                        if let Some(file_action::Union::ReadDir(dir)) = action.union {
                            file.initial_listing(dir.path, dir.include_hidden)?;
                        }
                    }
                    return Ok(true);
                }
                Request::Action(action)
            }
            Some(message::Union::FileResponse(response)) => {
                if !matches!(
                    response.union,
                    Some(
                        file_response::Union::Block(_)
                            | file_response::Union::Done(_)
                            | file_response::Union::Error(_)
                            | file_response::Union::Digest(_)
                    )
                ) {
                    return Ok(self
                        .handle_authorized_scope_violation("file response type")
                        .await);
                }
                Request::Response(response)
            }
            Some(message::Union::TestDelay(delay)) => {
                if delay.time < 0 && file.selected_recovery() {
                    if let Some(recovery) = &mut file.recovery {
                        recovery.handle_test_delay(&delay, file.login_committed)?;
                    }
                    return Ok(true);
                }
                if delay.from_client {
                    let mut out = Message::new();
                    out.set_test_delay(delay);
                    file.send_control(out);
                } else if file.selected_recovery() && (!file.qos_sent || delay.time != 0) {
                    return Ok(true);
                } else if let Some(sent) = self.last_test_delay.take() {
                    file.qos_sent = false;
                    let delay = sent.elapsed().as_millis() as u32;
                    video_service::VIDEO_QOS
                        .lock()
                        .unwrap()
                        .user_network_delay(self.inner.id(), delay);
                    self.network_delay = delay;
                }
                return Ok(true);
            }
            #[cfg(windows)]
            Some(message::Union::Misc(misc))
                if matches!(misc.union, Some(misc::Union::SelectedSid(_))) =>
            {
                let Some(misc::Union::SelectedSid(sid)) = misc.union else {
                    unreachable!()
                };
                if !permission || !file.current() {
                    return Ok(true);
                }
                let Some(current) = crate::platform::get_current_process_session_id() else {
                    return Ok(true);
                };
                let sessions = crate::platform::get_available_sessions(false);
                if crate::platform::is_installed()
                    && crate::platform::is_share_rdp()
                    && raii::AuthedConnID::non_port_forward_conn_count() == 1
                    && sessions.len() > 1
                    && current != sid
                    && sessions.iter().any(|session| session.sid == sid)
                {
                    if file.selected_recovery() {
                        return Ok(false);
                    }
                    // The CM peer is fixed to this process's user session for the lifetime of the leg.
                    std::thread::spawn(move || {
                        allow_err!(ipc::connect_to_user_session(Some(sid)));
                    });
                    return Ok(false);
                }
                self.delayed_read_dir.take();
                return Ok(true);
            }
            // The authorized scope check already admitted the compatibility broadcasts.
            _ => return Ok(true),
        };
        if permission && file.current() {
            file.enqueue(request)?;
        }
        Ok(true)
    }

    pub(super) fn close_file_v1(&mut self, reason: &str) {
        if let Some(file) = self.file_v1.as_mut() {
            file.close(self.file_transferred && cfg!(feature = "flutter"));
        }
        log::info!("#{} QUIC file session closed: {}", self.inner.id(), reason);
    }
}

impl FileIo {
    fn advance(&mut self, conn: &mut Connection) -> ResultType<()> {
        self.drive_recovery()?;
        if !self.promoted() {
            return Ok(());
        }
        ensure!(!self.leg.is_closed(), "QUIC file transport closed");
        let current =
            conn.authorized && conn.file && self.current() && conn.file_v1_permission_allows();
        if current && self.login_flushed {
            self.advertise_window(!conn.one_way_file_transfer() && conn.delayed_read_dir.is_none());
            self.drive_requests(conn)?;
        }
        let cm = self
            .cm
            .as_ref()
            .context("Missing file connection manager")?;
        let authority = self.authority();
        if let Some(writer) = self.writer.as_mut() {
            if let Some(recovery) = &mut self.recovery {
                queue_controls(
                    recovery,
                    writer,
                    |fence| match fence {
                        Fence::Recovery(control) => Some(*control),
                        _ => None,
                    },
                    |control, message| (Body::Message(message), Fence::Recovery(control)),
                )?;
            }
            let committed = writer.commit_next_fenced(
                &mut conn.stream,
                authority.as_ref(),
                |fence| match fence {
                    Fence::Login => current && cm.control.admits_files(),
                    Fence::Control | Fence::QosReply | Fence::QosRequest => true,
                    Fence::Recovery(control) => {
                        current
                            && self
                                .recovery
                                .as_ref()
                                .is_some_and(|recovery| recovery.control_current(*control))
                    }
                    Fence::Cm { grant, .. } => current && cm.current(*grant),
                    Fence::Local { receipt, .. } => {
                        current
                            && cm.control.admits_files()
                            && receipt.as_ref().map_or(true, |receipt| {
                                self.local
                                    .as_ref()
                                    .is_some_and(|local| local.pump.current(receipt))
                            })
                    }
                },
                Body::encode,
            )?;
            if committed == Commit::Started {
                match writer.in_flight_fence() {
                    Some(Fence::Login) => self.login_committed = true,
                    Some(Fence::QosRequest) => self.qos_sent = true,
                    Some(Fence::Recovery(control)) => {
                        if let Some(recovery) = &mut self.recovery {
                            recovery.control_committed(*control);
                        }
                    }
                    _ => {}
                }
            }
        }
        Ok(())
    }

    fn drive_requests(&mut self, conn: &mut Connection) -> ResultType<()> {
        self.check_recovery()?;
        let cm = self
            .cm
            .as_ref()
            .context("Missing file connection manager")?;
        if self.cm_grant.is_some() && self.cm_result.is_none() && cm.idle() {
            self.cm_grant = None;
        }
        if self.cm_grant.is_some() || self.worker.is_some() || self.local_record_pending.is_some() {
            return Ok(());
        }
        if let Some(InitialListing {
            path,
            include_hidden,
            permit,
        }) = self
            .initial_listing
            .take_if(|_| conn.delayed_read_dir.is_none())
        {
            return self.start_worker(None, move |state, admitted| async move {
                let output = tokio::task::spawn_blocking(move || -> ResultType<LocalResult> {
                    let allowed = admitted.current()
                        && admitted.submit(|| {
                            Ok(!path.is_empty()
                                && path.len() < PATH
                                && std::path::Path::new(&path).is_dir()
                                && crate::common::is_peer_path_allowed(&path, false))
                        })?;
                    let dir = if allowed { path } else { String::new() };
                    Ok(LocalResult::Listing {
                        request: ipc::FS::ReadDir {
                            dir,
                            include_hidden,
                        },
                        permit,
                    })
                })
                .await
                .map_err(Into::into)
                .and_then(|result| result);
                (state, output)
            });
        }
        if let Some((request, permit, _)) = self.requests.pop_front() {
            let result = self.dispatch(conn, request);
            drop(permit);
            return result;
        }
        if self
            .writer
            .as_ref()
            .is_some_and(|writer| writer.in_flight_fence().is_some())
        {
            return Ok(());
        }
        if let Some((job, file)) = self
            .cm_reads
            .values()
            .find(|read| read.eligible())
            .map(|read| (read.origin.job, read.file))
        {
            let (grant, result) = self
                .cm
                .as_mut()
                .context("Missing file connection manager")?
                .try_read_step(job, file)?;
            self.cm_grant = Some(grant);
            self.cm_result = Some(result);
            return Ok(());
        }
        let local = self.local.as_ref().context("Missing local file state")?;
        if let Some((index, permit)) =
            local
                .pump
                .reserve(&local.jobs, &self.budget, |_| true, false)?
        {
            let job = local.jobs[index].id;
            let budget = self.budget.clone();
            self.start_worker(Some(job), move |mut state, admitted| async move {
                let output = if admitted.current() {
                    admitted
                        .run(FilePump::read_reserved(
                            &mut state.jobs[index],
                            permit,
                            &budget,
                        ))
                        .await
                        .map(|record| {
                            state.pump.track(&record);
                            LocalResult::Record(record)
                        })
                } else {
                    Ok(LocalResult::None)
                };
                (state, output)
            })?;
        }
        Ok(())
    }

    fn advertise_window(&mut self, value: bool) {
        if self.promoted() && self.window_advertised != value {
            self.window_advertised = value;
            let mut response = FileResponse::new();
            response.set_windowed_read_supported(value);
            let mut message = Message::new();
            message.set_file_response(response);
            self.send_control(message);
        }
    }

    fn send_permission(&mut self, enabled: bool) {
        if !self.promoted() {
            return;
        }
        let mut misc = Misc::new();
        misc.set_permission_info(PermissionInfo {
            permission: Permission::File.into(),
            enabled,
            ..Default::default()
        });
        let mut message = Message::new();
        message.set_misc(misc);
        self.send_control(message);
    }

    fn cm_request(&mut self, request: ipc::FS) -> ResultType<()> {
        let (grant, result) = self
            .cm
            .as_mut()
            .context("Missing file connection manager")?
            .try_fs(&request)?;
        self.cm_grant = Some(grant);
        self.cm_result = Some(result);
        Ok(())
    }

    fn cancel(&mut self, id: i32) -> ResultType<()> {
        self.requests
            .retain(|(request, _, _)| request.job() != Some(id));
        if let Some(writer) = self.writer.as_mut() {
            ensure!(
                writer.in_flight_fence().and_then(Fence::job) != Some(id),
                "QUIC file job cancelled during record write"
            );
            writer.discard_uncommitted(|fence| fence.job() != Some(id));
        }
        if let Some(worker) = self.worker.as_mut() {
            if worker.job == Some(id) {
                worker.cancelled.store(true, Ordering::Release);
            }
            if worker.owned_jobs.contains(&id) {
                worker.cancelled_jobs.insert(id);
            }
        }
        if let Some(local) = self.local.as_mut() {
            local.pump.cancel(id);
            if let Some(job) = fs::remove_job(id, &mut local.jobs) {
                let log = fs::serialize_transfer_job(&job, false, true, "");
                self.send_ui(ipc::Data::FileTransferLog(("transfer".to_owned(), log)));
            }
        }
        if self.local_record_pending == Some(id) {
            self.local_record_pending = None;
        }
        if let Some(cm) = self.cm.as_mut() {
            if let Some(grant) = self.cm_grant.filter(|grant| grant.job == id) {
                // Cancel before releasing a buffered no-output result. CM otherwise
                // treats that release as successful installation of a new write job.
                if self.cm_result.is_none() && cm.discard_delivered(grant)? {
                    self.cm_grant = None;
                } else {
                    cm.cancel_current(grant)?;
                }
            }
            if let Some(job) = self.cm_reads.remove(&id) {
                cm.cancel_job(job.origin)?;
            }
            if let Some(grant) = self.cm_writes.remove(&id) {
                cm.cancel_job(grant)?;
            }
        }
        if self.window == Some(id) {
            self.window = None;
        }
        Ok(())
    }

    fn revoke(&mut self) -> ResultType<()> {
        self.requests.clear();
        self.initial_listing.take();
        self.local = Some(LocalFiles::default());
        self.local_record_pending = None;
        if let Some(worker) = self.worker.take() {
            worker.cancelled.store(true, Ordering::Release);
            worker.task.abort();
        }
        self.cm_reads.clear();
        self.cm_writes.clear();
        self.window = None;
        if let Some(writer) = self.writer.as_mut() {
            ensure!(
                !writer.in_flight_fence().is_some_and(Fence::protected),
                "QUIC file permission revoked during record write"
            );
            writer.discard_uncommitted(|fence| !fence.protected());
        }
        if let (Some(grant), Some(cm)) = (self.cm_grant, self.cm.as_mut()) {
            if cm.discard_delivered(grant)? {
                self.cm_result.take();
                self.cm_grant = None;
            }
        }
        Ok(())
    }
}

impl FileIo {
    fn dispatch(&mut self, conn: &mut Connection, request: Request) -> ResultType<()> {
        self.check_recovery()?;
        use file_action::Union as A;
        use file_response::Union as R;
        let conn_id = conn.inner.id();
        let overwrite_detection =
            can_enable_overwrite_detection(get_version_number(&conn.lr.version));
        let id = request.job().unwrap_or(0);
        let request = match request {
            Request::Action(action) => {
                if conn.one_way_file_transfer() {
                    if let Some(error) = one_way_file_error(&action) {
                        let permit =
                            self.budget
                                .try_reserve(RecordClass::Ordinary, CONTROL, CONTROL)?;
                        return self.offer(
                            permit,
                            Body::Message(error),
                            Fence::Local {
                                job: id,
                                receipt: None,
                            },
                        );
                    }
                }
                match action.union {
                    Some(A::ReadDir(req)) => ipc::FS::ReadDir {
                        dir: req.path,
                        include_hidden: req.include_hidden,
                    },
                    Some(A::ReadEmptyDirs(req)) => ipc::FS::ReadEmptyDirs {
                        dir: req.path,
                        include_hidden: req.include_hidden,
                    },
                    Some(A::AllFiles(req)) => {
                        if crate::common::need_fs_cm_send_files() {
                            ipc::FS::ReadAllFiles {
                                path: req.path,
                                id,
                                conn_id,
                                include_hidden: req.include_hidden,
                            }
                        } else {
                            return self.scan(Some(req), None, conn_id, overwrite_detection);
                        }
                    }
                    Some(A::Send(req)) => {
                        if self.contains_job(id) {
                            return self.send_file_error(
                                id,
                                req.file_num,
                                "Read job already active",
                            );
                        }
                        if self.jobs_full() {
                            return self.send_file_error(
                                id,
                                req.file_num,
                                "Too many active file jobs",
                            );
                        }
                        if crate::common::need_fs_cm_send_files() {
                            ipc::FS::ReadFile {
                                path: req.path,
                                id,
                                conn_id,
                                file_num: req.file_num,
                                include_hidden: req.include_hidden,
                                overwrite_detection,
                                pipelined: false,
                            }
                        } else {
                            return self.scan(None, Some(req), conn_id, overwrite_detection);
                        }
                    }
                    Some(A::OpenWindowedRead(req)) => return self.open_window(req, conn_id),
                    Some(A::NextReadWindow(req)) => return self.next_window(req, conn_id),
                    Some(A::Receive(req)) => {
                        if self.contains_job(id) {
                            return self.send_file_error(
                                id,
                                req.file_num,
                                "File job already active",
                            );
                        }
                        if self.jobs_full() {
                            return self.send_file_error(
                                id,
                                req.file_num,
                                "Too many active file jobs",
                            );
                        }
                        let retained = req
                            .files
                            .iter()
                            .try_fold(
                                req.path.len()
                                    + req.files.len() * size_of::<(String, u64)>()
                                    + size_of::<ipc::FS>(),
                                |size, file| size.checked_add(file.name.len()),
                            )
                            .context("File upload descriptor exceeds staging limit")?;
                        let _descriptor =
                            self.budget
                                .try_reserve(RecordClass::Ordinary, retained, 0)?;
                        let files = req
                            .files
                            .iter()
                            .map(|file| (file.name.clone(), file.modified_time))
                            .collect();
                        self.cm_request(ipc::FS::NewWrite {
                            path: req.path.clone(),
                            id,
                            conn_id,
                            file_num: req.file_num,
                            files,
                            overwrite_detection,
                            total_size: req.total_size,
                        })?;
                        self.check_recovery()?;
                        conn.post_file_audit(
                            FileAuditType::RemoteReceive,
                            &req.path,
                            Connection::get_files_for_audit(JobType::Generic, req.files),
                            json!({}),
                        );
                        conn.file_transferred = true;
                        return Ok(());
                    }
                    Some(A::SendConfirm(req)) => return self.confirm(req, conn_id),
                    Some(A::Create(req)) => ipc::FS::CreateDir { path: req.path, id },
                    Some(A::RemoveDir(req)) => ipc::FS::RemoveDir {
                        path: req.path,
                        id,
                        recursive: req.recursive,
                    },
                    Some(A::RemoveFile(req)) => ipc::FS::RemoveFile {
                        path: req.path,
                        id,
                        file_num: req.file_num,
                    },
                    Some(A::Rename(req)) => ipc::FS::Rename {
                        id,
                        path: req.path,
                        new_name: req.new_name,
                    },
                    Some(A::Cancel(_)) => return Ok(()),
                    _ => bail!("Unsupported QUIC file action"),
                }
            }
            Request::Response(response) => {
                if !self.cm_writes.contains_key(&id) {
                    return Ok(());
                }
                match response.union {
                    Some(R::Block(block)) => ipc::FS::WriteBlock {
                        id,
                        file_num: block.file_num,
                        data: block.data,
                        compressed: block.compressed,
                    },
                    Some(R::Done(done)) => ipc::FS::WriteDone {
                        id,
                        file_num: done.file_num,
                    },
                    Some(R::Error(error)) => ipc::FS::WriteError {
                        id,
                        file_num: error.file_num,
                        err: error.error,
                    },
                    Some(R::Digest(digest)) => ipc::FS::CheckDigest {
                        id,
                        file_num: digest.file_num,
                        file_size: digest.file_size,
                        last_modified: digest.last_modified,
                        is_upload: true,
                        is_resume: digest.is_resume,
                    },
                    _ => return Ok(()),
                }
            }
        };
        self.cm_request(request)
    }

    fn contains_job(&self, id: i32) -> bool {
        self.cm_reads.contains_key(&id)
            || self.cm_writes.contains_key(&id)
            || self
                .local
                .as_ref()
                .is_some_and(|local| fs::get_job_immutable(id, &local.jobs).is_some())
    }

    fn jobs_full(&self) -> bool {
        self.cm_reads.len()
            + self.cm_writes.len()
            + self.local.as_ref().map_or(0, |local| local.jobs.len())
            >= ACTIVE_JOBS
    }

    fn scan(
        &mut self,
        listing: Option<ReadAllFiles>,
        read: Option<FileTransferSendRequest>,
        conn_id: i32,
        overwrite: bool,
    ) -> ResultType<()> {
        let id = read
            .as_ref()
            .map(|req| req.id)
            .or_else(|| listing.as_ref().map(|req| req.id))
            .context("Missing file scan request")?;
        let permit = self
            .budget
            .try_reserve(RecordClass::Ordinary, METADATA * 6, METADATA)?;
        self.start_worker(Some(id), move |state, admitted| async move {
            let output = tokio::task::spawn_blocking(move || -> ResultType<LocalResult> {
                let max_files = Some(crate::ui_cm_interface::get_max_validated_files());
                let cancelled = || !admitted.job_current();
                let limits =
                    fs::ScanLimits::new(METADATA, METADATA * 2, max_files).with_cancel(&cancelled);
                if !admitted.current() {
                    return Ok(LocalResult::None);
                }
                let (path, file, result) = if let Some(req) = read {
                    let path = req.path;
                    let result = admitted
                        .submit(|| {
                            fs::TransferJob::new_read_bounded(
                                id,
                                JobType::Generic,
                                String::new(),
                                fs::DataSource::FilePath(PathBuf::from(&path)),
                                req.file_num,
                                req.include_hidden,
                                true,
                                overwrite,
                                limits,
                            )
                        })
                        .map(|mut job| {
                            job.conn_id = conn_id;
                            (job.files().clone(), Some(job))
                        });
                    (path, req.file_num, result)
                } else {
                    let req = listing.context("Missing recursive file request")?;
                    let result = admitted
                        .submit(|| {
                            fs::get_recursive_files_bounded(&req.path, req.include_hidden, limits)
                        })
                        .map(|files| (files, None));
                    (req.path, -1, result)
                };
                if !admitted.current() {
                    return Ok(LocalResult::None);
                }
                let (message, job) = match result {
                    Ok((files, job)) => (fs::new_dir(id, path.clone(), files), job),
                    Err(error) => (fs::new_error(id, error, file), None),
                };
                Ok(LocalResult::Header {
                    job,
                    path,
                    message,
                    permit,
                    id,
                })
            })
            .await
            .map_err(Into::into)
            .and_then(|result| result);
            (state, output)
        })
    }

    fn open_window(&mut self, req: FileTransferSendRequest, conn_id: i32) -> ResultType<()> {
        let id = req.id;
        if !self.window_advertised
            || id <= self.last_window
            || self.window.is_some()
            || self.contains_job(id)
            || self.jobs_full()
            || req.file_num != 0
        {
            return self.send_file_error(id, 0, "Windowed read unavailable");
        }
        #[cfg(windows)]
        if crate::common::need_fs_cm_send_files() {
            self.cm_request(ipc::FS::OpenWindowedRead {
                id,
                conn_id,
                path: req.path,
                include_hidden: req.include_hidden,
            })?;
            self.last_window = id;
            self.window = Some(id);
            return Ok(());
        }
        let permit = self
            .budget
            .try_reserve(RecordClass::Ordinary, METADATA * 2, METADATA)?;
        self.start_worker(Some(id), move |state, admitted| async move {
            let result = if admitted.current() {
                let path = req.path;
                let outcome = admitted
                    .run(fs::TransferJob::new_windowed_read(
                        id,
                        path.clone(),
                        req.include_hidden,
                    ))
                    .await;
                if admitted.current() {
                    let (job, message) = match outcome {
                        Ok(mut job) => {
                            job.conn_id = conn_id;
                            let message = fs::new_dir(id, path.clone(), job.files().clone());
                            (Some(job), message)
                        }
                        Err(error) => (None, fs::new_error(id, error, 0)),
                    };
                    LocalResult::Header {
                        job,
                        path,
                        message,
                        permit,
                        id,
                    }
                } else {
                    LocalResult::None
                }
            } else {
                LocalResult::None
            };
            (state, Ok(result))
        })?;
        self.last_window = id;
        self.window = Some(id);
        Ok(())
    }

    fn next_window(&mut self, req: NextReadWindow, conn_id: i32) -> ResultType<()> {
        if self.window != Some(req.id) {
            return Ok(());
        }
        let _continuation = self.budget.try_reserve(RecordClass::Ordinary, CONTROL, 0)?;
        if let Some(read) = self.cm_reads.get_mut(&req.id) {
            #[cfg(windows)]
            if let Some(window) = read.window.as_mut() {
                match window.grant(req.written_blocks) {
                    Ok(true) => {
                        return self.cm_request(ipc::FS::NextReadWindow {
                            id: req.id,
                            conn_id,
                            written_blocks: req.written_blocks,
                        })
                    }
                    Ok(false) => return Ok(()),
                    Err(error) => {
                        self.cancel(req.id)?;
                        return self.send_file_error(req.id, 0, error);
                    }
                }
            }
            #[cfg(not(windows))]
            let _ = (read, conn_id);
        }
        let Some(window) = self
            .local
            .as_mut()
            .and_then(|local| fs::get_job(req.id, &mut local.jobs))
            .and_then(|job| job.read_window.as_mut())
        else {
            return Ok(());
        };
        if let Err(error) = window.grant(req.written_blocks) {
            self.cancel(req.id)?;
            self.send_file_error(req.id, 0, error)?;
        }
        Ok(())
    }

    fn confirm(&mut self, req: FileTransferSendConfirmRequest, conn_id: i32) -> ResultType<()> {
        if self.window == Some(req.id) {
            return Ok(());
        }
        if self
            .local
            .as_ref()
            .is_some_and(|local| fs::get_job_immutable(req.id, &local.jobs).is_some())
        {
            let permit = self.budget.try_reserve(RecordClass::Ordinary, CONTROL, 0)?;
            return self.start_worker(Some(req.id), move |mut state, admitted| async move {
                if let Some(job) = fs::get_job(req.id, &mut state.jobs) {
                    if admitted.current() {
                        let result = admitted
                            .run(async {
                                job.confirm(&req).await;
                                Ok(())
                            })
                            .await;
                        if let Err(error) = result {
                            return (state, Err(error));
                        }
                    }
                }
                drop(permit);
                (state, Ok(LocalResult::None))
            });
        }
        if let Some(job) = self.cm_reads.get_mut(&req.id) {
            if job.file != req.file_num || !job.waiting {
                return Ok(());
            }
            let _continuation = self.budget.try_reserve(RecordClass::Ordinary, CONTROL, 0)?;
            let skip = req.skip();
            job.waiting = false;
            if skip {
                job.file = job.file.checked_add(1).context("File number overflow")?;
            }
            return self.cm_request(ipc::FS::SendConfirmForRead {
                id: req.id,
                file_num: req.file_num,
                skip,
                offset_blk: req.offset_blk(),
                conn_id,
            });
        }
        if self.cm_writes.contains_key(&req.id) {
            let permit = self
                .budget
                .try_reserve(RecordClass::Ordinary, CONTROL, CONTROL)?;
            let result = self.cm_request(ipc::FS::SendConfirm(req.write_to_bytes()?));
            drop(permit);
            return result;
        }
        Ok(())
    }

    fn result(
        &mut self,
        conn: &mut Connection,
        result: Result<GrantedResult, oneshot::error::RecvError>,
    ) -> ResultType<()> {
        self.check_recovery()?;
        self.cm_result.take();
        let cm = self
            .cm
            .as_mut()
            .context("Missing file connection manager")?;
        let result = match result {
            Ok(result) => result,
            Err(_) if !self.leg.is_closed() => return Ok(()),
            Err(error) => return Err(error.into()),
        };
        let grant = result.grant;
        ensure!(self.cm_grant == Some(grant), "Unexpected QUIC file result");
        if !cm.current(grant) || !conn.file || !conn.file_v1_permission_allows() {
            drop(result);
            cm.finish(grant, Disposition::Discarded)?;
            self.cm_grant = None;
            return Ok(());
        }
        if result.kind == ResultKind::None {
            drop(result);
            cm.finish(grant, Disposition::Discarded)?;
            self.cm_grant = None;
            match grant.operation {
                Operation::NewWrite => {
                    self.cm_writes.insert(grant.job, grant);
                }
                Operation::WriteError | Operation::WriteDone => {
                    self.cm_writes.remove(&grant.job);
                }
                Operation::ReadStep => {
                    if let Some(read) = self.cm_reads.remove(&grant.job) {
                        cm.cancel_job(read.origin)?;
                        if self.window == Some(grant.job) {
                            self.window = None;
                        }
                        self.send_file_error(
                            grant.job,
                            grant.file,
                            "File reader made no progress",
                        )?;
                    }
                }
                _ => {}
            }
            return Ok(());
        }
        let effect = match (grant.operation, result.kind) {
            (Operation::OpenRead | Operation::OpenWindow, ResultKind::Directory) => {
                let message = Message::parse_from_bytes(&result.bytes)?;
                let Some(message::Union::FileResponse(response)) = message.union else {
                    bail!("Missing delegated file response");
                };
                let Some(file_response::Union::Dir(dir)) = response.union else {
                    bail!("Missing delegated file directory");
                };
                if grant.operation == Operation::OpenWindow {
                    ensure!(
                        dir.entries.len() == 1
                            && dir.entries[0].name.is_empty()
                            && dir.entries[0].entry_type.enum_value() == Ok(FileType::File),
                        "Invalid windowed read header"
                    );
                }
                conn.post_file_audit(
                    FileAuditType::RemoteSend,
                    &dir.path,
                    Connection::get_files_for_audit(JobType::Generic, dir.entries),
                    json!({}),
                );
                conn.file_transferred = true;
                if grant.operation == Operation::OpenWindow {
                    CmEffect::OpenWindow
                } else {
                    CmEffect::OpenRead
                }
            }
            (Operation::ReadStep, ResultKind::Digest) => CmEffect::WaitForConfirm,
            (Operation::ReadStep, ResultKind::Block) => {
                let block = Message::parse_from_bytes(&result.bytes)?;
                let block = block.file_response().block();
                if block.data.is_empty() {
                    CmEffect::AdvanceRead
                } else {
                    if let Some(window) = self
                        .cm_reads
                        .get_mut(&grant.job)
                        .and_then(|read| read.window.as_mut())
                    {
                        window.charge()?;
                    }
                    CmEffect::None
                }
            }
            (Operation::OpenWindow | Operation::OpenRead, ResultKind::Error)
            | (Operation::ReadStep, ResultKind::Done | ResultKind::Error)
            | (Operation::NextWindow, ResultKind::Error) => CmEffect::RetireRead,
            (Operation::WriteDone | Operation::WriteError, _) => {
                self.cm_writes.remove(&grant.job);
                CmEffect::None
            }
            _ => CmEffect::None,
        };
        self.offer(
            result.permit,
            Body::Encoded(result.bytes),
            Fence::Cm { grant, effect },
        )
    }

    fn flushed(&mut self, receipt: Fence) -> ResultType<()> {
        self.check_recovery()?;
        if let Fence::Local { job, .. } = &receipt {
            if self.local_record_pending == Some(*job) {
                self.local_record_pending = None;
            }
        }
        match receipt {
            Fence::Control => {}
            Fence::QosReply => self.qos_reply = false,
            Fence::QosRequest => self.qos_request = false,
            Fence::Login => {
                if let Some(recovery) = &mut self.recovery {
                    recovery.arm()?;
                }
                self.login_flushed = true;
            }
            Fence::Recovery(control) => {
                if let Some(recovery) = &mut self.recovery {
                    recovery.control_flushed(control);
                }
            }
            Fence::Local {
                job,
                receipt: Some(receipt),
            } => {
                if let Some(local) = self.local.as_mut() {
                    if let Some(log) = local.pump.flushed(&receipt, &mut local.jobs) {
                        if self.window == Some(job) {
                            self.window = None;
                        }
                        self.send_ui(ipc::Data::FileTransferLog(("transfer".to_owned(), log)));
                    } else if self.next_local_progress <= Instant::now() {
                        if let Some(job) = fs::get_job_immutable(job, &local.jobs) {
                            let log = fs::serialize_transfer_job(job, false, false, "");
                            self.next_local_progress = Instant::now() + Duration::from_secs(1);
                            self.send_ui(ipc::Data::FileTransferLog(("transfer".to_owned(), log)));
                        }
                    }
                }
            }
            Fence::Local { receipt: None, .. } => {}
            Fence::Cm { grant, effect } => {
                let cm = self
                    .cm
                    .as_mut()
                    .context("Missing file connection manager")?;
                cm.finish(grant, Disposition::Flushed)?;
                self.cm_grant = None;
                match effect {
                    CmEffect::OpenRead | CmEffect::OpenWindow => {
                        self.cm_reads.insert(
                            grant.job,
                            DelegatedRead {
                                origin: grant,
                                file: grant.file,
                                waiting: false,
                                window: matches!(effect, CmEffect::OpenWindow)
                                    .then(fs::ReadWindow::default),
                            },
                        );
                    }
                    CmEffect::AdvanceRead => {
                        if let Some(read) = self.cm_reads.get_mut(&grant.job) {
                            read.file = read.file.checked_add(1).context("File number overflow")?;
                        }
                    }
                    CmEffect::WaitForConfirm => {
                        if let Some(read) = self.cm_reads.get_mut(&grant.job) {
                            read.waiting = true;
                        }
                    }
                    CmEffect::RetireRead => {
                        self.cm_reads.remove(&grant.job);
                        if self.window == Some(grant.job) {
                            self.window = None;
                        }
                    }
                    CmEffect::None => {}
                }
            }
        }
        Ok(())
    }
}

struct Admitted {
    authority: Option<AuthorityCheck>,
    cancelled: Arc<AtomicBool>,
    control: file_ipc::Control,
}

impl Admitted {
    fn current(&self) -> bool {
        self.job_current()
            && self
                .authority
                .as_ref()
                .map_or(true, |check| check.current().is_some())
    }

    fn job_current(&self) -> bool {
        !self.cancelled.load(Ordering::Acquire) && self.control.admits_files()
    }

    fn submit<T>(&self, operation: impl FnOnce() -> ResultType<T>) -> ResultType<T> {
        match self.authority.as_ref() {
            Some(check) => check
                .with_current(|_| {
                    ensure!(self.job_current(), "Local file job ended");
                    operation()
                })
                .ok_or(Terminal::Revoked)?,
            None => operation(),
        }
    }

    async fn run<T>(
        &self,
        operation: impl std::future::Future<Output = ResultType<T>>,
    ) -> ResultType<T> {
        guarded_file(self.authority.as_ref(), || self.job_current(), operation).await
    }
}

impl FileIo {
    fn start_worker<F, Fut>(&mut self, job: Option<i32>, work: F) -> ResultType<()>
    where
        F: FnOnce(LocalFiles, Admitted) -> Fut + Send + 'static,
        Fut: std::future::Future<Output = (LocalFiles, ResultType<LocalResult>)> + Send + 'static,
    {
        let state = self
            .local
            .take()
            .context("Previous local file step remains active")?;
        let owned_jobs = state.jobs.iter().map(|job| job.id).collect();
        let control = self
            .cm
            .as_ref()
            .context("Missing file connection manager")?
            .control
            .clone();
        let cancelled = Arc::new(AtomicBool::new(false));
        let admitted = Admitted {
            authority: self.authority(),
            cancelled: cancelled.clone(),
            control,
        };
        let task = tokio::spawn(async move {
            let (state, output) = work(state, admitted).await;
            Work { state, output }
        });
        self.worker = Some(Worker {
            task,
            cancelled,
            job,
            owned_jobs,
            cancelled_jobs: HashSet::new(),
        });
        Ok(())
    }

    fn worker_done(
        &mut self,
        conn: &mut Connection,
        result: Result<Work, tokio::task::JoinError>,
    ) -> ResultType<()> {
        self.check_recovery()?;
        let worker = self.worker.take().context("Unexpected local file result")?;
        let Work { mut state, output } = result?;
        for id in worker.cancelled_jobs {
            state.pump.cancel(id);
            if let Some(job) = fs::remove_job(id, &mut state.jobs) {
                let log = fs::serialize_transfer_job(&job, false, true, "");
                self.send_ui(ipc::Data::FileTransferLog(("transfer".to_owned(), log)));
            }
        }
        if worker.cancelled.load(Ordering::Acquire)
            || !self.current()
            || !conn.file
            || !conn.file_v1_permission_allows()
        {
            if let Some(id) = worker.job {
                state.pump.cancel(id);
                fs::remove_job(id, &mut state.jobs);
            }
            self.local = Some(state);
            return Ok(());
        }
        self.local = Some(state);
        match output? {
            LocalResult::None => {}
            LocalResult::Listing { request, permit } => {
                self.cm_request(request)?;
                drop(permit);
            }
            LocalResult::Header {
                job,
                path,
                message,
                permit,
                id,
            } => {
                if let Some(job) = job {
                    conn.post_file_audit(
                        FileAuditType::RemoteSend,
                        &path,
                        Connection::get_files_for_audit(JobType::Generic, job.files().clone()),
                        json!({}),
                    );
                    conn.file_transferred = true;
                    self.local
                        .as_mut()
                        .context("Missing local file state")?
                        .jobs
                        .push(job);
                } else if self.window == Some(id) {
                    self.window = None;
                }
                self.local_record_pending = Some(id);
                self.offer(
                    permit,
                    Body::Message(message),
                    Fence::Local {
                        job: id,
                        receipt: None,
                    },
                )?;
            }
            LocalResult::Record(record) => {
                let job = record.receipt.job_id();
                self.local_record_pending = Some(job);
                self.offer(
                    record.permit,
                    Body::Message(record.message),
                    Fence::Local {
                        job,
                        receipt: Some(record.receipt),
                    },
                )?;
            }
        }
        Ok(())
    }
}

fn field<'a>(bytes: &mut &'a [u8]) -> ResultType<(u32, &'a [u8])> {
    let mut wire = CodedInputStream::from_bytes(bytes);
    let tag = wire
        .read_raw_tag_or_eof()?
        .context("Missing file record field")?;
    let ty = WireType::new(tag & 7).context("Invalid file record field")?;
    let (start, end) = if ty == WireType::LengthDelimited {
        let length = usize::try_from(wire.read_raw_varint32()?)?;
        let start = usize::try_from(wire.pos())?;
        (
            start,
            start
                .checked_add(length)
                .context("Oversized file record length")?,
        )
    } else {
        ensure!(
            matches!(ty, WireType::Varint | WireType::Fixed32 | WireType::Fixed64),
            "Invalid file record group"
        );
        let start = usize::try_from(wire.pos())?;
        wire.skip_field(ty)?;
        (start, usize::try_from(wire.pos())?)
    };
    let value = bytes.get(start..end).context("Truncated file record")?;
    *bytes = &bytes[end..];
    Ok((tag, value))
}

fn unique_fields(mut bytes: &[u8], tags: &[u32]) -> ResultType<()> {
    let mut seen = 0u32;
    while !bytes.is_empty() {
        let (tag, _) = field(&mut bytes)?;
        let index = tags
            .iter()
            .position(|allowed| *allowed == tag)
            .context("Unexpected file field")?;
        let bit = 1 << index;
        ensure!(seen & bit == 0, "Repeated file field");
        seen |= bit;
    }
    Ok(())
}

fn validate_misc(mut body: &[u8]) -> ResultType<bool> {
    let (tag, mut value) = field(&mut body)?;
    ensure!(body.is_empty(), "Multiple file control fields");
    match tag {
        74 => Ok(true),        // CloseReason
        80 | 248 => Ok(false), // RefreshVideo or RefreshVideoDisplay
        #[cfg(windows)]
        280 => Ok(true), // SelectedSid
        58 => {
            let tags = [
                8, 16, 24, 32, 40, 48, 56, 64, 72, 82, 88, 96, 120, 128, 136, 144, 152,
            ];
            unique_fields(value, &tags)?;
            while !value.is_empty() {
                let (tag, mut decoding) = field(&mut value)?;
                if tag == 82 {
                    unique_fields(decoding, &[8, 16, 24, 32, 40, 48, 58, 64])?;
                    while !decoding.is_empty() {
                        let (tag, ability) = field(&mut decoding)?;
                        if tag == 58 {
                            unique_fields(ability, &[8, 16, 24, 32, 40])?;
                        }
                    }
                }
            }
            // The existing scope predicate handles mixed options.
            Ok(true)
        }
        _ => bail!("Unexpected file control"),
    }
}

pub(super) fn validate_record(bytes: &[u8], capacity: usize) -> ResultType<bool> {
    ensure!(bytes.len() <= METADATA, "File record exceeds its limit");
    let mut remaining = INBOUND_SCRATCH_BYTES
        .checked_sub(capacity)
        .and_then(|room| room.checked_sub(2 * bytes.len() + size_of::<Message>()))
        .context("Decoded file record exceeds its staging allowance")?;
    let mut rest = bytes;
    let (kind, mut body) = field(&mut rest)?;
    ensure!(rest.is_empty(), "Multiple file session envelopes");
    match kind {
        // Existing clipboard broadcasts and repeated authorized login have no effects.
        58 | 130 | 226 => return Ok(false),
        42 => unique_fields(body, &[8, 16, 24, 32])?,
        154 => {
            ensure!(bytes.len() <= CONTROL, "Oversized file control record");
            return validate_misc(body);
        }
        138 | 146 => {
            let (action, mut payload) = field(&mut body)?;
            ensure!(body.is_empty(), "Multiple file action fields");
            if !matches!((kind, action), (138, 26) | (146, 18)) {
                ensure!(payload.len() <= CONTROL, "Oversized file descriptor");
            }
            match (kind, action) {
                (138, 26) => {
                    let mut entries = 0;
                    let mut scalars = 0u64;
                    while !payload.is_empty() {
                        let (tag, data) = field(&mut payload)?;
                        if tag == 26 {
                            entries += 1;
                            ensure!(
                                entries
                                    <= METADATA
                                        / (size_of::<FileEntry>() + size_of::<(String, u64)>()),
                                "File upload manifest exceeds its staging allowance"
                            );
                            ensure!(data.len() <= PATH, "Oversized file upload entry");
                            unique_fields(data, &[8, 18, 24, 32, 40])?;
                            // Allow for vector growth, including old slots during a reallocation,
                            // and the minimum allocation for a short name.
                            remaining = remaining
                                .checked_sub(4 * size_of::<FileEntry>() + 8)
                                .context("Decoded upload manifest exceeds its staging allowance")?;
                        } else {
                            ensure!(matches!(tag, 8 | 18 | 32 | 40), "Unexpected upload field");
                            ensure!(data.len() <= PATH, "Oversized file upload path");
                            let bit = 1u64 << tag;
                            ensure!(scalars & bit == 0, "Repeated upload field");
                            scalars |= bit;
                        }
                    }
                }
                (146, 18) => {
                    ensure!(
                        payload.len() <= fs::FILE_BLOCK_SIZE + 64,
                        "Oversized file block"
                    );
                    unique_fields(payload, &[8, 16, 26, 32, 40])?;
                }
                (138, 10 | 90) => unique_fields(payload, &[10, 16])?,
                (138, 18 | 98) => unique_fields(payload, &[8, 18, 24, 32, 40])?,
                (138, 34) => unique_fields(payload, &[8, 18])?,
                (138, 42 | 50 | 58) | (146, 26) => unique_fields(payload, &[8, 18, 24])?,
                (138, 66) => unique_fields(payload, &[8])?,
                (138, 74) => unique_fields(payload, &[8, 16, 24, 32])?,
                (138, 82) => unique_fields(payload, &[8, 18, 26])?,
                (138, 106) | (146, 34) => unique_fields(payload, &[8, 16])?,
                (146, 42) => unique_fields(payload, &[8, 16, 24, 32, 40, 48, 56, 64])?,
                _ => bail!("Unexpected file request or response"),
            }
        }
        _ => bail!("Unexpected message on a file session"),
    }
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn file_upload_manifest_has_a_decode_bound_below_the_frame_limit() {
        let mut action = FileAction::new();
        action.set_receive(FileTransferReceiveRequest {
            files: vec![FileEntry::default()],
            ..Default::default()
        });
        let mut message = Message::new();
        message.set_file_action(action.clone());
        let bytes = message.write_to_bytes().unwrap();
        assert!(validate_record(&bytes, bytes.capacity()).unwrap());
        let capacity_without_entry_space =
            INBOUND_SCRATCH_BYTES - (2 * bytes.len() + size_of::<Message>());
        assert!(validate_record(&bytes, capacity_without_entry_space).is_err());

        action.set_receive(FileTransferReceiveRequest {
            path: "upload".into(),
            files: vec![
                FileEntry::default();
                METADATA / (size_of::<FileEntry>() + size_of::<(String, u64)>()) + 1
            ],
            ..Default::default()
        });
        message.set_file_action(action);
        let bytes = message.write_to_bytes().unwrap();
        assert!(bytes.len() < METADATA);
        assert!(validate_record(&bytes, bytes.capacity()).is_err());
    }

    #[test]
    fn file_wire_admits_id_zero_listing_and_ignores_broadcast_clipboard() {
        let mut action = FileAction::new();
        action.set_read_dir(ReadDir::default());
        let mut message = Message::new();
        message.set_file_action(action);
        let bytes = message.write_to_bytes().unwrap();
        assert!(validate_record(&bytes, bytes.capacity()).unwrap());

        message.set_clipboard(Clipboard::default());
        let bytes = message.write_to_bytes().unwrap();
        assert!(!validate_record(&bytes, bytes.capacity()).unwrap());
    }
}
