use super::{
    ch9329::{AbsolutePosition, Ch9329},
    config::Profile,
    input::{Geometry, Input, InputState},
    lease::{Enqueue, Lease},
    serial::RESPONSE_TIMEOUT,
    FRAME_KEY_FLAG,
};
use base::{
    config::keys,
    message_proto::{hardware_kvm_input, kvm_status, HardwareKvmInput, KvmStatus},
};
use hbb_common::{
    anyhow::Context, bail, log, rendezvous_proto::ControlPermissions, tokio::sync::watch,
    ResultType,
};
use std::{
    collections::HashMap,
    sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock},
    thread,
    time::{Duration, Instant},
};

pub(crate) const VERSION: u32 = 1;
const CHECK_INTERVAL: Duration = Duration::from_millis(250);
const SERIAL_CHECK_INTERVAL: Duration = Duration::from_secs(1);
const CAPTURE_LIVENESS: Duration = Duration::from_secs(2);
const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(3);
static OWNER: OnceLock<Result<Arc<Owner>, std::io::Error>> = OnceLock::new();

type Capture = kvm_status::Capture;
type InputStatus = kvm_status::Input;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Status {
    pub(super) capture: Capture,
    pub(super) geometry: Option<Geometry>,
    pub(super) input: InputStatus,
    pub(super) closed: bool,
}

impl Status {
    fn starting(input: InputStatus) -> Self {
        Self {
            capture: Capture::Starting,
            geometry: None,
            input,
            closed: false,
        }
    }

    pub fn is_starting(self) -> bool {
        self.capture == Capture::Starting
    }

    pub fn is_closed(self) -> bool {
        self.closed
    }

    pub fn frame_size(self) -> Option<(u32, u32)> {
        self.geometry
            .map(|geometry| (geometry.width, geometry.height))
    }

    pub fn protocol(self, target: &str) -> KvmStatus {
        KvmStatus {
            version: VERSION,
            target: target.to_owned(),
            capture: self.capture.into(),
            input: self.input.into(),
            ..Default::default()
        }
    }
}

#[derive(Clone)]
pub(crate) struct Target {
    pub(super) profile: Arc<Profile>,
}

impl Target {
    pub fn load() -> ResultType<Option<Self>> {
        Ok(Profile::load()?
            .filter(|profile| profile.enabled)
            .map(|profile| Self {
                profile: Arc::new(profile),
            }))
    }

    pub fn label(&self) -> &str {
        &self.profile.target
    }

    pub fn same_profile(&self, other: &Self) -> bool {
        self.profile == other.profile
    }

    pub fn consent(
        &self,
        request_input: bool,
        session: Option<&Session>,
    ) -> crate::ipc::HardwareKvmConsent {
        let status = session.map(|session| *session.status.borrow());
        crate::ipc::HardwareKvmConsent {
            target: self.profile.target.clone(),
            request_input,
            video_device: self.profile.video_device.to_string_lossy().into_owned(),
            serial_device: self.profile.serial_device.to_string_lossy().into_owned(),
            capture: status.map_or(0, |status| status.capture as i32),
            input: status.map_or(0, |status| status.input as i32),
        }
    }
}

pub(crate) struct Session {
    id: i32,
    generation: usize,
    owner: &'static Owner,
    status: watch::Receiver<Status>,
}

impl Session {
    pub fn attach(
        target: &Target,
        id: i32,
        request_input: bool,
        keyboard: bool,
        role: Option<ControlPermissions>,
    ) -> ResultType<Self> {
        let owner = Owner::get()?;
        let mut state = owner.state.lock().unwrap();
        if state.shutting_down {
            bail!("Hardware KVM is shutting down");
        }
        if state
            .profile
            .as_ref()
            .is_some_and(|profile| profile != &target.profile)
        {
            bail!("Hardware KVM profile changed during approval");
        }
        if state.sessions.contains_key(&id) {
            bail!("Hardware KVM session already attached");
        }
        if state.profile.is_none() {
            state.generation = state
                .generation
                .checked_add(1)
                .filter(|generation| *generation < FRAME_KEY_FLAG)
                .context("Hardware KVM generation range is exhausted")?;
            state.profile = Some(target.profile.clone());
            state.capture = Capture::Starting;
        }
        let input = if !request_input {
            InputStatus::ViewOnly
        } else if !keyboard {
            InputStatus::Denied
        } else if state.candidate.is_some() || state.lease.owner().is_some() {
            InputStatus::Busy
        } else {
            state.candidate = Some(id);
            InputStatus::Waiting
        };
        let (tx, status) = watch::channel(Status {
            capture: state.capture,
            geometry: state.geometry,
            ..Status::starting(input)
        });
        state.sessions.insert(id, Viewer { role, tx });
        owner.wake.notify_one();
        Ok(Self {
            id,
            generation: state.generation,
            owner,
            status,
        })
    }

