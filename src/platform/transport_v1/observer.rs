#[cfg(target_os = "linux")]
use super::linux as backend;
#[cfg(target_os = "macos")]
use super::macos as backend;
#[cfg(target_os = "windows")]
use super::windows as backend;
use super::{
    BootInstant, Hint, IdentifiedRoute, RouteBinding, RouteCandidate, RouteError, RouteIdentity,
    RouteKey, RouteNotice, RoutePolicyDecision,
};
use hbb_common::tokio::sync::{oneshot, Notify};
use std::{
    collections::{BTreeMap, VecDeque},
    net::{SocketAddr, UdpSocket},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
};
#[cfg(any(target_os = "linux", target_os = "macos", target_os = "windows"))]
use std::{
    sync::{atomic::AtomicU64, mpsc},
    thread,
    time::Duration,
};

#[cfg(any(target_os = "linux", target_os = "macos"))]
use std::os::unix::net::UnixDatagram;

#[cfg(any(target_os = "linux", target_os = "macos"))]
type WakeEndpoint = UnixDatagram;
#[cfg(target_os = "windows")]
type WakeEndpoint = Arc<backend::WakeEvent>;

#[cfg(all(test, target_os = "macos"))]
#[path = "tests.rs"]
mod tests;

#[cfg(any(target_os = "linux", target_os = "macos", target_os = "windows"))]
static OBSERVER: Mutex<Option<Arc<Observer>>> = Mutex::new(None);
#[cfg(any(target_os = "linux", target_os = "macos", target_os = "windows"))]
static OBSERVER_EXITED: Notify = Notify::const_new();
#[cfg(any(target_os = "linux", target_os = "macos", target_os = "windows"))]
static NEXT_LEASE: AtomicU64 = AtomicU64::new(0);
#[cfg(any(target_os = "linux", target_os = "macos", target_os = "windows"))]
static QUERY_ACTIVE: AtomicBool = AtomicBool::new(false);

#[derive(Clone, Copy)]
pub(super) enum WorkerError {
    Unsupported,
    Unavailable,
    Clock,
    Alarm,
}

impl From<WorkerError> for RouteError {
    fn from(error: WorkerError) -> Self {
        match error {
            WorkerError::Unsupported => Self::Unsupported,
            WorkerError::Unavailable => Self::ObserverUnavailable,
            WorkerError::Clock => Self::Clock,
            WorkerError::Alarm => Self::Alarm,
        }
    }
}

struct Observer {
    state: Mutex<State>,
    #[cfg(any(target_os = "linux", target_os = "macos", target_os = "windows"))]
    wake: WakeEndpoint,
}

#[derive(Default)]
struct State {
    ready: Option<Result<(), WorkerError>>,
    stopping: bool,
    leases: BTreeMap<u64, LeaseState>,
    work: VecDeque<u64>,
}

struct LeaseState {
    relay: SocketAddr,
    signal: Arc<Notify>,
    policy: Option<(u64, RoutePolicyDecision)>,
    revision: u64,
    last_loss_revision: u64,
    notice: Option<RouteNotice>,
    alarm: Option<BootInstant>,
    installed: Option<(RouteBinding, IdentifiedRoute)>,
    selected: Option<(RouteBinding, IdentifiedRoute)>,
    selecting: bool,
    pending_work: Option<Work>,
    operation: Option<Arc<AtomicBool>>,
}

#[derive(Clone, Copy)]
pub(super) enum Query {
    Inspect(u16),
    Select,
}

struct Work {
    query: Query,
    policy_generation: u64,
    cancelled: Arc<AtomicBool>,
    reply: oneshot::Sender<Result<Outcome, RouteError>>,
}

#[cfg(any(target_os = "linux", target_os = "macos", target_os = "windows"))]
type WorkItem = (u64, SocketAddr, u64, Work);

#[cfg(any(target_os = "linux", target_os = "macos", target_os = "windows"))]
pub(super) type QueryResult = Result<(IdentifiedRoute, u16, Option<UdpSocket>), RouteError>;

