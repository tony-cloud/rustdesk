use super::{write_incoming_recording_frame, GenericService};
use crate::transport_v1::{
    desktop_ingress::MAX_DISPLAYS,
    desktop_io::{DesktopEgress, DesktopError, DisplayEpoch, FetchPolicy},
    vp8::{MediaError, RecoveryEncoder, SourceEncoder, MIN_FRAME_PERIOD},
};
use base::message_proto::{Message, VideoFrame};
use hbb_common::{bail, log, thiserror, ResultType};
use scrap::{
    codec::{Encoder, EncoderApi, EncoderCfg},
    record::Recorder,
    CodecFormat, EncodeInput, EncodeYuvFormat,
};
use std::{
    cell::RefCell,
    collections::{HashMap, HashSet},
    rc::Rc,
    sync::{Arc, Mutex, OnceLock},
    time::Duration,
};

#[derive(Clone)]
pub(in crate::server) struct SourceIdentity {
    pub(super) name: String,
    pub(super) origin: (i32, i32),
    pub(super) size: (usize, usize),
}

impl SourceIdentity {
    pub(in crate::server) fn matches(&self, conn: &super::ConnInner, display: usize) -> bool {
        conn.desktop_source_matches(display, &self.name, self.origin, self.size)
    }
}

#[derive(Default)]
pub(in crate::server) struct Audience {
    pub(in crate::server) ordinary: bool,
    pub(in crate::server) selected: Vec<(i32, DesktopEgress, DisplayEpoch)>,
    pub(in crate::server) wrong_source: Vec<(DesktopEgress, DisplayEpoch)>,
}

#[derive(Debug, thiserror::Error)]
#[error("Selected QUIC desktop does not support this monitor capture")]
pub(super) struct SetupFailed;

pub(in crate::server) struct SelectedFetch {
    id: i32,
    flushed: u64,
    acknowledged: u64,
    pending: [Option<(u64, DisplayEpoch, u64)>; MAX_DISPLAYS],
}

impl SelectedFetch {
    pub(in crate::server) fn new(id: i32) -> Self {
        Self {
            id,
            flushed: 0,
            acknowledged: 0,
            pending: [None; MAX_DISPLAYS],
        }
    }

    pub(in crate::server) fn flushed(
        &mut self,
        epoch: DisplayEpoch,
        sequence: u64,
        policy: FetchPolicy,
    ) {
        if policy == FetchPolicy::OnFlush {
            fetched(self.id, epoch, sequence);
        } else if let Some(next) = self.flushed.checked_add(1) {
            self.flushed = next;
            if let Some(pending) = self.pending.get_mut(epoch.display as usize) {
                *pending = Some((next, epoch, sequence));
            }
        }
    }

    pub(in crate::server) fn peer_received(&mut self) -> bool {
        if self.acknowledged == self.flushed {
            return false;
        }
        self.acknowledged += 1;
        // VideoReceived has no identity. Keep the intervening receipt count even
        // when another frame replaces the current observation for that display.
        for pending in &mut self.pending {
            if let Some((ordinal, epoch, sequence)) = *pending {
                if ordinal == self.acknowledged {
                    *pending = None;
                    fetched(self.id, epoch, sequence);
                }
            }
        }
        true
    }
}

#[derive(Default)]
struct FetchCohort {
    sequence: u64,
    pending: HashMap<i32, (DisplayEpoch, bool)>,
}

impl FetchCohort {
    fn begin(&mut self, sequence: u64, members: impl IntoIterator<Item = (i32, DisplayEpoch)>) {
        self.sequence = sequence;
        self.pending.clear();
        self.pending
            .extend(members.into_iter().map(|(id, epoch)| (id, (epoch, false))));
    }

    fn received(&mut self, id: i32, epoch: DisplayEpoch, sequence: u64) {
        if self.sequence == sequence {
            if let Some((expected, ready)) = self.pending.get_mut(&id) {
                if *expected == epoch {
                    *ready = true;
                }
            }
        }
    }

    fn account(&mut self, fetched_ids: &mut HashSet<i32>) -> usize {
        let mut fetched = 0;
        self.pending.retain(|id, (_, ready)| {
            if *ready {
                fetched_ids.insert(*id);
                fetched += 1;
            }
            !*ready
        });
        fetched
    }
}

fn fetch_cohort(display: i32) -> Option<&'static Mutex<FetchCohort>> {
    static COHORTS: OnceLock<[Mutex<FetchCohort>; MAX_DISPLAYS]> = OnceLock::new();
    COHORTS
        .get_or_init(|| std::array::from_fn(|_| Mutex::new(FetchCohort::default())))
        .get(usize::try_from(display).ok()?)
}