    pub fn status(&mut self) -> Status {
        *self.status.borrow_and_update()
    }

    pub fn generation(&self) -> usize {
        self.generation
    }

    pub fn accepts_frames(&self) -> bool {
        let status = self.status.borrow();
        !status.closed && status.geometry.is_some()
    }

    pub async fn changed(&mut self) -> Status {
        if self.status.changed().await.is_err() {
            let mut status = self.status();
            status.closed = true;
            return status;
        }
        self.status()
    }

    pub fn revoke(&self) {
        let mut state = self.owner.state.lock().unwrap();
        if state.generation == self.generation {
            state.revoke(self.id, InputStatus::Denied);
            self.owner.wake.notify_one();
        }
    }

    pub fn input(&self, message: HardwareKvmInput) {
        let mut state = self.owner.state.lock().unwrap();
        if state.generation != self.generation || !state.lease.owns(self.id) {
            return;
        }
        let input = match message.union {
            Some(hardware_kvm_input::Union::Key(key)) => Some(Input::Key {
                usage: key.usage,
                down: key.down,
            }),
            Some(hardware_kvm_input::Union::Mouse(mouse)) => state
                .geometry
                .and_then(|geometry| Input::mouse(&mouse, geometry)),
            Some(hardware_kvm_input::Union::ReleaseAll(true)) => Some(Input::ReleaseAll),
            _ => None,
        };
        if let Some(input) = input {
            match state.lease.enqueue(self.id, input) {
                Enqueue::Overflow => {
                    state.releasing = Some(self.id);
                    state.set_input(self.id, InputStatus::Unavailable);
                }
                Enqueue::Accepted | Enqueue::Inactive => {}
            }
            self.owner.wake.notify_one();
        }
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        let mut state = self.owner.state.lock().unwrap();
        if state.generation != self.generation {
            return;
        }
        state.sessions.remove(&self.id);
        state.revoke(self.id, InputStatus::ViewOnly);
        if state.sessions.is_empty() {
            state.clear_target();
        }
        self.owner.wake.notify_one();
    }
}

pub(super) struct CaptureTicket {
    owner: &'static Owner,
    generation: usize,
    pub(super) profile: Arc<Profile>,
}

impl CaptureTicket {
    pub fn current(generation: usize) -> Option<Self> {
        let owner = Owner::get().ok()?;
        let state = owner.state.lock().unwrap();
        if state.generation != generation {
            return None;
        }
        Some(Self {
            owner,
            generation: state.generation,
            profile: state.profile.as_ref()?.clone(),
        })
    }

    pub fn frame(&self, geometry: Geometry) -> bool {
        let mut state = self.owner.state.lock().unwrap();
        if state.generation != self.generation || state.profile.is_none() {
            return false;
        }
        if state.geometry.is_some_and(|previous| previous != geometry) {
            state.close(Capture::Offline);
            self.owner.wake.notify_one();
            return false;
        }
        if state.last_frame.is_none() {
            state.geometry = Some(geometry);
            state.set_capture(Capture::Streaming);
            self.owner.wake.notify_one();
        }
        state.last_frame = Some(Instant::now());
        true
    }

    pub fn lost(&self) {
        let mut state = self.owner.state.lock().unwrap();
        if state.generation == self.generation && state.profile.is_some() {
            state.close(Capture::Offline);
            self.owner.wake.notify_one();
        }
    }
}