enum Outcome {
    Inspected {
        key: RouteKey,
        revision: u64,
        policy_generation: u64,
    },
    Selected(RouteCandidate),
}

pub(crate) struct RouteLease {
    id: u64,
    observer: Arc<Observer>,
    signal: Arc<Notify>,
}

pub(crate) async fn subscribe(relay: SocketAddr) -> Result<RouteLease, RouteError> {
    #[cfg(any(target_os = "linux", target_os = "macos", target_os = "windows"))]
    {
        if !backend::supports_relay(relay) {
            return Err(RouteError::Unsupported);
        }
        #[cfg(target_os = "windows")]
        backend::require_system_compartment()?;
        loop {
            let exited = OBSERVER_EXITED.notified();
            let lease = {
                let mut registry = OBSERVER.lock().unwrap();
                if registry.is_none() {
                    *registry = Some(Observer::start()?);
                }
                registry
                    .as_ref()
                    .and_then(|observer| observer.add_lease(relay))
            };
            if let Some(lease) = lease {
                lease.wait_for_start().await?;
                return Ok(lease);
            }
            exited.await;
        }
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "windows")))]
    {
        let _ = relay;
        Err(RouteError::Unsupported)
    }
}

impl Observer {
    #[cfg(any(target_os = "linux", target_os = "macos", target_os = "windows"))]
    fn start() -> Result<Arc<Self>, RouteError> {
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        let (wake, listener) = {
            let (wake, listener) = UnixDatagram::pair().map_err(RouteError::Socket)?;
            wake.set_nonblocking(true).map_err(RouteError::Socket)?;
            listener.set_nonblocking(true).map_err(RouteError::Socket)?;
            (wake, listener)
        };
        #[cfg(target_os = "windows")]
        let (wake, listener) = {
            let wake = Arc::new(backend::WakeEvent::new()?);
            (wake.clone(), wake)
        };
        let observer = Arc::new(Self {
            state: Mutex::new(State::default()),
            wake,
        });

        // Joining here would tie teardown to the executor that first subscribed.
        let coordinator = observer.clone();
        thread::Builder::new()
            .name("route-observer-lifecycle".into())
            .spawn(move || {
                let owner = coordinator.clone();
                let outcome = thread::Builder::new()
                    .name("route-observer".into())
                    .spawn(move || owner.run(listener))
                    .map_err(|_| WorkerError::Unavailable)
                    .and_then(|worker| worker.join().map_err(|_| WorkerError::Unavailable))
                    .and_then(|outcome| outcome);
                if let Err(error) = outcome {
                    coordinator.fail(error);
                }
                let mut registry = OBSERVER.lock().unwrap();
                *registry = None;
                OBSERVER_EXITED.notify_waiters();
            })
            .map_err(RouteError::Socket)?;
        Ok(observer)
    }

    #[cfg(any(target_os = "linux", target_os = "macos", target_os = "windows"))]
    fn add_lease(self: &Arc<Self>, relay: SocketAddr) -> Option<RouteLease> {
        let mut state = self.state.lock().unwrap();
        if state.stopping || matches!(state.ready, Some(Err(_))) {
            return None;
        }
        let id = NEXT_LEASE.fetch_add(1, Ordering::Relaxed);
        let signal = Arc::new(Notify::new());
        state
            .leases
            .insert(id, LeaseState::new(relay, signal.clone()));
        Some(RouteLease {
            id,
            observer: self.clone(),
            signal,
        })
    }

    fn wake(&self) {
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        wake(&self.wake);
        #[cfg(target_os = "windows")]
        self.wake.signal();
    }

    #[cfg(any(target_os = "linux", target_os = "macos", target_os = "windows"))]
    fn fail(&self, error: WorkerError) {
        let mut state = self.state.lock().unwrap();
        state.ready = Some(Err(error));
        for lease in state.leases.values_mut() {
            lease.pending_work.take();
            lease.signal.notify_waiters();
        }
    }

