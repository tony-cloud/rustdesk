use super::{
    admission::{RecoveryAuthority, RecoverySetup, VerifiedRecovery},
    authority::{AuthorityCheck, AuthorityTerminalGuard},
    session::{RecordBudget, RecordClass, RecordPermit, ReserveError, SessionWriter},
};
use crate::platform::transport_v1::{
    BootInstant, RouteBinding, RouteCandidate, RouteError, RouteKey, RouteLease, RouteNotice,
};
use base::message_proto::{Message, TestDelay};
use hbb_common::{
    futures_util::FutureExt,
    protobuf::Message as _,
    rand::{rngs::OsRng, RngCore},
    thiserror, tokio,
    transport_v1::quic::LegControl,
    ResultType, Stream,
};
use std::{
    collections::HashMap,
    future::{self, Future},
    io,
    pin::Pin,
    sync::{Arc, Mutex, OnceLock, Weak},
    time::Duration,
};

const GRACE: Duration = Duration::from_secs(30);
const PROBE_INTERVAL: Duration = Duration::from_secs(5);
const RESPONSE_WINDOW: Duration = Duration::from_secs(5);
const ROUTE_RETRY: Duration = Duration::from_millis(100);

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct RecoveryFence {
    pub(crate) round: u64,
    pub(crate) policy_generation: u64,
}

#[derive(Clone)]
pub(crate) struct FileStop(Arc<Mutex<Option<AuthorityTerminalGuard>>>);

impl FileStop {
    pub(crate) fn new(authority: &RecoveryAuthority) -> ResultType<Self> {
        Ok(Self(Arc::new(Mutex::new(Some(
            authority.terminal_guard()?,
        )))))
    }

    pub(crate) fn retire(&self) {
        let mut slot = self.0.lock().unwrap();
        drop(slot.take());
    }
}

type WeakStop = Weak<Mutex<Option<AuthorityTerminalGuard>>>;

fn host_stops() -> &'static Mutex<HashMap<i32, WeakStop>> {
    static HOSTS: OnceLock<Mutex<HashMap<i32, WeakStop>>> = OnceLock::new();
    HOSTS.get_or_init(|| Mutex::new(HashMap::new()))
}

pub(crate) struct HostStop {
    id: i32,
    stop: WeakStop,
}

pub(crate) struct HostStopSnapshot(Vec<(i32, WeakStop)>);

impl HostStop {
    pub(crate) fn register(id: i32, stop: &FileStop) -> Self {
        let stop = Arc::downgrade(&stop.0);
        host_stops().lock().unwrap().insert(id, stop.clone());
        Self { id, stop }
    }

    #[cfg(any(windows, target_os = "linux", target_os = "macos"))]
    pub(crate) fn snapshot_console() -> (HostStopSnapshot, Vec<i32>) {
        let hosts = host_stops().lock().unwrap();
        // FileIo registers before ConnectionID adds the connection to the alive list.
        let conns = crate::Connection::alive_conns();
        let selected = conns
            .iter()
            .filter_map(|&id| hosts.get(&id).map(|stop| (id, stop.clone())))
            .collect();
        (HostStopSnapshot(selected), conns)
    }

    fn snapshot() -> HostStopSnapshot {
        HostStopSnapshot(
            host_stops()
                .lock()
                .unwrap()
                .iter()
                .map(|(&id, stop)| (id, stop.clone()))
                .collect(),
        )
    }

    pub(crate) fn retire_all() {
        for (_, stop) in Self::snapshot().0 {
            if let Some(stop) = stop.upgrade() {
                FileStop(stop).retire();
            }
        }
    }
}

impl Drop for HostStop {
    fn drop(&mut self) {
        let mut hosts = host_stops().lock().unwrap();
        if hosts
            .get(&self.id)
            .is_some_and(|stop| Weak::ptr_eq(stop, &self.stop))
        {
            hosts.remove(&self.id);
        }
    }
}