fn fetched(id: i32, epoch: DisplayEpoch, sequence: u64) {
    if let Some(cohort) = fetch_cohort(epoch.display) {
        cohort.lock().unwrap().received(id, epoch, sequence);
    }
}

pub(super) fn setup(
    sp: &GenericService,
    display: usize,
    identity: Option<&SourceIdentity>,
    config: &EncoderCfg,
    period: Duration,
    record_incoming: bool,
) -> ResultType<Option<(Encoder, EncoderCfg, Capture)>> {
    let Ok(display_index) = i32::try_from(display) else {
        return Ok(None);
    };
    let mut audience = sp.desktop_video_audience(display_index, true, identity);
    if audience.selected.is_empty() && audience.wrong_source.is_empty() {
        return Ok(None);
    }

    audience.retire_wrong_source();
    let need_ordinary =
        audience.ordinary || (record_incoming && !sp.incoming_recording_vetoed(true));
    if let Some(identity) = identity {
        if !audience.selected.is_empty() {
            let mut config = config.clone();
            let i444 = Encoder::use_i444(&config);
            let encoder = if Encoder::negotiated_codec() == CodecFormat::VP8 {
                Capture::new(&mut config, display, identity.clone(), i444, period)
            } else {
                Err(MediaError::Unsupported.into())
            };
            match encoder {
                Ok((encoder, capture)) => return Ok(Some((encoder, config, capture))),
                Err(error) => audience.reject(&error),
            }
        }
    }
    if need_ordinary {
        Ok(None)
    } else {
        Err(SetupFailed.into())
    }
}

pub(super) fn require_setup_for_new_subscribers(
    sp: &GenericService,
    display: usize,
) -> ResultType<()> {
    if i32::try_from(display).is_ok_and(|display| sp.has_desktop_video_subscriber(Some(display))) {
        bail!("SWITCH");
    }
    Ok(())
}

impl Audience {
    pub(super) fn retire_wrong_source(&mut self) {
        for (egress, epoch) in self.wrong_source.drain(..) {
            reject(&egress, epoch, MediaError::WrongDisplay);
        }
    }

    pub(super) fn reject(self, error: &dyn std::fmt::Display) {
        for (_, egress, epoch) in self.selected {
            reject(&egress, epoch, error);
        }
    }
}

fn reject(egress: &DesktopEgress, epoch: DisplayEpoch, error: impl std::fmt::Display) {
    if egress.retire_if_display_current(epoch) {
        hbb_common::throttled_log!(
            Duration::from_secs(1),
            warn,
            "Retired QUIC desktop video for display {}: {error}",
            epoch.display,
        );
    }
}

pub(super) struct Capture {
    encoder: Rc<RefCell<RecoveryEncoder>>,
    workspace: SourceEncoder,
    display: i32,
    identity: SourceIdentity,
    fetch: &'static Mutex<FetchCohort>,
}

impl Capture {
    pub(super) fn new(
        config: &mut EncoderCfg,
        display: usize,
        identity: SourceIdentity,
        i444: bool,
        period: Duration,
    ) -> ResultType<(Encoder, Self)> {
        let display = i32::try_from(display)?;
        let workspace = SourceEncoder::claim(display)?;
        let fetch = fetch_cohort(display).ok_or(MediaError::WrongDisplay)?;
        // The capture path needs the complete bounded result, while QoS uses EncoderApi.
        let encoder = Rc::new(RefCell::new(RecoveryEncoder::new(
            config, true, i444, period,
        )?));
        let boxed = Encoder {
            codec: Box::new(Adapter(Rc::clone(&encoder))),
        };
        Ok((
            boxed,
            Self {
                encoder,
                workspace,
                display,
                identity,
                fetch,
            },
        ))
    }