struct State {
    shutting_down: bool,
    profile: Option<Arc<Profile>>,
    generation: usize,
    sessions: HashMap<i32, Viewer>,
    geometry: Option<Geometry>,
    capture: Capture,
    last_frame: Option<Instant>,
    candidate: Option<i32>,
    lease: Lease,
    releasing: Option<i32>,
}

struct Viewer {
    role: Option<ControlPermissions>,
    tx: watch::Sender<Status>,
}

impl Default for State {
    fn default() -> Self {
        Self {
            shutting_down: false,
            profile: None,
            generation: 0,
            sessions: HashMap::new(),
            geometry: None,
            capture: Capture::Starting,
            last_frame: None,
            candidate: None,
            lease: Lease::default(),
            releasing: None,
        }
    }
}

impl State {
    fn set_capture(&mut self, capture: Capture) {
        self.capture = capture;
        for viewer in self.sessions.values() {
            viewer.tx.send_modify(|status| {
                status.capture = capture;
                status.geometry = self.geometry;
            });
        }
    }

    fn set_input(&self, id: i32, input: InputStatus) {
        if let Some(viewer) = self.sessions.get(&id) {
            viewer.tx.send_if_modified(|status| {
                let changed = status.input != input;
                status.input = input;
                changed
            });
        }
    }

    fn revoke(&mut self, id: i32, status: InputStatus) {
        if self.candidate == Some(id) {
            self.candidate = None;
            self.set_input(id, status);
        }
        if self.lease.revoke(id) {
            self.releasing = Some(id);
            self.set_input(id, status);
        }
    }

    fn close(&mut self, capture: Capture) {
        if let Some(id) = self.lease.owner() {
            self.revoke(id, InputStatus::ReleaseUnconfirmed);
        }
        self.candidate = None;
        for (_, viewer) in self.sessions.drain() {
            Self::notify_closed(viewer, capture);
        }
        self.clear_target();
    }

    fn close_viewer(&mut self, id: i32) {
        if let Some(viewer) = self.sessions.remove(&id) {
            self.revoke(id, InputStatus::Denied);
            Self::notify_closed(viewer, Capture::Offline);
            if self.sessions.is_empty() {
                self.clear_target();
            }
        }
    }

    fn notify_closed(viewer: Viewer, capture: Capture) {
        viewer.tx.send_modify(|status| {
            status.capture = capture;
            status.geometry = None;
            status.closed = true;
            if status.input == InputStatus::Waiting || status.input == InputStatus::Controlling {
                status.input = InputStatus::ReleaseUnconfirmed;
            }
        });
    }

    fn clear_target(&mut self) {
        self.profile = None;
        self.geometry = None;
        self.capture = Capture::Starting;
        self.last_frame = None;
    }
}

struct Owner {
    state: Mutex<State>,
    wake: Condvar,
}

