use super::{
    authority::AuthorityCheck,
    desktop_ingress::{
        self, DesktopPhase, DesktopRecord, DesktopRole, MAX_CONTROL_PLAINTEXT,
        MAX_DESKTOP_PLAINTEXT, MAX_DISPLAYS,
    },
    recovery::{queue_controls, FileStop, Recovery, RecoveryControl, Terminal},
    session::{Commit, RecordBudget, RecordClass, RecordPermit, ReserveError, SessionWriter},
    vp8::{reserve_source, DisplayStaging, MediaError, MediaRecord, SourceWorkspace},
};
use base::message_proto::{CaptureDisplays, Message, Misc, TestDelay};
use hbb_common::{
    anyhow::{anyhow, ensure},
    bytes::BytesMut,
    protobuf::Message as _,
    sodiumoxide::crypto::secretbox::MACBYTES,
    thiserror,
    tokio::{
        self,
        sync::{Notify, OwnedSemaphorePermit, Semaphore},
    },
    transport_v1::quic::LegControl,
    ResultType, Stream,
};
use std::{
    collections::VecDeque,
    mem::{self, size_of},
    sync::{Arc, Mutex, OnceLock},
};

const PROCESS_DISPLAY_SLOTS: usize = 32;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct DisplayEpoch {
    pub(crate) display: i32,
    pub(crate) generation: u64,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum FetchPolicy {
    OnFlush,
    PeerAck,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum DesktopReceipt {
    LoginSuccess,
    Reliable,
    Video {
        epoch: DisplayEpoch,
        sequence: u64,
        fetched: FetchPolicy,
    },
    Qos,
    Recovery(RecoveryControl),
}

pub(crate) enum DesktopEvent {
    Inbound(Message),
    Video {
        epoch: DisplayEpoch,
        record: MediaRecord,
    },
    Flushed(DesktopReceipt),
    Wake,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, thiserror::Error)]
pub(crate) enum DesktopError {
    #[error(transparent)]
    Credit(#[from] ReserveError),
    #[error(transparent)]
    Media(#[from] MediaError),
    #[error("QUIC desktop record is outside the selected envelope")]
    OutsideEnvelope,
    #[error("QUIC desktop display subscription changed")]
    InactiveDisplay,
    #[error("QUIC desktop session is closed")]
    Closed,
}

#[derive(Clone)]
pub(crate) struct DesktopEgress(Arc<Egress>);

struct Egress {
    role: DesktopRole,
    budget: RecordBudget,
    authority: AuthorityCheck,
    leg: LegControl,
    stop: FileStop,
    state: Mutex<Staging>,
    wake: Notify,
}

#[derive(Default)]
struct Staging {
    last_ticket: u64,
    active: bool,
    login_queued: bool,
    reliable: VecDeque<Reliable>,
    displays: Vec<Display>,
    qos: Qos,
}

struct Reliable {
    ticket: u64,
    permit: RecordPermit,
    bytes: Vec<u8>,
    fence: Fence,
}

struct Display {
    epoch: DisplayEpoch,
    fetched: FetchPolicy,
    mailbox: DisplayStaging,
    credits: VecDeque<VideoCredit>,
    process_slot: OwnedSemaphorePermit,
    _source: Option<Arc<SourceWorkspace>>,
}

fn process_display_slots() -> &'static Arc<Semaphore> {
    static DISPLAY_SLOTS: OnceLock<Arc<Semaphore>> = OnceLock::new();
    DISPLAY_SLOTS.get_or_init(|| Arc::new(Semaphore::new(PROCESS_DISPLAY_SLOTS)))
}

fn reserve_display_slot() -> Result<OwnedSemaphorePermit, DesktopError> {
    Arc::clone(process_display_slots())
        .try_acquire_owned()
        .map_err(|_| ReserveError::Full.into())
}

fn reserve_display_source(
    role: DesktopRole,
    display: i32,
) -> Result<Option<Arc<SourceWorkspace>>, MediaError> {
    (role == DesktopRole::Host)
        .then(|| reserve_source(display))
        .transpose()
}

impl Display {
    fn new(
        epoch: DisplayEpoch,
        fetched: FetchPolicy,
        process_slot: OwnedSemaphorePermit,
        source: Option<Arc<SourceWorkspace>>,
    ) -> Self {
        Self {
            epoch,
            fetched,
            mailbox: DisplayStaging::new(epoch.display),
            credits: VecDeque::new(),
            process_slot,
            _source: source,
        }
    }

    fn stage(
        &mut self,
        sequence: u64,
        ticket: u64,
        record: &MediaRecord,
        permit: RecordPermit,
    ) -> Result<(), MediaError> {
        self.mailbox.offer(sequence, record)?;
        if self
            .mailbox
            .front()
            .is_some_and(|front| front.0 == sequence)
        {
            self.credits.clear();
        }
        self.credits.push_back(VideoCredit {
            sequence,
            ticket,
            permit,
        });
        Ok(())
    }
}

struct VideoCredit {
    sequence: u64,
    ticket: u64,
    permit: RecordPermit,
}

enum Work {
    Bytes(Vec<u8>),
    Message(Arc<Message>),
}

impl Work {
    fn encode(self) -> ResultType<Vec<u8>> {
        match self {
            Self::Bytes(bytes) => Ok(bytes),
            Self::Message(message) => Ok(message.write_to_bytes()?),
        }
    }
}

#[derive(Clone, Copy)]
struct Fence {
    receipt: DesktopReceipt,
    qos: Option<QosSide>,
}

impl Fence {
    fn new(receipt: DesktopReceipt) -> Self {
        Self { receipt, qos: None }
    }

    fn recovery(&self) -> Option<RecoveryControl> {
        match self.receipt {
            DesktopReceipt::Recovery(control) => Some(control),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Eq, PartialEq)]
struct DelayKey(i64, u32, u32);

impl From<&TestDelay> for DelayKey {
    fn from(delay: &TestDelay) -> Self {
        Self(delay.time, delay.last_delay, delay.target_bitrate)
    }
}

#[derive(Clone, Copy)]
enum QosSide {
    Request,
    Reply,
}

#[derive(Default)]
struct Qos {
    request: Option<(DelayKey, bool)>,
    reply: Option<(DelayKey, bool)>,
}

impl Qos {
    fn enqueue(&mut self, local: DesktopRole, delay: &TestDelay) -> Result<QosSide, DesktopError> {
        let key = delay.into();
        if delay.from_client == local.from_client() {
            if self.request.is_some() {
                return Err(ReserveError::Full.into());
            }
            self.request = Some((key, false));
            return Ok(QosSide::Request);
        }
        if self.reply != Some((key, false)) {
            return Err(DesktopError::OutsideEnvelope);
        }
        self.reply = Some((key, true));
        Ok(QosSide::Reply)
    }

    fn received(&mut self, local: DesktopRole, delay: &TestDelay) -> bool {
        let key = delay.into();
        if delay.from_client == local.from_client() {
            if self.request != Some((key, true)) {
                return false;
            }
            self.request = None;
        } else {
            if self.reply.is_some() {
                return false;
            }
            self.reply = Some((key, false));
        }
        true
    }
}

impl Staging {
    fn next_ticket(&mut self) -> Result<u64, DesktopError> {
        self.last_ticket = self
            .last_ticket
            .checked_add(1)
            .ok_or(DesktopError::Closed)?;
        Ok(self.last_ticket)
    }

    fn capture_set(
        &mut self,
        role: DesktopRole,
        set: &[i32],
        fetched: FetchPolicy,
        confirmation: Option<(RecordPermit, Vec<u8>)>,
    ) -> Result<(), DesktopError> {
        if set.len() > MAX_DISPLAYS
            || set
                .iter()
                .any(|display| !(0..MAX_DISPLAYS as i32).contains(display))
            || set.windows(2).any(|pair| pair[0] >= pair[1])
        {
            return Err(DesktopError::OutsideEnvelope);
        }
        let mut ticket = self.last_ticket;
        let confirmation = confirmation
            .map(|(permit, bytes)| {
                ticket = ticket.checked_add(1).ok_or(DesktopError::Closed)?;
                Ok::<_, DesktopError>(Reliable {
                    ticket,
                    permit,
                    bytes,
                    fence: Fence::new(DesktopReceipt::Reliable),
                })
            })
            .transpose()?;
        let mut added = Vec::new();
        for &display in set {
            if self
                .displays
                .iter()
                .any(|active| active.epoch.display == display)
            {
                continue;
            }
            ticket = ticket.checked_add(1).ok_or(DesktopError::Closed)?;
            added.push((
                DisplayEpoch {
                    display,
                    generation: ticket,
                },
                reserve_display_source(role, display)?,
            ));
        }
        let departing = self
            .displays
            .iter()
            .filter(|active| !set.contains(&active.epoch.display))
            .count();
        let mut slots = (0..added.len().saturating_sub(departing))
            .map(|_| reserve_display_slot())
            .collect::<Result<Vec<_>, _>>()?;

        // No fallible operation remains. Reuse departing staging credit even
        // when every process display slot is occupied.
        if departing > 0 || !added.is_empty() {
            for active in mem::take(&mut self.displays) {
                if set.contains(&active.epoch.display) {
                    self.displays.push(active);
                } else {
                    slots.push(active.process_slot);
                }
            }
            for ((epoch, source), slot) in added.into_iter().zip(slots) {
                self.displays
                    .push(Display::new(epoch, fetched, slot, source));
            }
        }
        self.last_ticket = ticket;
        self.reliable.extend(confirmation);
        Ok(())
    }

    fn take_next(&mut self) -> ResultType<Option<(RecordPermit, Work, Fence)>> {
        let reliable_ticket = self.reliable.front().map(|record| record.ticket);
        let video = self
            .displays
            .iter_mut()
            .filter_map(|display| Some((display.credits.front()?.ticket, display)))
            .min_by_key(|(ticket, _)| *ticket);
        if let Some((ticket, display)) = video {
            if reliable_ticket.map_or(true, |reliable| ticket < reliable) {
                let frame = display
                    .mailbox
                    .take_front()
                    .zip(display.credits.pop_front())
                    .ok_or_else(|| anyhow!("Desktop display is missing its staged record"))?;
                let ((sequence, record), credit) = frame;
                ensure!(
                    sequence == credit.sequence,
                    "Desktop display staging is out of order"
                );
                return Ok(Some((
                    credit.permit,
                    Work::Message(record.into_message()),
                    Fence::new(DesktopReceipt::Video {
                        epoch: display.epoch,
                        sequence,
                        fetched: display.fetched,
                    }),
                )));
            }
        }
        Ok(self
            .reliable
            .pop_front()
            .map(|record| (record.permit, Work::Bytes(record.bytes), record.fence)))
    }
}

impl DesktopEgress {
    pub(crate) fn new(
        stream: &Stream,
        role: DesktopRole,
        authority: AuthorityCheck,
        stop: FileStop,
    ) -> ResultType<Self> {
        let budget = RecordBudget::for_files(stream, true)?;
        let leg = stream
            .quic_control()
            .ok_or_else(|| anyhow!("Missing desktop recovery leg"))?
            .clone();
        Ok(Self(Arc::new(Egress {
            role,
            budget,
            authority,
            leg,
            stop,
            state: Mutex::new(Staging::default()),
            wake: Notify::new(),
        })))
    }

    pub(crate) fn budget(&self) -> RecordBudget {
        self.0.budget.clone()
    }

    pub(crate) fn authority(&self) -> AuthorityCheck {
        self.0.authority.clone()
    }

    pub(crate) fn permits_qos_request(&self) -> bool {
        let state = self.0.state.lock().unwrap();
        state.active && state.qos.request.is_none() && self.0.budget.check_open().is_ok()
    }

    pub(crate) fn check_current(&self) -> ResultType<()> {
        if self.0.authority.current().is_none() {
            return Err(Terminal::Revoked.into());
        }
        self.0.budget.check_open()?;
        Ok(())
    }

    pub(crate) fn try_reserve(
        &self,
        retained_bytes: usize,
        plaintext_bound: usize,
    ) -> Result<RecordPermit, DesktopError> {
        self.reserve(RecordClass::Ordinary, retained_bytes, plaintext_bound)
    }

    pub(crate) fn try_reserve_control(
        &self,
        retained_bytes: usize,
        plaintext_bound: usize,
    ) -> Result<RecordPermit, DesktopError> {
        if plaintext_bound > MAX_CONTROL_PLAINTEXT {
            return Err(ReserveError::TooLarge.into());
        }
        self.reserve(RecordClass::Control, retained_bytes, plaintext_bound)
    }

    fn reserve(
        &self,
        class: RecordClass,
        retained_bytes: usize,
        plaintext_bound: usize,
    ) -> Result<RecordPermit, DesktopError> {
        if plaintext_bound > MAX_DESKTOP_PLAINTEXT {
            return Err(ReserveError::TooLarge.into());
        }
        let charged = retained_bytes
            .max(plaintext_bound)
            .checked_add(size_of::<Reliable>())
            .ok_or(ReserveError::TooLarge)?;
        Ok(self.0.budget.try_reserve(class, charged, plaintext_bound)?)
    }

    pub(crate) fn try_reliable(
        &self,
        permit: RecordPermit,
        message: impl Into<Arc<Message>>,
        mut receipt: DesktopReceipt,
    ) -> Result<(), DesktopError> {
        if !matches!(
            receipt,
            DesktopReceipt::LoginSuccess | DesktopReceipt::Reliable | DesktopReceipt::Qos
        ) {
            return Err(DesktopError::OutsideEnvelope);
        }
        let message = message.into();
        let len = usize::try_from(message.compute_size()).map_err(|_| ReserveError::TooLarge)?;
        let limit = if message.has_cursor_data() {
            MAX_DESKTOP_PLAINTEXT
        } else {
            MAX_CONTROL_PLAINTEXT
        };
        if len > limit {
            return Err(ReserveError::TooLarge.into());
        }
        let phase = if receipt == DesktopReceipt::LoginSuccess {
            DesktopPhase::Login
        } else {
            DesktopPhase::Active
        };
        self.0.budget.check_application_permit(&permit, len, len)?;
        let bytes = message
            .write_to_bytes()
            .map_err(|_| DesktopError::OutsideEnvelope)?;
        self.0
            .budget
            .check_application_permit(&permit, bytes.capacity(), bytes.len())?;
        let kind = desktop_ingress::preflight(self.0.role.peer(), phase, &bytes)
            .map_err(|_| DesktopError::OutsideEnvelope)?;

        let mut state = self.0.state.lock().unwrap();
        self.0.budget.check_open()?;
        let ticket = state.next_ticket()?;
        let qos = match (kind, receipt) {
            (DesktopRecord::LoginSuccess, DesktopReceipt::LoginSuccess)
                if self.0.role == DesktopRole::Host && !state.active && !state.login_queued =>
            {
                state.login_queued = true;
                None
            }
            (DesktopRecord::Application, DesktopReceipt::Reliable) if state.active => None,
            (DesktopRecord::Delay, DesktopReceipt::Reliable | DesktopReceipt::Qos)
                if state.active && message.test_delay().time >= 0 =>
            {
                receipt = DesktopReceipt::Qos;
                Some(state.qos.enqueue(self.0.role, message.test_delay())?)
            }
            _ => return Err(DesktopError::OutsideEnvelope),
        };
        state.reliable.push_back(Reliable {
            ticket,
            permit,
            bytes,
            fence: Fence { receipt, qos },
        });
        self.0.wake.notify_one();
        Ok(())
    }

    pub(crate) fn admit_display(
        &self,
        display: i32,
        fetched: FetchPolicy,
    ) -> Result<DisplayEpoch, DesktopError> {
        if !(0..MAX_DISPLAYS as i32).contains(&display) {
            return Err(DesktopError::OutsideEnvelope);
        }
        let mut state = self.0.state.lock().unwrap();
        self.0.budget.check_open()?;
        if state.displays.len() == MAX_DISPLAYS
            || state
                .displays
                .iter()
                .any(|slot| slot.epoch.display == display)
        {
            return Err(DesktopError::InactiveDisplay);
        }
        let slot = reserve_display_slot()?;
        let source = reserve_display_source(self.0.role, display)?;
        let epoch = DisplayEpoch {
            display,
            generation: state.next_ticket()?,
        };
        state
            .displays
            .push(Display::new(epoch, fetched, slot, source));
        Ok(epoch)
    }

    /// The host calls this within its subscription transaction, before taking the
    /// individual service locks to publish its subscription changes.
    pub(crate) fn try_capture_set(
        &self,
        permit: RecordPermit,
        set: &[i32],
        fetched: FetchPolicy,
    ) -> Result<(), DesktopError> {
        if self.0.role != DesktopRole::Host || set.len() > MAX_DISPLAYS || !permit.is_ordinary() {
            return Err(DesktopError::OutsideEnvelope);
        }
        let mut misc = Misc::new();
        misc.set_capture_displays(CaptureDisplays {
            set: set.to_vec(),
            ..Default::default()
        });
        let mut message = Message::new();
        message.set_misc(misc);
        let len = usize::try_from(message.compute_size()).map_err(|_| ReserveError::TooLarge)?;
        self.0.budget.check_application_permit(&permit, len, len)?;
        let bytes = message
            .write_to_bytes()
            .map_err(|_| DesktopError::OutsideEnvelope)?;
        self.0
            .budget
            .check_application_permit(&permit, bytes.capacity(), bytes.len())?;
        if !matches!(
            desktop_ingress::preflight(DesktopRole::Viewer, DesktopPhase::Active, &bytes),
            Ok(DesktopRecord::CaptureSet)
        ) {
            return Err(DesktopError::OutsideEnvelope);
        }
        let mut state = self.0.state.lock().unwrap();
        self.0.budget.check_open()?;
        if !state.active {
            return Err(DesktopError::Closed);
        }
        state.capture_set(self.0.role, set, fetched, Some((permit, bytes)))?;
        self.0.wake.notify_one();
        Ok(())
    }

    pub(crate) fn apply_capture_set(
        &self,
        set: &[i32],
        fetched: FetchPolicy,
    ) -> Result<(), DesktopError> {
        if self.0.role != DesktopRole::Viewer {
            return Err(DesktopError::OutsideEnvelope);
        }
        let mut state = self.0.state.lock().unwrap();
        self.0.budget.check_open()?;
        state.capture_set(self.0.role, set, fetched, None)
    }

    pub(crate) fn current_display(&self, display: i32) -> Option<DisplayEpoch> {
        self.0
            .state
            .lock()
            .unwrap()
            .displays
            .iter()
            .find(|slot| slot.epoch.display == display)
            .map(|slot| slot.epoch)
    }

    pub(crate) fn display_current(&self, epoch: DisplayEpoch) -> bool {
        self.current_display(epoch.display) == Some(epoch)
    }

    pub(crate) fn with_current_display<T>(
        &self,
        epoch: DisplayEpoch,
        submit: impl FnOnce() -> T,
    ) -> Option<T> {
        self.0
            .authority
            .with_current(|_| {
                let state = self.0.state.lock().unwrap();
                (state.active
                    && self.0.budget.check_open().is_ok()
                    && state.displays.iter().any(|display| display.epoch == epoch))
                .then(submit)
            })
            .flatten()
    }

    pub(crate) fn retire_if_display_current(&self, epoch: DisplayEpoch) -> bool {
        {
            let state = self.0.state.lock().unwrap();
            if !state.displays.iter().any(|active| active.epoch == epoch) {
                return false;
            }
            // Keep replacement fenced between the decision and closing the leg.
            self.0.leg.close();
        }
        self.retire();
        true
    }

    pub(crate) fn try_video(
        &self,
        epoch: DisplayEpoch,
        sequence: u64,
        record: &MediaRecord,
    ) -> Result<(), DesktopError> {
        if self.0.role != DesktopRole::Host {
            return Err(DesktopError::OutsideEnvelope);
        }
        let mut state = self.0.state.lock().unwrap();
        if !state.active {
            return Err(DesktopError::Closed);
        }
        let ticket = state.next_ticket()?;
        let display = state
            .displays
            .iter_mut()
            .find(|display| display.epoch == epoch)
            .ok_or(DesktopError::InactiveDisplay)?;
        let permit = self.try_reserve(record.charged_bytes(), record.plaintext_bytes())?;
        display.stage(sequence, ticket, record, permit)?;
        self.0.wake.notify_one();
        Ok(())
    }

    pub(crate) fn retire(&self) {
        self.0.stop.retire();
        self.0.leg.close();
        let mut state = self.0.state.lock().unwrap();
        state.active = false;
        state.reliable.clear();
        state.displays.clear();
        self.0.wake.notify_one();
    }

    pub(super) async fn closed(&self) {
        self.0.leg.closed().await;
    }
}

pub(crate) struct DesktopIo {
    egress: DesktopEgress,
    writer: SessionWriter<Work, Fence>,
    recovery: Recovery,
    login_flushed: bool,
    early_record_seen: bool,
    deferred_inbound: Option<BytesMut>,
    armed: bool,
}

impl DesktopIo {
    /// The caller has already matched and authorized the original leg. Starting the
    /// writer does not inspect authority or route state. Run it outside the
    /// installed-route guard and publish producers after the login barrier.
    pub(crate) fn start(
        stream: &mut Stream,
        egress: DesktopEgress,
        recovery: Recovery,
    ) -> ResultType<Self> {
        ensure!(
            recovery.matches_attachment(stream, &egress.0.authority, egress.0.role.from_client()),
            "Mismatched desktop recovery attachment"
        );
        egress.0.budget.check_stream(stream)?;
        stream.set_max_packet_length(MAX_DESKTOP_PLAINTEXT + MACBYTES);
        let (writer, worker) = SessionWriter::start_with_budget(stream, egress.budget())?;
        let login_flushed = egress.0.role == DesktopRole::Viewer;
        tokio::spawn(worker.run());
        Ok(Self {
            egress,
            writer,
            recovery,
            login_flushed,
            early_record_seen: false,
            deferred_inbound: None,
            armed: false,
        })
    }

    pub(crate) fn egress(&self) -> &DesktopEgress {
        &self.egress
    }

    pub(crate) fn in_flight_receipt(&self) -> Option<DesktopReceipt> {
        self.writer.in_flight_fence().map(|fence| fence.receipt)
    }

    pub(crate) fn check_current(&self) -> ResultType<()> {
        self.egress.check_current()
    }

    #[cfg(test)]
    pub(crate) fn is_disrupted(&self) -> bool {
        self.recovery.is_disrupted()
    }

    #[cfg(test)]
    pub(crate) fn proven_count(&self) -> u64 {
        self.recovery.proven_count()
    }

    /// Run outside the installed-route and authority locks.
    pub(crate) fn arm(&mut self) -> ResultType<()> {
        ensure!(
            self.login_flushed && !self.armed,
            "Desktop login barrier has not flushed"
        );
        self.check_current()?;
        self.recovery.arm()?;
        self.egress.0.state.lock().unwrap().active = true;
        self.armed = true;
        Ok(())
    }

    pub(crate) fn stop(&mut self, terminal: Terminal) {
        self.recovery.stop(terminal);
        self.writer.close();
        self.deferred_inbound = None;
        self.egress.retire();
    }

    fn drive(&mut self) -> ResultType<()> {
        self.recovery.drive()?;
        self.check_current()
    }

    /// Run outside the installed-route and authority locks. Keep epoch retirement
    /// serialized with the encrypted handoff using authority then staging lock order.
    pub(crate) fn advance(&mut self, stream: &mut Stream) -> ResultType<()> {
        let result = self.advance_current(stream);
        if result.is_err() {
            self.stop(Terminal::StreamClosed);
        }
        result
    }

    fn advance_current(&mut self, stream: &mut Stream) -> ResultType<()> {
        self.drive()?;
        self.egress.0.budget.check_stream(stream)?;
        if self.writer.in_flight_fence().is_some() {
            return Ok(());
        }
        queue_controls(
            &mut self.recovery,
            &mut self.writer,
            Fence::recovery,
            |control, message| {
                (
                    Work::Message(Arc::new(message)),
                    Fence::new(DesktopReceipt::Recovery(control)),
                )
            },
        )?;
        let control = self.writer.commit_next_fenced(
            stream,
            Some(&self.egress.0.authority),
            |fence| {
                fence
                    .recovery()
                    .is_some_and(|control| self.recovery.control_current(control))
            },
            Work::encode,
        )?;
        if control == Commit::Started {
            if let Some(control) = self.writer.in_flight_fence().and_then(Fence::recovery) {
                self.recovery.control_committed(control);
            }
            return Ok(());
        }

        self.egress
            .0
            .authority
            .with_current(|_| {
                let mut staging = self.egress.0.state.lock().unwrap();
                let Some((permit, work, fence)) = staging.take_next()? else {
                    return Ok(());
                };
                self.writer.offer(permit, work, fence)?;
                let result =
                    self.writer
                        .commit_next_fenced(stream, None, |_| true, Work::encode)?;
                ensure!(
                    result == Commit::Started,
                    "Desktop writer did not commit eligible work"
                );
                if matches!(fence.qos, Some(QosSide::Request)) {
                    if let Some((_, committed)) = &mut staging.qos.request {
                        *committed = true;
                    }
                }
                Ok(())
            })
            .ok_or(Terminal::Revoked)?
    }

    pub(crate) async fn next_event(&mut self, stream: &mut Stream) -> ResultType<DesktopEvent> {
        self.next_event_while(stream, true).await
    }

    pub(crate) async fn next_event_while(
        &mut self,
        stream: &mut Stream,
        read: bool,
    ) -> ResultType<DesktopEvent> {
        let result = self.next_current_event(stream, read).await;
        if result.is_err() {
            self.stop(Terminal::StreamClosed);
        }
        result
    }

    async fn next_current_event(
        &mut self,
        stream: &mut Stream,
        read: bool,
    ) -> ResultType<DesktopEvent> {
        self.drive()?;
        self.egress.0.budget.check_stream(stream)?;
        if read && self.armed {
            if let Some(bytes) = self.deferred_inbound.take() {
                return self.inbound(&bytes);
            }
        }
        let early_record = !self.early_record_seen
            && !self.login_flushed
            && self
                .writer
                .in_flight_fence()
                .is_some_and(|fence| fence.receipt == DesktopReceipt::LoginSuccess);
        let read = read && (self.armed || early_record);
        tokio::select! {
            biased;
            _ = self.egress.0.leg.closed() => {
                self.drive()?;
                Err(Terminal::StreamClosed.into())
            }
            _ = self.recovery.wake() => {
                self.drive()?;
                Ok(DesktopEvent::Wake)
            }
            done = self.writer.write_done() => {
                let fence = done?;
                self.drive()?;
                if let Some(control) = fence.recovery() {
                    self.recovery.control_flushed(control);
                }
                if matches!(fence.qos, Some(QosSide::Reply)) {
                    self.egress.0.state.lock().unwrap().qos.reply = None;
                }
                self.login_flushed |= fence.receipt == DesktopReceipt::LoginSuccess;
                Ok(DesktopEvent::Flushed(fence.receipt))
            }
            incoming = stream.next(), if read => {
                let bytes = incoming.ok_or(Terminal::StreamClosed)??;
                self.drive()?;
                if self.armed {
                    self.inbound(&bytes)
                } else {
                    self.before_login_flush(bytes)
                }
            }
            _ = self.egress.0.wake.notified() => Ok(DesktopEvent::Wake),
        }
    }

    fn before_login_flush(&mut self, bytes: BytesMut) -> ResultType<DesktopEvent> {
        self.early_record_seen = true;
        let role = self.egress.0.role;
        if desktop_ingress::preflight(role, DesktopPhase::Active, &bytes)? == DesktopRecord::Delay {
            let message = Message::parse_from_bytes(&bytes)?;
            let delay = message.test_delay();
            if delay.time < 0
                && delay.from_client != role.from_client()
                && delay.last_delay == 0
                && delay.target_bitrate == 0
            {
                self.recovery.handle_test_delay(delay, true)?;
                return Ok(DesktopEvent::Wake);
            }
        }
        // A peer that received the login may send application work before our flush
        // receipt resolves. Keep that one record out of dispatch until we have it.
        self.deferred_inbound = Some(bytes);
        Ok(DesktopEvent::Wake)
    }

    fn inbound(&mut self, bytes: &[u8]) -> ResultType<DesktopEvent> {
        let role = self.egress.0.role;
        let kind = desktop_ingress::preflight(role, DesktopPhase::Active, bytes)?;
        if let DesktopRecord::Video(display) = kind {
            let epoch = self
                .egress
                .current_display(display)
                .ok_or(DesktopError::InactiveDisplay)?;
            let message = Arc::new(Message::parse_from_bytes(bytes)?);
            let record = MediaRecord::from_shared(&message)?;
            return Ok(DesktopEvent::Video { epoch, record });
        }
        let message = Message::parse_from_bytes(bytes)?;
        if kind == DesktopRecord::Delay {
            let delay = message.test_delay();
            if delay.time < 0 {
                self.recovery.handle_test_delay(delay, true)?;
                return Ok(DesktopEvent::Wake);
            }
            if !self
                .egress
                .0
                .state
                .lock()
                .unwrap()
                .qos
                .received(role, delay)
            {
                return Ok(DesktopEvent::Wake);
            }
        }
        Ok(DesktopEvent::Inbound(message))
    }
}

impl Drop for DesktopIo {
    fn drop(&mut self) {
        self.egress.retire();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::transport_v1::session::tests::secured_pair;
    use base::message_proto::{EncodedVideoFrame, EncodedVideoFrames, VideoFrame};

    fn stage(
        staging: &mut Staging,
        budget: &RecordBudget,
        sequence: u64,
        key: bool,
    ) -> DisplayEpoch {
        let picture = if key {
            vec![48, 0, 0, 0x9d, 0x01, 0x2a, 0, 5, 208, 2, 0, 0]
        } else {
            vec![49, 0, 0, 0, 0]
        };
        let ticket = staging.next_ticket().unwrap();
        let display = &mut staging.displays[0];
        let mut frame = VideoFrame {
            display: display.epoch.display,
            ..Default::default()
        };
        frame.set_vp8s(EncodedVideoFrames {
            frames: vec![EncodedVideoFrame {
                data: picture.into(),
                key,
                pts: sequence as i64,
                ..Default::default()
            }],
            ..Default::default()
        });
        let mut message = Message::new();
        message.set_video_frame(frame);
        let record = MediaRecord::from_shared(&Arc::new(message)).unwrap();
        let permit = budget
            .try_reserve(
                RecordClass::Ordinary,
                record.charged_bytes(),
                record.plaintext_bytes(),
            )
            .unwrap();
        display.stage(sequence, ticket, &record, permit).unwrap();
        display.epoch
    }

    #[tokio::test]
    async fn capture_confirmations_preserve_delivery_order_while_replacing_a_display() {
        let pair = secured_pair().await;
        let budget = RecordBudget::for_files(&pair.client, true).unwrap();
        let mut staging = Staging::default();
        let role = DesktopRole::Host;
        let fetched = FetchPolicy::OnFlush;
        staging.capture_set(role, &[0], fetched, None).unwrap();
        let old_epoch = stage(&mut staging, &budget, 1, true);
        let committed = staging.take_next().unwrap().unwrap();
        stage(&mut staging, &budget, 2, false);
        let reliable = [0x2a, 0];
        let ticket = staging.next_ticket().unwrap();
        let permit = |bytes: &[u8]| {
            budget
                .try_reserve(RecordClass::Ordinary, bytes.len(), bytes.len())
                .unwrap()
        };
        staging.reliable.push_back(Reliable {
            ticket,
            permit: permit(&reliable),
            bytes: reliable.to_vec(),
            fence: Fence::new(DesktopReceipt::Reliable),
        });

        let one = [0x9a, 1, 6, 0xf2, 1, 3, 26, 1, 1];
        let zero = [0x9a, 1, 6, 0xf2, 1, 3, 26, 1, 0];
        for (set, bytes) in [(1, &one[..]), (0, &zero[..])] {
            staging
                .capture_set(role, &[set], fetched, Some((permit(bytes), bytes.to_vec())))
                .unwrap();
        }
        let new_epoch = stage(&mut staging, &budget, 3, true);
        assert_ne!(new_epoch, old_epoch);
        assert_eq!(
            committed.2.receipt,
            DesktopReceipt::Video {
                epoch: old_epoch,
                sequence: 1,
                fetched
            }
        );
        for expected in [&reliable[..], &one, &zero] {
            let (_, work, _) = staging.take_next().unwrap().unwrap();
            assert_eq!(work.encode().unwrap().as_slice(), expected);
        }
        let (_, _, frame) = staging.take_next().unwrap().unwrap();
        assert_eq!(
            frame.receipt,
            DesktopReceipt::Video {
                epoch: new_epoch,
                sequence: 3,
                fetched
            }
        );
        assert!(staging.take_next().unwrap().is_none());
    }
}