    #[cfg(any(target_os = "linux", target_os = "macos", target_os = "windows"))]
    fn run(&self, wake: WakeEndpoint) -> Result<(), WorkerError> {
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        let mut native = backend::NativeObserver::start(
            wake,
            self.wake
                .try_clone()
                .map_err(|_| WorkerError::Unavailable)?,
        )?;
        #[cfg(target_os = "windows")]
        let mut native = backend::NativeObserver::start(wake)?;
        {
            let mut state = self.state.lock().unwrap();
            state.ready = Some(Ok(()));
            for lease in state.leases.values() {
                lease.signal.notify_waiters();
            }
        }

        loop {
            let more_hints = self.drain(&mut native)?;
            let Some((deadline, work)) = self.next_work()? else {
                return Ok(());
            };
            if let Some((id, relay, revision, work)) = work {
                let mut outcome = native.query(relay, work.query, &work.cancelled);
                let loss_at = if matches!(outcome, Err(RouteError::NoRoute)) {
                    Some(BootInstant::now().map_err(|_| WorkerError::Clock)?)
                } else {
                    None
                };
                if self.drain(&mut native)? && outcome.is_ok() {
                    outcome = Err(RouteError::Transient);
                }
                self.complete(id, revision, work, outcome, loss_at);
                continue;
            }
            if !more_hints {
                native.wait(deadline)?;
            }
        }
    }

    #[cfg(any(target_os = "linux", target_os = "macos", target_os = "windows"))]
    fn drain(&self, native: &mut backend::NativeObserver) -> Result<bool, WorkerError> {
        native.drain(|hint, at| {
            let mut state = self.state.lock().unwrap();
            for lease in state.leases.values_mut() {
                lease.observe(hint, at);
            }
        })
    }

    #[cfg(any(target_os = "linux", target_os = "macos", target_os = "windows"))]
    fn next_work(&self) -> Result<Option<(Option<BootInstant>, Option<WorkItem>)>, WorkerError> {
        let mut state = self.state.lock().unwrap();
        if state.stopping {
            return Ok(None);
        }
        let now = BootInstant::now().map_err(|_| WorkerError::Clock)?;
        let mut deadline = None;
        for lease in state.leases.values_mut() {
            if let Some(alarm) = lease.alarm {
                if alarm <= now {
                    lease.alarm = None;
                    lease.due(alarm);
                } else {
                    retain_earliest(&mut deadline, alarm);
                }
            }
        }
        while let Some(id) = state.work.pop_front() {
            let Some(lease) = state.leases.get_mut(&id) else {
                continue;
            };
            let Some(work) = lease.pending_work.take() else {
                continue;
            };
            let policy = lease.require_generation(work.policy_generation);
            if policy.is_err() || work.cancelled.load(Ordering::Acquire) {
                lease.selecting = false;
                lease.operation = None;
                let _ = work
                    .reply
                    .send(Err(policy.err().unwrap_or(RouteError::Stale)));
                continue;
            }
            return Ok(Some((
                deadline,
                Some((id, lease.relay, lease.revision, work)),
            )));
        }
        Ok(Some((deadline, None)))
    }

    #[cfg(any(target_os = "linux", target_os = "macos", target_os = "windows"))]
    fn complete(
        &self,
        id: u64,
        revision: u64,
        work: Work,
        result: QueryResult,
        loss_at: Option<BootInstant>,
    ) {
        let mut state = self.state.lock().unwrap();
        let Some(lease) = state.leases.get_mut(&id) else {
            return;
        };
        lease.operation = None;
        lease.selecting = false;
        let policy = lease.require_generation(work.policy_generation);
        let cancelled = work.cancelled.load(Ordering::Acquire);
        let relevant = policy.is_ok() && !cancelled;
        let outcome = policy.and_then(|()| {
            if cancelled || revision != lease.revision {
                return Err(RouteError::Stale);
            }
            result.map(|(route, local_port, socket)| match socket {
                Some(socket) => {
                    let binding = RouteBinding {
                        key: route.key,
                        local_port,
                        revision,
                        lease: id,
                        policy_generation: work.policy_generation,
                    };
                    lease.selected = Some((binding, route));
                    Outcome::Selected(RouteCandidate { socket, binding })
                }
                None => Outcome::Inspected {
                    key: route.key,
                    revision,
                    policy_generation: work.policy_generation,
                },
            })
        });
        if relevant {
            if let Some(at) = loss_at {
                lease.record(Some(at), Some(at), None);
            }
        }
        if work.reply.send(outcome).is_err() && matches!(work.query, Query::Select) {
            lease.selected = None;
        }
    }
}