impl HostStopSnapshot {
    pub(crate) fn retire_if_present(&self, id: i32) -> bool {
        let Some((_, stop)) = self.0.iter().find(|(host, _)| *host == id) else {
            return false;
        };
        if let Some(stop) = stop.upgrade() {
            FileStop(stop).retire();
        }
        true
    }
}

pub(crate) async fn guarded_file<T>(
    check: Option<&AuthorityCheck>,
    current: impl Fn() -> bool,
    operation: impl Future<Output = ResultType<T>>,
) -> ResultType<T> {
    let Some(check) = check else {
        return operation.await;
    };
    let mut operation = std::pin::pin!(operation);
    future::poll_fn(|cx| {
        check
            .with_current(|_| {
                if current() {
                    operation.as_mut().poll(cx)
                } else {
                    std::task::Poll::Ready(Err(Terminal::Revoked.into()))
                }
            })
            .unwrap_or_else(|| std::task::Poll::Ready(Err(Terminal::Revoked.into())))
    })
    .await
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum Terminal {
    #[error("QUIC recovery is unavailable for this session")]
    Unavailable,
    #[error("QUIC recovery timed out")]
    Expired,
    #[error("QUIC session stopped")]
    Stopped,
    #[error("QUIC session authorization changed")]
    Revoked,
    #[error("QUIC stream closed")]
    StreamClosed,
    #[error("QUIC recovery clock is unavailable")]
    Clock,
    #[error("QUIC recovery could not create a peer challenge")]
    Entropy,
    #[error("{0}")]
    Route(#[from] RouteError),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct Attachment {
    fence: RecoveryFence,
    leg: usize,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct RecoveryControl {
    attachment: Attachment,
    time: i64,
    from_client: bool,
}

impl RecoveryControl {
    pub(crate) fn message(self) -> Message {
        let mut msg = Message::new();
        msg.set_test_delay(TestDelay {
            time: self.time,
            from_client: self.from_client,
            ..Default::default()
        });
        msg
    }

    pub(crate) fn reserve(self, budget: &RecordBudget) -> ResultType<(RecordPermit, Message)> {
        let message = self.message();
        let size = usize::try_from(message.compute_size())?;
        let permit = budget.try_reserve(
            RecordClass::Recovery,
            size + std::mem::size_of::<Message>() + std::mem::size_of::<Self>(),
            size,
        )?;
        Ok((permit, message))
    }
}

pub(crate) fn queue_controls<W, F>(
    recovery: &mut Recovery,
    writer: &mut SessionWriter<W, F>,
    control_of: impl Fn(&F) -> Option<RecoveryControl>,
    make: impl Fn(RecoveryControl, Message) -> (W, F),
) -> ResultType<()> {
    writer.discard_uncommitted(|fence| {
        control_of(fence).map_or(true, |control| recovery.control_current(control))
    });
    let budget = writer.budget();
    for control in recovery.controls().into_iter().flatten() {
        let (permit, message) = match control.reserve(&budget) {
            Ok(record) => record,
            Err(error) if error.downcast_ref::<ReserveError>() == Some(&ReserveError::Full) => {
                break;
            }
            Err(error) => return Err(error),
        };
        let (body, fence) = make(control, message);
        writer.offer(permit, body, fence)?;
        recovery.control_queued(control);
    }
    Ok(())
}

#[derive(Default)]
struct EchoSlot {
    current: Option<(RecoveryControl, Phase)>,
    next: Option<RecoveryControl>,
}

impl EchoSlot {
    fn receive(&mut self, control: RecoveryControl) {
        match self.current {
            None | Some((_, Phase::Ready | Phase::Queued)) => {
                self.current = Some((control, Phase::Ready));
                self.next = None;
            }
            Some((_, Phase::Committed | Phase::Proven)) => {
                self.next = Some(control);
            }
        }
    }

    fn ready(&self) -> Option<RecoveryControl> {
        self.current
            .and_then(|(control, phase)| (phase == Phase::Ready).then_some(control))
    }

    fn queued(&mut self, control: RecoveryControl) {
        if self.current == Some((control, Phase::Ready)) {
            self.current = Some((control, Phase::Queued));
        }
    }

    fn is_current(&self, control: RecoveryControl) -> bool {
        self.current == Some((control, Phase::Queued))
    }

    fn committed(&mut self, control: RecoveryControl) {
        if self.current == Some((control, Phase::Queued)) {
            self.current = Some((control, Phase::Committed));
        }
    }

    fn flushed(&mut self, control: RecoveryControl) {
        if self.current == Some((control, Phase::Committed)) {
            self.current = self.next.take().map(|next| (next, Phase::Ready));
        }
    }

    fn clear(&mut self) {
        self.current = None;
        self.next = None;
    }
}

pub(crate) struct Recovery {
    active: Option<Active>,
    terminal: Option<Terminal>,
    owner: RecoveryAuthority,
    stop_handle: FileStop,
    armed: bool,
    echo: EchoSlot,
    committed: Option<RecoveryControl>,
}

impl Recovery {
    pub(crate) fn start(
        verified: VerifiedRecovery,
        setup: RecoverySetup,
        round: u64,
        from_client: bool,
        stop_handle: FileStop,
    ) -> Result<Self, Terminal> {
        let check = setup.authority.check();
        let generation = check.current().ok_or(Terminal::Revoked)?;
        let fence = RecoveryFence {
            round,
            policy_generation: generation.get(),
        };
        let leg = verified.into_leg();
        if leg.is_closed() {
            return Err(Terminal::StreamClosed);
        }
        let now = BootInstant::now()?;
        let progress = Progress::new(now)?;
        let binding = setup.binding;
        Ok(Self {
            active: Some(Active {
                attachment: Attachment {
                    fence,
                    leg: leg.stable_id(),
                },
                leg,
                lease: setup.route,
                check,
                binding,
                from_client,
                progress,
                revision: binding.revision,
                route: None,
                lookup: None,
                retry_at: None,
                alarm: now,
                event: None,
            }),
            terminal: None,
            owner: setup.authority,
            stop_handle,
            armed: false,
            echo: EchoSlot::default(),
            committed: None,
        })
    }

    pub(crate) fn check(&self) -> AuthorityCheck {
        self.owner.check()
    }

    pub(super) fn matches_attachment(
        &self,
        stream: &Stream,
        authority: &AuthorityCheck,
        from_client: bool,
    ) -> bool {
        self.active.as_ref().is_some_and(|active| {
            stream.quic_control().map(LegControl::stable_id) == Some(active.attachment.leg)
                && active.from_client == from_client
                && active.check.same_lease(authority)
        })
    }

    pub(crate) fn arm(&mut self) -> Result<(), Terminal> {
        let active = self.active.as_mut().ok_or(Terminal::Unavailable)?;
        let now = BootInstant::now()?;
        active.progress = Progress::new(now)?;
        active.lease.arm(now)?;
        active.alarm = now;
        self.armed = true;
        Ok(())
    }

    pub(crate) async fn wake(&mut self) {
        if !self.armed {
            return future::pending().await;
        }
        let Some(active) = self.active.as_mut() else {
            return future::pending().await;
        };
        if active.event.is_none() {
            active.wake().await;
        }
    }

    pub(crate) fn drive(&mut self) -> Result<(), Terminal> {
        let Some(active) = self.active.as_mut() else {
            return Err(self.terminal.take().unwrap_or(Terminal::Stopped));
        };
        let result = if active.check.current().map(|value| value.get())
            != Some(active.attachment.fence.policy_generation)
        {
            Err(Terminal::Revoked)
        } else if active.leg.is_closed() {
            Err(Terminal::StreamClosed)
        } else if self.armed {
            if active.event.is_none() {
                let _ = active.wake().now_or_never();
            }
            active.drive()
        } else {
            Ok(())
        };
        if result.is_err() {
            self.stop_handle.retire();
        }
        result
    }

    pub(crate) fn controls(&self) -> [Option<RecoveryControl>; 2] {
        if !self.armed {
            return [None, None];
        }
        let echo = self.echo.ready();
        let probe = self
            .active
            .as_ref()
            .filter(|active| {
                self.committed
                    .map_or(true, |control| control.from_client != active.from_client)
            })
            .and_then(|active| {
                active
                    .progress
                    .probe
                    .filter(|probe| probe.phase == Phase::Ready)
                    .map(|probe| active.control(probe.time, active.from_client))
            });
        [echo, probe]
    }

    pub(crate) fn control_queued(&mut self, control: RecoveryControl) {
        self.echo.queued(control);
        if let Some(probe) = self.local_probe(control) {
            if probe.phase == Phase::Ready {
                probe.phase = Phase::Queued;
            }
        }
    }

    pub(crate) fn control_current(&self, control: RecoveryControl) -> bool {
        self.armed
            && self.active.as_ref().is_some_and(|active| {
                control.attachment == active.attachment
                    && if control.from_client != active.from_client {
                        self.echo.is_current(control)
                    } else {
                        active.progress.probe.is_some_and(|probe| {
                            probe.phase == Phase::Queued && probe.time == control.time
                        })
                    }
            })
    }

    pub(crate) fn control_committed(&mut self, control: RecoveryControl) {
        self.committed = Some(control);
        self.echo.committed(control);
        if let Some(probe) = self.local_probe(control) {
            if probe.phase == Phase::Queued {
                probe.phase = Phase::Committed;
            }
        }
    }

    pub(crate) fn control_flushed(&mut self, control: RecoveryControl) {
        if self.committed == Some(control) {
            self.committed = None;
        }
        self.echo.flushed(control);
    }

    pub(crate) fn handle_test_delay(
        &mut self,
        delay: &TestDelay,
        allow_echo: bool,
    ) -> Result<(), Terminal> {
        self.drive()?;
        if delay.time >= 0 || delay.last_delay != 0 || delay.target_bitrate != 0 {
            return Ok(());
        }
        if let Some(active) = self.active.as_mut() {
            if delay.from_client != active.from_client {
                if allow_echo {
                    self.echo
                        .receive(active.control(delay.time, delay.from_client));
                }
            } else if self.armed {
                active.progress.record_echo(delay.time);
            }
        }
        self.drive()
    }

    #[cfg(test)]
    pub(crate) fn is_disrupted(&self) -> bool {
        self.active
            .as_ref()
            .is_some_and(|active| active.progress.deadline.is_some())
    }

    #[cfg(test)]
    pub(crate) fn proven_count(&self) -> u64 {
        self.active
            .as_ref()
            .map_or(0, |active| active.progress.proven_count)
    }

    /// Report EOF, writer failure, explicit stop or revocation before processing buffered work.
    pub(crate) fn stop(&mut self, terminal: Terminal) {
        if let Some(active) = self.active.take() {
            self.echo.clear();
            self.stop_handle.retire();
            active.leg.close();
            self.terminal = Some(terminal);
        }
    }

    fn local_probe(&mut self, control: RecoveryControl) -> Option<&mut Probe> {
        let active = self.active.as_mut()?;
        if control.attachment != active.attachment || control.from_client != active.from_client {
            return None;
        }
        active
            .progress
            .probe
            .as_mut()
            .filter(|probe| probe.time == control.time)
    }
}

impl Drop for Recovery {
    fn drop(&mut self) {
        self.stop(Terminal::Stopped);
    }
}

struct Active {
    attachment: Attachment,
    leg: LegControl,
    lease: Arc<RouteLease>,
    check: AuthorityCheck,
    binding: RouteBinding,
    from_client: bool,
    progress: Progress,
    revision: u64,
    route: Option<RouteCheck>,
    lookup: Option<Lookup>,
    retry_at: Option<BootInstant>,
    alarm: BootInstant,
    event: Option<Event>,
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum RouteCheck {
    Inspect,
    Replace,
}

impl RouteCheck {
    fn observe(
        pending: &mut Option<Self>,
        progress: &mut Progress,
        notice: RouteNotice,
        now: BootInstant,
    ) -> Result<(), Terminal> {
        if notice.gap_at.is_some() {
            return Err(RouteError::ObserverUnavailable.into());
        }
        if let Some(at) = notice.invalidated_at {
            progress.disrupt(at, now)?;
            *pending = Some(Self::Replace);
        } else if notice.observed_at.is_some() {
            pending.get_or_insert(Self::Inspect);
        }
        Ok(())
    }

    fn inspected(
        pending: &mut Option<Self>,
        progress: &mut Progress,
        installed: RouteKey,
        observed: RouteKey,
        now: BootInstant,
    ) -> Result<(), Terminal> {
        if installed == observed {
            *pending = None;
        } else {
            // Generic hints can predate confirmed route loss by multiple healthy probes.
            progress.disrupt(now, now)?;
            *pending = Some(Self::Replace);
        }
        Ok(())
    }
}

type LookupResult = Result<RouteOutcome, RouteError>;
type LookupFuture = Pin<Box<dyn Future<Output = LookupResult> + Send>>;

struct Lookup {
    revision: u64,
    future: LookupFuture,
}

enum RouteOutcome {
    Inspected(RouteKey),
    Selected(RouteCandidate),
}

enum Event {
    Closed,
    Notice(Result<RouteNotice, RouteError>),
    Lookup(u64, LookupResult),
}

impl Active {
    async fn wake(&mut self) {
        let wait_lookup = async {
            match self.lookup.as_mut() {
                Some(lookup) => (lookup.revision, lookup.future.as_mut().await),
                None => future::pending().await,
            }
        };
        self.event = Some(tokio::select! {
            biased;
            _ = self.leg.closed() => Event::Closed,
            (revision, result) = wait_lookup => Event::Lookup(revision, result),
            notice = self.lease.changed() => Event::Notice(notice),
        });
    }

    fn drive(&mut self) -> Result<(), Terminal> {
        let now = BootInstant::now()?;
        let settled = match self.event.take() {
            Some(Event::Closed) => return Err(Terminal::StreamClosed),
            Some(Event::Notice(notice)) => {
                self.notice(notice?, now)?;
                None
            }
            Some(Event::Lookup(revision, result)) => {
                self.lookup = None;
                Some((revision, result))
            }
            None => None,
        };
        // A protected record can win its select before a pending invalidation is polled.
        if let Some(notice) = self.lease.changed().now_or_never() {
            self.notice(notice?, now)?;
        }
        if self.progress.tick(now)? {
            self.route.get_or_insert(RouteCheck::Inspect);
        }
        if let Some((revision, result)) = settled {
            self.finish_lookup(revision, result, now)?;
        }
        let now = BootInstant::now()?;
        if self.progress.tick(now)? {
            self.route.get_or_insert(RouteCheck::Inspect);
        }
        if self.route.is_none() || self.progress.deadline.is_none() {
            self.progress.accept_echo(now)?;
        }
        if self.route != Some(RouteCheck::Replace) {
            self.progress.issue_probe(now)?;
        }

        if let Some(change) = self.route {
            if self.lookup.is_none() && self.retry_at.map_or(true, |at| at <= now) {
                self.start_lookup(change);
            }
        }
        let due = self.retry_at.map_or(self.progress.next_wake(), |at| {
            at.min(self.progress.next_wake())
        });
        if due != self.alarm {
            self.lease.arm(due)?;
            self.alarm = due;
        }
        Ok(())
    }

    fn notice(&mut self, notice: RouteNotice, now: BootInstant) -> Result<(), Terminal> {
        if notice.revision <= self.revision {
            return Ok(());
        }
        self.revision = notice.revision;
        RouteCheck::observe(&mut self.route, &mut self.progress, notice, now)
    }

    fn start_lookup(&mut self, check: RouteCheck) {
        let lease = self.lease.clone();
        let binding = self.binding;
        self.retry_at = None;
        self.lookup = Some(Lookup {
            revision: self.revision,
            future: Box::pin(async move {
                if check == RouteCheck::Replace {
                    lease
                        .socket_for(binding.key.relay)
                        .await
                        .map(RouteOutcome::Selected)
                } else {
                    lease
                        .inspect(binding.local_port)
                        .await
                        .map(RouteOutcome::Inspected)
                }
            }),
        });
    }

    fn finish_lookup(
        &mut self,
        revision: u64,
        result: LookupResult,
        now: BootInstant,
    ) -> Result<(), Terminal> {
        if revision != self.revision {
            match result {
                Ok(RouteOutcome::Selected(candidate)) => {
                    self.lease.discard_candidate(candidate.binding);
                }
                Err(_) if self.route == Some(RouteCheck::Replace) => {
                    self.retry_at = Some(add(now, ROUTE_RETRY)?);
                }
                _ => {}
            }
            return Ok(());
        }
        if self.route.is_none() {
            return Ok(());
        }
        let result = match result {
            Ok(RouteOutcome::Inspected(key)) => RouteCheck::inspected(
                &mut self.route,
                &mut self.progress,
                self.binding.key,
                key,
                now,
            ),
            Ok(RouteOutcome::Selected(candidate)) => self.rebind(candidate),
            Err(error) => Err(error.into()),
        };
        match result {
            Err(Terminal::Route(RouteError::NoRoute)) => {
                self.progress.disrupt(now, now)?;
                self.route = Some(RouteCheck::Replace);
                self.retry_at = Some(add(now, ROUTE_RETRY)?);
                Ok(())
            }
            Err(Terminal::Route(error)) if retryable(&error) => {
                self.retry_at = Some(add(now, ROUTE_RETRY)?);
                Ok(())
            }
            result => result,
        }
    }

    fn rebind(&mut self, candidate: RouteCandidate) -> Result<(), Terminal> {
        let binding = candidate.binding;
        let result = (|| {
            self.progress.check_expiry(BootInstant::now()?)?;
            if self.leg.is_closed() {
                return Err(Terminal::StreamClosed);
            }
            if binding.key.relay != self.binding.key.relay || binding.revision != self.revision {
                return Err(RouteError::Stale.into());
            }
            self.check
                .with_current(|generation| {
                    if generation.get() != self.attachment.fence.policy_generation {
                        return Err(Terminal::Revoked);
                    }
                    self.progress.check_expiry(BootInstant::now()?)?;
                    self.lease
                        .submit_candidate(binding, || self.leg.rebind(candidate.socket))?
                        .map_err(RouteError::Socket)?;
                    self.lease
                        .installed(binding)
                        .map_err(|_| Terminal::Unavailable)?;
                    Ok(())
                })
                .ok_or(Terminal::Revoked)??;
            self.binding = binding;
            self.route = None;
            Ok(())
        })();
        if result.is_err() {
            self.lease.discard_candidate(binding);
        }
        result
    }

    fn control(&self, time: i64, from_client: bool) -> RecoveryControl {
        RecoveryControl {
            attachment: self.attachment,
            time,
            from_client,
        }
    }
}

fn add(at: BootInstant, delay: Duration) -> Result<BootInstant, Terminal> {
    at.checked_add(delay).ok_or(Terminal::Clock)
}

fn retryable(error: &RouteError) -> bool {
    match error {
        RouteError::Busy | RouteError::Stale | RouteError::Transient => true,
        RouteError::Socket(error) => matches!(
            error.kind(),
            io::ErrorKind::AddrInUse
                | io::ErrorKind::AddrNotAvailable
                | io::ErrorKind::HostUnreachable
                | io::ErrorKind::Interrupted
                | io::ErrorKind::NetworkDown
                | io::ErrorKind::NetworkUnreachable
                | io::ErrorKind::TimedOut
                | io::ErrorKind::WouldBlock
        ),
        _ => false,
    }
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum Phase {
    Ready,
    Queued,
    Committed,
    Proven,
}

#[derive(Clone, Copy)]
struct Probe {
    time: i64,
    phase: Phase,
}

struct Progress {
    probe_at: BootInstant,
    expected_at: BootInstant,
    deadline: Option<BootInstant>,
    probe: Option<Probe>,
    #[cfg(test)]
    proven_count: u64,
}

impl Progress {
    fn new(now: BootInstant) -> Result<Self, Terminal> {
        Ok(Self {
            probe_at: now,
            expected_at: add(now, RESPONSE_WINDOW)?,
            deadline: None,
            probe: None,
            #[cfg(test)]
            proven_count: 0,
        })
    }

    fn tick(&mut self, now: BootInstant) -> Result<bool, Terminal> {
        let missed = self.deadline.is_none() && self.expected_at <= now;
        if missed {
            self.disrupt(self.expected_at, now)?;
        }
        self.check_expiry(now)?;
        Ok(missed)
    }

    fn disrupt(&mut self, mut at: BootInstant, now: BootInstant) -> Result<(), Terminal> {
        if self.expected_at <= now {
            at = at.min(self.expected_at);
        }
        let deadline = add(at, GRACE)?;
        self.deadline = Some(
            self.deadline
                .map_or(deadline, |previous| previous.min(deadline)),
        );
        self.probe = None;
        self.probe_at = now;
        self.check_expiry(now)
    }

    fn check_expiry(&self, now: BootInstant) -> Result<(), Terminal> {
        if self.deadline.is_some_and(|deadline| deadline <= now) {
            return Err(Terminal::Expired);
        }
        Ok(())
    }

    fn issue_probe(&mut self, now: BootInstant) -> Result<(), Terminal> {
        if self.probe.is_none() && self.probe_at <= now {
            let mut bytes = [0; 8];
            OsRng
                .try_fill_bytes(&mut bytes)
                .map_err(|_| Terminal::Entropy)?;
            self.probe = Some(Probe {
                time: i64::from_ne_bytes(bytes) | i64::MIN,
                phase: Phase::Ready,
            });
        }
        Ok(())
    }

    fn record_echo(&mut self, time: i64) {
        if let Some(probe) = self.probe.as_mut() {
            if probe.time == time && probe.phase == Phase::Committed {
                probe.phase = Phase::Proven;
            }
        }
    }

    fn accept_echo(&mut self, now: BootInstant) -> Result<(), Terminal> {
        self.check_expiry(now)?;
        if self.probe.is_some_and(|probe| probe.phase == Phase::Proven) {
            #[cfg(test)]
            {
                self.proven_count += 1;
            }
            self.probe_at = add(now, PROBE_INTERVAL)?;
            self.expected_at = add(self.probe_at, RESPONSE_WINDOW)?;
            self.deadline = None;
            self.probe = None;
        }
        Ok(())
    }

    fn next_wake(&self) -> BootInstant {
        self.deadline.unwrap_or(if self.probe.is_none() {
            self.probe_at
        } else {
            self.expected_at
        })
    }
}

#[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
mod tests {
    use super::*;
    use crate::platform::transport_v1::{RouteNextHop, ScopedIp};

    fn after(now: BootInstant, seconds: u64) -> BootInstant {
        now.checked_add(Duration::from_secs(seconds)).unwrap()
    }

    #[test]
    fn late_boot_wake_expires_at_the_first_missed_response() {
        let start = BootInstant::now().unwrap();
        let mut progress = Progress::new(start).unwrap();
        let scheduled_miss = start.checked_add(RESPONSE_WINDOW).unwrap();
        let deadline = scheduled_miss.checked_add(GRACE).unwrap();

        assert!(matches!(progress.tick(deadline), Err(Terminal::Expired)));
    }

    #[test]
    fn generic_hints_leave_the_deadline_to_confirmed_disruptions() {
        let start = BootInstant::now().unwrap();
        let mut progress = Progress::new(start).unwrap();
        let mut pending = None;
        for second in [1, 8, 15, 22, 29, 36] {
            let now = after(start, second);
            progress.tick(now).unwrap();
            RouteCheck::observe(
                &mut pending,
                &mut progress,
                RouteNotice {
                    revision: second,
                    observed_at: Some(now),
                    ..Default::default()
                },
                now,
            )
            .unwrap();
            let time = -(second as i64);
            progress.probe = Some(Probe {
                time,
                phase: Phase::Committed,
            });
            progress.record_echo(time);
            progress.accept_echo(now).unwrap();
        }

        let relay = "127.0.0.1:21117".parse::<std::net::SocketAddr>().unwrap();
        let installed = RouteKey {
            relay,
            source: ScopedIp {
                ip: relay.ip(),
                scope: 0,
            },
            interface: 1,
            next_hop: RouteNextHop::Direct,
            table: None,
        };
        let observed = RouteKey {
            interface: 2,
            ..installed
        };
        RouteCheck::inspected(
            &mut pending,
            &mut progress,
            installed,
            observed,
            after(start, 40),
        )
        .unwrap();
        assert!(matches!(pending, Some(RouteCheck::Replace)));

        for (loss, seen) in [(39, 41), (55, 55)] {
            RouteCheck::observe(
                &mut pending,
                &mut progress,
                RouteNotice {
                    revision: seen,
                    observed_at: Some(after(start, loss)),
                    invalidated_at: Some(after(start, loss)),
                    ..Default::default()
                },
                after(start, seen),
            )
            .unwrap();
        }
        assert!(progress.tick(after(start, 68)).is_ok());
        assert!(matches!(
            progress.tick(after(start, 69)),
            Err(Terminal::Expired)
        ));
    }

    #[test]
    fn missing_route_observations_end_the_attachment() {
        let now = BootInstant::now().unwrap();
        let mut progress = Progress::new(now).unwrap();
        assert!(matches!(
            RouteCheck::observe(
                &mut None,
                &mut progress,
                RouteNotice {
                    gap_at: Some(now),
                    ..Default::default()
                },
                now,
            ),
            Err(Terminal::Route(RouteError::ObserverUnavailable))
        ));
    }

    #[test]
    fn recovery_requires_an_exact_echo_of_the_current_committed_challenge() {
        let start = BootInstant::now().unwrap();
        let disruption = after(start, 1);
        let deadline = disruption.checked_add(GRACE).unwrap();
        let mut progress = Progress::new(start).unwrap();
        progress.disrupt(disruption, disruption).unwrap();
        progress.probe = Some(Probe {
            time: -2,
            phase: Phase::Queued,
        });
        progress.record_echo(-2);
        progress.accept_echo(after(start, 2)).unwrap();

        progress.probe.as_mut().unwrap().phase = Phase::Committed;
        progress.record_echo(-1);
        progress.accept_echo(after(start, 3)).unwrap();
        assert!(matches!(
            progress.check_expiry(deadline),
            Err(Terminal::Expired)
        ));

        progress.record_echo(-2);
        progress.accept_echo(after(start, 4)).unwrap();
        assert!(progress.check_expiry(deadline).is_ok());
    }

    #[test]
    fn latest_peer_challenge_supersedes_earlier_echo_within_one_slot() {
        let control = |time| RecoveryControl {
            attachment: Attachment {
                fence: RecoveryFence {
                    round: 1,
                    policy_generation: 1,
                },
                leg: 7,
            },
            time,
            from_client: true,
        };
        let mut echo = EchoSlot::default();
        let first = control(-1);
        let second = control(-2);
        let third = control(-3);
        let fourth = control(-4);

        echo.receive(first);
        echo.receive(second);
        assert_eq!(echo.ready(), Some(second));

        echo.queued(second);
        assert!(echo.is_current(second));
        echo.receive(third);
        assert!(!echo.is_current(second));
        assert_eq!(echo.ready(), Some(third));

        echo.queued(third);
        echo.committed(third);
        echo.receive(first);
        echo.receive(fourth);
        assert_eq!(echo.ready(), None);

        echo.flushed(third);
        assert_eq!(echo.ready(), Some(fourth));
    }
}
