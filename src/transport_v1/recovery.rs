#![allow(dead_code)]

use crate::platform::transport_v1::{
    BootInstant, RouteBinding, RouteCandidate, RouteError, RouteKey, RouteLease, RouteNotice,
};
use base::message_proto::{Message, TestDelay};
use hbb_common::{
    futures_util::FutureExt,
    rand::{rngs::OsRng, RngCore},
    thiserror, tokio,
    transport_v1::quic::LegControl,
    Stream,
};
use std::{
    future::{self, Future},
    io,
    pin::Pin,
    sync::Arc,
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
}

pub(crate) enum DelayAction {
    Ordinary,
    Consumed,
    Echo(RecoveryControl),
}

pub(crate) struct Recovery {
    active: Option<Active>,
    terminal: Option<Terminal>,
}

impl Recovery {
    /// Start after authorization and writer promotion, with the lease and binding from this dial.
    /// The caller supplies bilateral recovery support from authenticated negotiation.
    pub(crate) fn start(
        stream: &Stream,
        lease: RouteLease,
        binding: RouteBinding,
        fence: RecoveryFence,
        from_client: bool,
        peer_recovery_negotiated: bool,
    ) -> Result<Self, Terminal> {
        let leg = stream
            .quic_control()
            .filter(|leg| peer_recovery_negotiated && stream.is_secured() && !leg.is_closed())
            .ok_or(Terminal::Unavailable)?
            .clone();
        let now = BootInstant::now()?;
        let progress = Progress::new(now)?;
        lease.arm(now)?;
        Ok(Self {
            active: Some(Active {
                attachment: Attachment {
                    fence,
                    leg: leg.stable_id(),
                },
                leg,
                lease: Arc::new(lease),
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
        })
    }

    /// Poll beside the reader, writer and independent stop and policy wakes. Drive on return.
    /// Give these wakes a turn even while the reader or producer has buffered records.
    pub(crate) async fn wake(&mut self) {
        let Some(active) = self.active.as_mut() else {
            return future::pending().await;
        };
        if active.event.is_none() {
            active.wake().await;
        }
    }

    /// Reconcile on every wake and immediately before protected dispatch or writer commit.
    /// The owner supplies the current authorization and round. `None` revokes the attachment.
    pub(crate) fn drive(&mut self, current: Option<RecoveryFence>) -> bool {
        let Some(active) = self.active.as_mut() else {
            return false;
        };
        let result = if current != Some(active.attachment.fence) {
            Err(Terminal::Revoked)
        } else if active.leg.is_closed() {
            Err(Terminal::StreamClosed)
        } else {
            active.drive()
        };
        match result {
            Ok(()) => true,
            Err(terminal) => {
                self.stop(terminal);
                false
            }
        }
    }

    pub(crate) fn probe(&self) -> Option<RecoveryControl> {
        let active = self.active.as_ref()?;
        let probe = active
            .progress
            .probe
            .filter(|probe| probe.phase == Phase::Ready)?;
        Some(active.control(probe.time, active.from_client))
    }

    /// Call after `SessionWriter::offer` succeeds with a reserved control permit.
    /// If the reserve is full, retry on writer progress.
    pub(crate) fn control_queued(&mut self, control: RecoveryControl) {
        if let Some(probe) = self.local_probe(control) {
            if probe.phase == Phase::Ready {
                probe.phase = Phase::Queued;
            }
        }
    }

    pub(crate) fn control_current(
        &mut self,
        control: RecoveryControl,
        current: Option<RecoveryFence>,
    ) -> bool {
        self.drive(current)
            && self.active.as_ref().is_some_and(|active| {
                control.attachment == active.attachment
                    && (control.from_client != active.from_client
                        || active.progress.probe.is_some_and(|probe| {
                            probe.phase == Phase::Queued && probe.time == control.time
                        }))
            })
    }

    /// Call after the writer accepts the encrypted record, before polling peer input again.
    /// An exact echo proves transmission even when the writer completion is still pending.
    pub(crate) fn control_committed(&mut self, control: RecoveryControl) {
        if let Some(probe) = self.local_probe(control) {
            if probe.phase == Phase::Queued {
                probe.phase = Phase::Committed;
            }
        }
    }

    /// Intercept only after decrypting a record on the promoted stream, before ordinary QoS.
    pub(crate) fn handle_test_delay(
        &mut self,
        delay: &TestDelay,
        current: Option<RecoveryFence>,
    ) -> DelayAction {
        if !self.drive(current) {
            return DelayAction::Consumed;
        }
        if delay.time >= 0 {
            return DelayAction::Ordinary;
        }
        if delay.last_delay != 0 || delay.target_bitrate != 0 {
            return DelayAction::Consumed;
        }
        if let Some(active) = self.active.as_mut() {
            if delay.from_client != active.from_client {
                return DelayAction::Echo(active.control(delay.time, delay.from_client));
            }
            active.progress.record_echo(delay.time);
        }
        self.drive(current);
        DelayAction::Consumed
    }

    /// Report EOF, writer failure, explicit stop or revocation before processing buffered work.
    pub(crate) fn stop(&mut self, terminal: Terminal) {
        if let Some(active) = self.active.take() {
            active.leg.close();
            self.terminal = Some(terminal);
        }
    }

    pub(crate) fn take_terminal(&mut self) -> Option<Terminal> {
        self.terminal.take()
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
        let disruption = notice.invalidated_at.into_iter().chain(notice.gap_at).min();
        if let Some(at) = disruption {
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
            self.lease.validate_candidate(&candidate)?;
            self.leg
                .rebind(candidate.socket)
                .map_err(RouteError::Socket)?;
            self.lease.installed(binding)?;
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
}

impl Progress {
    fn new(now: BootInstant) -> Result<Self, Terminal> {
        Ok(Self {
            probe_at: now,
            expected_at: add(now, RESPONSE_WINDOW)?,
            deadline: None,
            probe: None,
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
}