impl RouteLease {
    #[cfg(any(target_os = "linux", target_os = "macos", target_os = "windows"))]
    async fn wait_for_start(&self) -> Result<(), RouteError> {
        loop {
            let wake = self.signal.notified();
            if let Some(ready) = self.observer.state.lock().unwrap().ready {
                return ready.map_err(Into::into);
            }
            wake.await;
        }
    }

    pub(crate) fn set_policy(
        &self,
        generation: u64,
        decision: RoutePolicyDecision,
    ) -> Result<(), RouteError> {
        self.with_lease(|lease| {
            match lease.policy {
                Some((current, _)) if generation < current => return Err(RouteError::Stale),
                Some((current, previous)) if generation == current => {
                    return if decision == previous {
                        Ok(())
                    } else {
                        Err(RouteError::Stale)
                    };
                }
                _ => {}
            }
            lease.policy = Some((generation, decision));
            lease.selected = None;
            if let Some(cancelled) = &lease.operation {
                cancelled.store(true, Ordering::Release);
            }
            lease.signal.notify_waiters();
            Ok(())
        })?;
        self.observer.wake();
        Ok(())
    }

    pub(crate) async fn changed(&self) -> Result<RouteNotice, RouteError> {
        loop {
            let wake = self.signal.notified();
            if let Some(notice) = self.with_lease(|lease| {
                lease.policy_generation()?;
                Ok(lease.notice.take())
            })? {
                return Ok(notice);
            }
            wake.await;
        }
    }

    pub(crate) async fn inspect(&self, local_port: u16) -> Result<RouteKey, RouteError> {
        if local_port == 0 {
            return Err(RouteError::Unsupported);
        }
        match self.query(None, Query::Inspect(local_port)).await? {
            Outcome::Inspected {
                key,
                revision,
                policy_generation,
            } => self.with_lease(|lease| {
                lease.require_generation(policy_generation)?;
                if lease.revision != revision {
                    return Err(RouteError::Stale);
                }
                Ok(key)
            }),
            Outcome::Selected(_) => Err(RouteError::ObserverUnavailable),
        }
    }

    pub(crate) async fn socket_for(&self, relay: SocketAddr) -> Result<RouteCandidate, RouteError> {
        match self.query(Some(relay), Query::Select).await? {
            Outcome::Selected(candidate) => {
                if let Err(error) = self.validate_candidate(&candidate) {
                    self.discard_candidate(candidate.binding);
                    return Err(error);
                }
                Ok(candidate)
            }
            Outcome::Inspected { .. } => Err(RouteError::ObserverUnavailable),
        }
    }

    pub(crate) fn validate_candidate(&self, candidate: &RouteCandidate) -> Result<(), RouteError> {
        self.with_lease(|lease| {
            lease.check_binding(self.id, candidate.binding)?;
            if lease.revision != candidate.binding.revision {
                return Err(RouteError::Stale);
            }
            Ok(())
        })
    }

    pub(crate) fn installed(&self, binding: RouteBinding) -> Result<(), RouteError> {
        self.with_lease(|lease| {
            lease.check_binding(self.id, binding)?;
            // A change can arrive during rebind. The new binding still owns its pending notice.
            lease.installed = lease.selected.take();
            Ok(())
        })
    }

    pub(crate) fn submit_candidate<T>(
        &self,
        binding: RouteBinding,
        submit: impl FnOnce() -> T,
    ) -> Result<T, RouteError> {
        self.with_lease(|lease| {
            lease.check_binding(self.id, binding)?;
            if lease.revision != binding.revision {
                return Err(RouteError::Stale);
            }
            Ok(submit())
        })
    }