    pub(super) fn encode(
        &self,
        sp: &GenericService,
        recorder: &Mutex<Option<Recorder>>,
        frame: EncodeInput<'_>,
        pts: i64,
        period: Duration,
    ) -> ResultType<HashSet<i32>> {
        let mut audience = sp.desktop_video_audience(self.display, false, Some(&self.identity));
        audience.retire_wrong_source();
        if period < MIN_FRAME_PERIOD {
            for (_, egress, epoch) in audience.selected.drain(..) {
                reject(&egress, epoch, MediaError::Unsupported);
            }
        }
        let shared = audience.ordinary || recorder.lock().unwrap().is_some();
        if !shared && audience.selected.is_empty() {
            return Err(scrap::VpxNoOutput.into());
        }
        let output = self
            .encoder
            .borrow_mut()
            .encode(frame, pts, self.display, shared)?;
        let sequence = self.workspace.next_sequence();
        let ordinary = if let Some(message) = output.shared {
            let (width, height) = self.identity.size;
            write_incoming_recording_frame(sp, recorder, &message, width, height);
            sp.send_ordinary_video(message)
        } else {
            HashSet::new()
        };

        match (sequence, output.recovery) {
            (Ok(sequence), Ok(record)) => {
                // Register before offering a record that the writer can immediately flush.
                self.fetch.lock().unwrap().begin(
                    sequence,
                    audience.selected.iter().map(|(id, _, epoch)| (*id, *epoch)),
                );
                for (id, egress, epoch) in audience.selected {
                    match egress.try_video(epoch, sequence, &record) {
                        Ok(()) => {}
                        Err(error) => {
                            self.fetch.lock().unwrap().pending.remove(&id);
                            if !matches!(
                                error,
                                DesktopError::InactiveDisplay | DesktopError::Closed
                            ) {
                                reject(&egress, epoch, error);
                            }
                        }
                    }
                }
            }
            (Err(error), _) | (_, Err(error)) => audience.reject(&error),
        }
        Ok(ordinary)
    }

    pub(super) fn account_fetched(&self, fetched_ids: &mut HashSet<i32>) {
        let count = self.fetch.lock().unwrap().account(fetched_ids);
        if count != 0 {
            log::trace!(
                "Capture of display {} collected {count} selected video fetches",
                self.display
            );
        }
    }

    pub(super) fn check_raw_size(
        &self,
        sp: &GenericService,
        recorder: &Mutex<Option<Recorder>>,
        raw_size: Option<(usize, usize)>,
    ) -> ResultType<()> {
        if raw_size != Some(self.identity.size) {
            let mut audience = sp.desktop_video_audience(self.display, true, Some(&self.identity));
            let shared = audience.ordinary || recorder.lock().unwrap().is_some();
            audience.retire_wrong_source();
            audience.reject(&MediaError::Unsupported);
            if !shared {
                return Err(SetupFailed.into());
            }
        }
        Ok(())
    }
}

impl Drop for Capture {
    fn drop(&mut self) {
        self.fetch.lock().unwrap().pending.clear();
    }
}

struct Adapter(Rc<RefCell<RecoveryEncoder>>);

impl EncoderApi for Adapter {
    fn new(_cfg: EncoderCfg, _i444: bool) -> ResultType<Self> {
        Err(MediaError::Unsupported.into())
    }

    fn encode_to_message(&mut self, _frame: EncodeInput<'_>, _pts: i64) -> ResultType<VideoFrame> {
        Err(MediaError::Unsupported.into())
    }

    fn yuvfmt(&self) -> EncodeYuvFormat {
        self.0.borrow().0.yuvfmt()
    }

    #[cfg(feature = "vram")]
    fn input_texture(&self) -> bool {
        self.0.borrow().0.input_texture()
    }

    fn set_quality(&mut self, ratio: f32) -> ResultType<()> {
        self.0.borrow_mut().0.set_quality(ratio)
    }

    fn bitrate(&self) -> u32 {
        self.0.borrow().0.bitrate()
    }

    fn support_changing_quality(&self) -> bool {
        self.0.borrow().0.support_changing_quality()
    }

    fn latency_free(&self) -> bool {
        self.0.borrow().0.latency_free()
    }

    fn is_hardware(&self) -> bool {
        self.0.borrow().0.is_hardware()
    }

    fn disable(&self) {
        self.0.borrow().0.disable();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_excluded_or_stale_receipt_does_not_fetch_the_current_frame() {
        let current = DisplayEpoch {
            display: 0,
            generation: 2,
        };
        let previous = DisplayEpoch {
            generation: 1,
            ..current
        };
        let mut cohort = FetchCohort::default();
        cohort.begin(8, [(2, current), (3, current)]);
        cohort.received(1, current, 8);
        cohort.received(2, previous, 8);
        cohort.received(3, current, 7);
        let mut fetched = HashSet::from([4]);
        assert_eq!(cohort.account(&mut fetched), 0);
        assert_eq!(fetched, HashSet::from([4]));

        cohort.received(3, current, 8);
        assert_eq!(cohort.account(&mut fetched), 1);
        assert_eq!(fetched, HashSet::from([3, 4]));
    }
}