impl Owner {
    fn get() -> ResultType<&'static Self> {
        match OWNER.get_or_init(|| {
            let owner = Arc::new(Self {
                state: Mutex::default(),
                wake: Condvar::new(),
            });
            let worker = owner.clone();
            thread::Builder::new()
                .name("hardware-kvm".into())
                .spawn(move || worker.run())?;
            Ok(owner)
        }) {
            Ok(owner) => Ok(owner),
            Err(error) => bail!("Could not start hardware KVM worker: {error}"),
        }
    }

    fn run(&self) {
        let mut worker = SerialWorker::default();
        let mut check_at = Instant::now();
        loop {
            let mut state = self.state.lock().unwrap();
            let now = Instant::now();
            if now >= check_at {
                check_at = now + CHECK_INTERVAL;
                let profile = state.profile.clone();
                let generation = state.generation;
                drop(state);
                if let Some(profile) = profile {
                    self.check_configuration(generation, &profile);
                }
                state = self.state.lock().unwrap();
            }
            if state.lease.needs_neutral() {
                if let Some(id) = state.releasing.take() {
                    drop(state);
                    let result = worker.release_with_recovery();
                    if result.is_err() {
                        worker.disconnect();
                    }
                    state = self.state.lock().unwrap();
                    if let Err(error) = result {
                        if !state.shutting_down {
                            log::warn!("Hardware KVM input release is unconfirmed: {error:#}");
                        }
                        state.set_input(id, InputStatus::ReleaseUnconfirmed);
                    }
                }
                // Preparation must probe and neutralize again before granting any lease.
                state.lease.confirm_neutral();
                self.wake.notify_all();
                continue;
            }
            if state.shutting_down {
                return;
            }
            if let Some(id) = state.lease.owner() {
                let generation = state.generation;
                if worker.serial_check_due() {
                    drop(state);
                    let status = worker.check_usb();
                    if let Some(status) = status {
                        let mut state = self.state.lock().unwrap();
                        if state.generation == generation {
                            state.revoke(id, status);
                        }
                    }
                    continue;
                }
                if let Some((id, input)) = state.lease.dequeue() {
                    drop(state);
                    let result = worker.input(input, || self.still_owned(generation, id));
                    if let Err(error) = result {
                        log::warn!("Hardware KVM serial input failed: {error:#}");
                        let mut state = self.state.lock().unwrap();
                        if state.generation == generation {
                            state.revoke(id, InputStatus::Unavailable);
                        }
                    }
                    continue;
                }
            }
            if state.geometry.is_some() && worker.may_open() {
                if let (Some(id), Some(profile)) = (state.candidate, state.profile.clone()) {
                    let generation = state.generation;
                    drop(state);
                    let status = worker.prepare(&profile);
                    state = self.state.lock().unwrap();
                    if state.generation == generation && state.candidate == Some(id) {
                        state.candidate = None;
                        if status == InputStatus::Controlling && !state.lease.grant(id) {
                            state.set_input(id, InputStatus::Busy);
                        } else {
                            state.set_input(id, status);
                        }
                    }
                    continue;
                }
            }

            if state.profile.is_none() {
                worker.close();
                drop(self.wake.wait(state).unwrap());
            } else {
                self.wait(state, check_at);
            }
        }
    }

    fn wait(&self, state: MutexGuard<'_, State>, until: Instant) {
        drop(
            self.wake
                .wait_timeout(state, until.saturating_duration_since(Instant::now()))
                .unwrap(),
        );
    }

    fn still_owned(&self, generation: usize, id: i32) -> bool {
        let state = self.state.lock().unwrap();
        state.generation == generation && state.lease.owns(id)
    }

    fn check_configuration(&self, generation: usize, profile: &Profile) {
        let unchanged = match Profile::load() {
            Ok(Some(current)) => &current == profile,
            Ok(None) => false,
            Err(error) => {
                log::warn!("Hardware KVM configuration is unavailable: {error:#}");
                false
            }
        };
        let denials = crate::managed_policy::Denials::current();
        let mut state = self.state.lock().unwrap();
        if state.generation != generation {
            return;
        }
        if !unchanged
            || denials.blocks_switch("camera")
            || state
                .last_frame
                .is_some_and(|last| last.elapsed() >= CAPTURE_LIVENESS)
        {
            state.close(Capture::Offline);
            return;
        }
        use crate::server::Connection;
        let camera_revoked: Vec<i32> = state
            .sessions
            .iter()
            .filter_map(|(&id, viewer)| {
                (!Connection::permission(keys::OPTION_ENABLE_CAMERA, &viewer.role)).then_some(id)
            })
            .collect();
        for id in camera_revoked {
            state.close_viewer(id);
        }
        if let Some(id) = state.candidate.or_else(|| state.lease.owner()) {
            let keyboard_allowed = state.sessions.get(&id).is_some_and(|viewer| {
                Connection::permission(keys::OPTION_ENABLE_KEYBOARD, &viewer.role)
            });
            if !keyboard_allowed || denials.blocks_switch("keyboard") {
                state.revoke(id, InputStatus::Denied);
            }
        }
    }
}

pub(crate) fn shutdown() {
    let Some(Ok(owner)) = OWNER.get() else {
        return;
    };
    let Ok(mut state) = owner.state.lock() else {
        return;
    };
    state.shutting_down = true;
    state.close(Capture::Offline);
    owner.wake.notify_all();
    let _result = owner
        .wake
        .wait_timeout_while(state, SHUTDOWN_TIMEOUT, |state| state.lease.needs_neutral());
}