    pub(crate) async fn inspect_installed(&self, binding: RouteBinding) -> Result<u64, RouteError> {
        match self
            .query(Some(binding.key.relay), Query::Inspect(binding.local_port))
            .await?
        {
            Outcome::Inspected {
                key,
                revision,
                policy_generation,
            } if key == binding.key && policy_generation == binding.policy_generation => {
                self.with_installed(binding, revision, || revision)
            }
            _ => Err(RouteError::Stale),
        }
    }

    pub(crate) fn with_installed<T>(
        &self,
        binding: RouteBinding,
        revision: u64,
        submit: impl FnOnce() -> T,
    ) -> Result<T, RouteError> {
        self.with_lease(|lease| {
            lease.check_installed(self.id, binding, Some(revision))?;
            Ok(submit())
        })
    }

    pub(crate) fn validate_handoff(&self, binding: RouteBinding) -> Result<(), RouteError> {
        self.with_lease(|lease| lease.check_installed(self.id, binding, None))
    }

    pub(crate) fn discard_candidate(&self, binding: RouteBinding) {
        let mut state = self.observer.state.lock().unwrap();
        if let Some(lease) = state.leases.get_mut(&self.id) {
            if lease.selected.as_ref().map(|(selected, _)| *selected) == Some(binding) {
                lease.selected = None;
            }
        }
    }

    pub(crate) fn arm(&self, when: BootInstant) -> Result<(), RouteError> {
        self.with_lease(|lease| {
            lease.policy_generation()?;
            lease.alarm = Some(when);
            Ok(())
        })?;
        self.observer.wake();
        Ok(())
    }

    fn with_lease<T>(
        &self,
        use_lease: impl FnOnce(&mut LeaseState) -> Result<T, RouteError>,
    ) -> Result<T, RouteError> {
        let mut state = self.observer.state.lock().unwrap();
        state.check_ready()?;
        use_lease(state.leases.get_mut(&self.id).ok_or(RouteError::Stale)?)
    }

    async fn query(&self, relay: Option<SocketAddr>, query: Query) -> Result<Outcome, RouteError> {
        let (reply, result) = oneshot::channel();
        let cancelled = Arc::new(AtomicBool::new(false));
        {
            let mut state = self.observer.state.lock().unwrap();
            state.check_ready()?;
            let lease = state.leases.get_mut(&self.id).ok_or(RouteError::Stale)?;
            let policy_generation = lease.policy_generation()?;
            if relay.is_some_and(|relay| relay != lease.relay) {
                return Err(RouteError::PolicyDenied);
            }
            if let Query::Inspect(port) = query {
                if lease
                    .installed
                    .is_some_and(|(binding, _)| binding.local_port != port)
                {
                    return Err(RouteError::Stale);
                }
            }
            if lease.operation.is_some() {
                return Err(RouteError::Busy);
            }
            lease.selecting = matches!(query, Query::Select);
            if lease.selecting {
                lease.selected = None;
            }
            lease.operation = Some(cancelled.clone());
            lease.pending_work = Some(Work {
                query,
                policy_generation,
                cancelled: cancelled.clone(),
                reply,
            });
            state.work.push_back(self.id);
        }
        self.observer.wake();
        let guard = CancelQuery(cancelled);
        let result = result.await;
        drop(guard);
        match result {
            Ok(outcome) => outcome,
            Err(_) => self.with_lease(|_| Err(RouteError::ObserverUnavailable)),
        }
    }
}

struct CancelQuery(Arc<AtomicBool>);

impl Drop for CancelQuery {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Release);
    }
}

impl Drop for RouteLease {
    fn drop(&mut self) {
        let mut state = self.observer.state.lock().unwrap();
        if let Some(lease) = state.leases.remove(&self.id) {
            if let Some(cancelled) = lease.operation {
                cancelled.store(true, Ordering::Release);
            }
            state.work.retain(|id| *id != self.id);
        }
        if state.leases.is_empty() {
            state.stopping = true;
        }
        drop(state);
        self.observer.wake();
    }
}

impl State {
    fn check_ready(&self) -> Result<(), RouteError> {
        self.ready
            .unwrap_or(Err(WorkerError::Unavailable))
            .map_err(Into::into)
    }
}

impl LeaseState {
    fn new(relay: SocketAddr, signal: Arc<Notify>) -> Self {
        Self {
            relay,
            signal,
            policy: None,
            revision: 0,
            last_loss_revision: 0,
            notice: None,
            alarm: None,
            installed: None,
            selected: None,
            selecting: false,
            pending_work: None,
            operation: None,
        }
    }

    fn policy_generation(&self) -> Result<u64, RouteError> {
        match self.policy {
            Some((generation, RoutePolicyDecision::System)) => Ok(generation),
            Some((_, RoutePolicyDecision::Unsupported)) => Err(RouteError::Unsupported),
            _ => Err(RouteError::PolicyDenied),
        }
    }

    fn require_generation(&self, generation: u64) -> Result<(), RouteError> {
        if self.policy_generation()? != generation {
            return Err(RouteError::Stale);
        }
        Ok(())
    }

    fn check_binding(&self, id: u64, binding: RouteBinding) -> Result<(), RouteError> {
        self.require_generation(binding.policy_generation)?;
        if binding.lease != id
            || self.selected.as_ref().map(|(selected, _)| *selected) != Some(binding)
        {
            return Err(RouteError::Stale);
        }
        Ok(())
    }

    fn check_installed(
        &self,
        id: u64,
        binding: RouteBinding,
        required_revision: Option<u64>,
    ) -> Result<(), RouteError> {
        self.require_generation(binding.policy_generation)?;
        if binding.lease != id
            || binding.local_port == 0
            || self.installed.as_ref().map(|(installed, _)| *installed) != Some(binding)
            || required_revision.is_some_and(|revision| self.revision != revision)
            || self.last_loss_revision > binding.revision
        {
            return Err(RouteError::Stale);
        }
        Ok(())
    }

    fn observe(&mut self, hint: Hint, at: BootInstant) {
        let installed = self.installed.as_ref().map(|(_, route)| route);
        let selected = self.selected.as_ref().map(|(_, route)| route);
        let matches_route = |removed: RouteIdentity| {
            installed.into_iter().chain(selected).any(|route| {
                #[cfg(target_os = "windows")]
                if removed.interface_luid != route.identity.interface_luid {
                    return false;
                }
                removed.interface == route.identity.interface
                    && removed.prefix == route.identity.prefix
                    && removed
                        .next_hop
                        .map_or(true, |hop| Some(hop) == route.identity.next_hop)
                    && removed
                        .table
                        .map_or(true, |table| Some(table) == route.identity.table)
            })
        };
        let (lookup, invalidated) = match hint {
            Hint::Lookup => (true, false),
            #[cfg(not(target_os = "windows"))]
            Hint::InterfaceDown(interface) => (
                true,
                self.selecting
                    || installed
                        .into_iter()
                        .chain(selected)
                        .any(|route| route.key.interface == interface),
            ),
            #[cfg(target_os = "windows")]
            Hint::InterfaceDown {
                interface,
                interface_luid,
                ipv4,
            } => (
                ipv4 == self.relay.is_ipv4(),
                self.selecting
                    || installed.into_iter().chain(selected).any(|route| {
                        route.key.interface == interface
                            && route.key.interface_luid == interface_luid
                    }),
            ),
            Hint::AddressRemoved {
                interface,
                #[cfg(target_os = "windows")]
                interface_luid,
                source,
            } => (
                source.ip.is_ipv4() == self.relay.is_ipv4(),
                (self.selecting && source.ip.is_ipv4() == self.relay.is_ipv4())
                    || installed.into_iter().chain(selected).any(|route| {
                        #[cfg(target_os = "windows")]
                        if route.key.interface_luid != interface_luid {
                            return false;
                        }
                        route.key.interface == interface && route.key.source == source
                    }),
            ),
            Hint::RouteChanged(prefix) => (prefix.covers(self.relay.ip()), false),
            Hint::RouteRemoved(removed) => {
                let covers = removed.prefix.covers(self.relay.ip());
                (covers, covers && (self.selecting || matches_route(removed)))
            }
            Hint::Gap => {
                self.record(Some(at), None, Some(at));
                return;
            }
        };
        if lookup {
            self.record(Some(at), invalidated.then_some(at), None);
        }
    }