#[derive(Default)]
struct SerialWorker {
    chip: Option<Ch9329>,
    profile: Option<Profile>,
    position: Option<AbsolutePosition>,
    input: InputState,
    serial_check_at: Option<Instant>,
    reopen_at: Option<Instant>,
}

impl SerialWorker {
    fn prepare(&mut self, profile: &Profile) -> InputStatus {
        match self.ready(profile) {
            Ok(true) => InputStatus::Controlling,
            Ok(false) => {
                self.close();
                InputStatus::TargetUsbNotEnumerated
            }
            Err(error) => {
                log::warn!("Hardware KVM serial is unavailable: {error:#}");
                self.disconnect();
                InputStatus::Unavailable
            }
        }
    }

    fn ready(&mut self, profile: &Profile) -> ResultType<bool> {
        if self.profile.as_ref() != Some(profile) {
            self.close();
            self.profile = Some(profile.clone());
            self.position = None;
        }
        if self.chip.is_none() {
            self.chip = Some(Ch9329::open(profile, self.position)?);
        }
        let chip = self.chip.as_mut().context("CH9329 port is closed")?;
        if !chip.prepare_for_control()? {
            return Ok(false);
        }
        self.input = InputState::default();
        self.serial_check_at = Some(Instant::now() + SERIAL_CHECK_INTERVAL);
        Ok(true)
    }

    fn may_open(&self) -> bool {
        self.reopen_at
            .map_or(true, |deadline| Instant::now() >= deadline)
    }

    fn serial_check_due(&self) -> bool {
        self.serial_check_at
            .is_some_and(|deadline| Instant::now() >= deadline)
    }

    fn check_usb(&mut self) -> Option<InputStatus> {
        self.serial_check_at = Some(Instant::now() + SERIAL_CHECK_INTERVAL);
        let Some(chip) = self.chip.as_mut() else {
            return Some(InputStatus::Unavailable);
        };
        match chip.info() {
            Ok(info) => (!info.usb_enumerated).then_some(InputStatus::TargetUsbNotEnumerated),
            Err(error) => {
                log::warn!("Hardware KVM serial status check failed: {error:#}");
                Some(InputStatus::Unavailable)
            }
        }
    }

    fn input(&mut self, input: Input, still_owned: impl Fn() -> bool) -> ResultType<()> {
        if still_owned() {
            let chip = self.chip.as_mut().context("CH9329 port is closed")?;
            self.input.send(input, chip, still_owned)?;
        }
        Ok(())
    }

    fn neutralize(&mut self) -> ResultType<()> {
        let chip = self.chip.as_mut().context("CH9329 port is closed")?;
        chip.neutralize()?;
        // The chip may acknowledge writes while its target USB port is disconnected.
        if !chip.info()?.usb_enumerated {
            bail!("CH9329 target USB is disconnected");
        }
        self.input = InputState::default();
        Ok(())
    }

    fn release_with_recovery(&mut self) -> ResultType<()> {
        let Err(error) = self.neutralize() else {
            return Ok(());
        };
        let profile = self
            .profile
            .clone()
            .context("No hardware KVM profile for input release")?;
        let identity = self
            .chip
            .as_ref()
            .context("CH9329 port is closed")?
            .identity()?;
        self.close();
        // Let an in-flight reply expire before reopening and flushing the same selected port.
        thread::sleep(RESPONSE_TIMEOUT);
        self.chip = Some(Ch9329::reopen_same(&profile, self.position, identity)?);
        self.ready(&profile)
            .with_context(|| format!("CH9329 release recovery after {error:#}"))?
            .then_some(())
            .context("CH9329 target USB is disconnected during input release recovery")
    }

    fn disconnect(&mut self) {
        self.close();
        self.reopen_at = Some(Instant::now() + RESPONSE_TIMEOUT);
    }

    fn close(&mut self) {
        if let Some(chip) = self.chip.take() {
            self.position = chip.absolute_position();
        }
    }
}