    fn record(
        &mut self,
        observed: Option<BootInstant>,
        invalidated: Option<BootInstant>,
        gap: Option<BootInstant>,
    ) {
        self.revision += 1;
        if invalidated.is_some() || gap.is_some() {
            self.last_loss_revision = self.revision;
        }
        let wake = self.notice.is_none();
        let notice = self.notice.get_or_insert_with(RouteNotice::default);
        notice.revision = self.revision;
        for (slot, time) in [
            (&mut notice.observed_at, observed),
            (&mut notice.invalidated_at, invalidated),
            (&mut notice.gap_at, gap),
        ] {
            if let Some(time) = time {
                retain_earliest(slot, time);
            }
        }
        if wake {
            self.signal.notify_waiters();
        }
    }

    fn due(&mut self, when: BootInstant) {
        let wake = self.notice.is_none();
        let notice = self.notice.get_or_insert_with(RouteNotice::default);
        notice.revision = self.revision;
        retain_earliest(&mut notice.alarm, when);
        if wake {
            self.signal.notify_waiters();
        }
    }
}

fn retain_earliest(slot: &mut Option<BootInstant>, time: BootInstant) {
    *slot = Some(slot.map_or(time, |previous| previous.min(time)));
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(super) fn wake(socket: &UnixDatagram) {
    use std::io::ErrorKind;

    if socket
        .send(&[1])
        .is_err_and(|error| error.kind() == ErrorKind::Interrupted)
    {
        let _ = socket.send(&[1]);
    }
}

#[cfg(any(target_os = "linux", target_os = "macos", target_os = "windows"))]
pub(super) fn bounded_query<T: Send + 'static>(
    cancelled: &Arc<AtomicBool>,
    lookup: impl FnOnce(BootInstant, &AtomicBool) -> Result<T, RouteError> + Send + 'static,
) -> Result<T, RouteError> {
    const QUERY_TIMEOUT: Duration = Duration::from_millis(50);
    const CANCEL_CHECK: Duration = Duration::from_millis(5);

    let deadline = BootInstant::now()?
        .checked_add(QUERY_TIMEOUT)
        .ok_or(RouteError::Clock)?;
    check_query_live(deadline, cancelled)?;
    if QUERY_ACTIVE.swap(true, Ordering::AcqRel) {
        return Err(RouteError::Transient);
    }

    // A routing syscall can block inside the kernel even on a nonblocking
    // descriptor. One process-wide permit bounds the work across lease teardown.
    struct Permit;
    impl Drop for Permit {
        fn drop(&mut self) {
            QUERY_ACTIVE.store(false, Ordering::Release);
        }
    }
    let permit = Permit;
    let (reply, result) = mpsc::sync_channel(1);
    let cancellation = cancelled.clone();
    thread::Builder::new()
        .name("route-query".into())
        .spawn(move || {
            let outcome = lookup(deadline, &cancellation);
            drop(permit);
            let _ = reply.send(outcome);
        })
        .map_err(RouteError::Socket)?;

    loop {
        check_query_live(deadline, cancelled)?;
        let remaining = deadline.saturating_duration_since(BootInstant::now()?);
        match result.recv_timeout(remaining.min(CANCEL_CHECK)) {
            Ok(outcome) => {
                check_query_live(deadline, cancelled)?;
                return outcome;
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                return Err(RouteError::ObserverUnavailable);
            }
        }
    }
}

#[cfg(any(target_os = "linux", target_os = "macos", target_os = "windows"))]
pub(super) fn check_query_live(
    deadline: BootInstant,
    cancelled: &AtomicBool,
) -> Result<(), RouteError> {
    if cancelled.load(Ordering::Acquire) {
        return Err(RouteError::Stale);
    }
    if BootInstant::now()? >= deadline {
        return Err(RouteError::Transient);
    }
    Ok(())
}
