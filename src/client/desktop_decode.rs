use super::{MediaData, MediaSender};
use crate::transport_v1::{
    desktop_io::{DesktopEgress, DesktopError, DisplayEpoch},
    session::ReserveError,
    vp8::{DisplayStaging, MediaRecord},
};
use base::message_proto::VideoFrame;
use hbb_common::{
    log,
    tokio::sync::{watch, OwnedSemaphorePermit, Semaphore},
};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc, Mutex, OnceLock, RwLock, Weak,
};

const VIEWER_DISPLAY_SLOTS: usize = 32;

pub struct DesktopReady {
    mailbox: Weak<DesktopMailbox>,
    slot: OwnedSemaphorePermit,
}

impl DesktopReady {
    pub(super) fn take(self) -> Option<(DesktopDecode, VideoFrame)> {
        let Self { mailbox, slot } = self;
        drop(slot);
        mailbox.upgrade()?.take()
    }
}

pub struct DesktopMailbox {
    state: Mutex<Option<Pending>>,
    renderer: RenderFence,
    notify: MediaSender,
    frame_count: Arc<RwLock<usize>>,
    reset: AtomicBool,
}

struct Pending {
    pending: DisplayStaging,
    sequence: u64,
    notified: bool,
    _slot: OwnedSemaphorePermit,
}

struct RenderFence {
    egress: DesktopEgress,
    epoch: DisplayEpoch,
    round_close: watch::Receiver<bool>,
    #[cfg(all(feature = "flutter", target_os = "macos"))]
    publication: Arc<super::desktop_publication::DesktopPublication>,
}

impl RenderFence {
    fn current(&self) -> bool {
        self.egress
            .with_current_display(self.epoch, || {
                self.round_close.has_changed().is_ok() && !*self.round_close.borrow()
            })
            .unwrap_or_default()
    }
}

impl DesktopMailbox {
    pub(super) fn new(
        egress: DesktopEgress,
        epoch: DisplayEpoch,
        round_close: watch::Receiver<bool>,
        notify: MediaSender,
        frame_count: Arc<RwLock<usize>>,
        #[cfg(all(feature = "flutter", target_os = "macos"))] publication: Arc<
            super::desktop_publication::DesktopPublication,
        >,
    ) -> Result<Arc<Self>, DesktopError> {
        static SLOTS: OnceLock<Arc<Semaphore>> = OnceLock::new();
        let slot = Arc::clone(SLOTS.get_or_init(|| Arc::new(Semaphore::new(VIEWER_DISPLAY_SLOTS))))
            .try_acquire_owned()
            .map_err(|_| ReserveError::Full)?;
        Ok(Arc::new(Self {
            state: Mutex::new(Some(Pending {
                pending: DisplayStaging::new(epoch.display),
                sequence: 0,
                notified: false,
                _slot: slot,
            })),
            renderer: RenderFence {
                egress,
                epoch,
                round_close,
                #[cfg(all(feature = "flutter", target_os = "macos"))]
                publication,
            },
            notify,
            frame_count,
            reset: AtomicBool::new(false),
        }))
    }

    pub(super) fn epoch(&self) -> DisplayEpoch {
        self.renderer.epoch
    }

    pub(super) fn offer(self: &Arc<Self>, record: MediaRecord) -> Result<(), DesktopError> {
        if !self.renderer.current() {
            return Err(DesktopError::InactiveDisplay);
        }
        let mut state = self.state.lock().unwrap();
        let state = state.as_mut().ok_or(DesktopError::InactiveDisplay)?;
        let sequence = state
            .sequence
            .checked_add(1)
            .ok_or(DesktopError::OutsideEnvelope)?;
        state.pending.offer(sequence, &record)?;
        state.sequence = sequence;
        if !state.notified {
            self.signal()?;
            state.notified = true;
        }
        Ok(())
    }

    fn signal(self: &Arc<Self>) -> Result<(), DesktopError> {
        static READY: OnceLock<Arc<Semaphore>> = OnceLock::new();
        let slot = Arc::clone(READY.get_or_init(|| Arc::new(Semaphore::new(VIEWER_DISPLAY_SLOTS))))
            .try_acquire_owned()
            .map_err(|_| ReserveError::Full)?;
        self.notify
            .send(MediaData::DesktopReady(DesktopReady {
                mailbox: Arc::downgrade(self),
                slot,
            }))
            .map_err(|_| DesktopError::Closed)
    }

    pub(super) fn request_reset(&self) {
        self.reset.store(true, Ordering::Release);
    }

    pub(super) fn retire(&self) {
        let pending = self.state.lock().unwrap().take();
        drop(pending);
    }

    fn take(self: Arc<Self>) -> Option<(DesktopDecode, VideoFrame)> {
        static DECODING: OnceLock<Arc<Semaphore>> = OnceLock::new();
        let (record, slot) = {
            let mut state = self.state.lock().unwrap();
            let pending = state.as_mut()?;
            if pending.pending.front().is_none() {
                pending.notified = false;
                return None;
            }
            let Ok(slot) =
                Arc::clone(DECODING.get_or_init(|| Arc::new(Semaphore::new(VIEWER_DISPLAY_SLOTS))))
                    .try_acquire_owned()
            else {
                log::trace!("Desktop decoder credit unavailable");
                drop(state);
                self.renderer.egress.retire();
                return None;
            };
            let (_, record) = pending.pending.take_front()?;
            (record, slot)
        };
        let work = DesktopDecode {
            mailbox: self,
            _slot: slot,
        };
        if !work.current() {
            return None;
        }
        let message = record.into_message();
        let frame = Arc::try_unwrap(message)
            .unwrap_or_else(|message| (*message).clone())
            .take_video_frame();
        Some((work, frame))
    }
}

pub(crate) struct DesktopDecode {
    mailbox: Arc<DesktopMailbox>,
    _slot: OwnedSemaphorePermit,
}

impl DesktopDecode {
    pub(crate) fn epoch(&self) -> DisplayEpoch {
        self.mailbox.epoch()
    }

    pub(super) fn current(&self) -> bool {
        self.mailbox.renderer.current()
    }

    pub(super) fn reset_at_boundary(&self, frame: &VideoFrame) -> Option<bool> {
        if frame
            .vp8s()
            .frames
            .first()
            .is_some_and(|picture| picture.key)
        {
            Some(self.mailbox.reset.swap(false, Ordering::AcqRel))
        } else if self.mailbox.reset.load(Ordering::Acquire) {
            None
        } else {
            Some(false)
        }
    }

    pub(super) fn request_reset(&self) {
        self.mailbox.request_reset();
    }

    #[cfg(all(feature = "flutter", target_os = "macos"))]
    pub(crate) fn publication(&self) -> &Arc<super::desktop_publication::DesktopPublication> {
        &self.mailbox.renderer.publication
    }

    #[cfg(all(feature = "flutter", target_os = "macos"))]
    pub(crate) fn rendered(&self) {
        let mut count = self
            .mailbox
            .frame_count
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *count = count.saturating_add(1);
    }
}

impl Drop for DesktopDecode {
    fn drop(&mut self) {
        // The notification covers both staged records and the one decoder-owned record.
        let mut state = self.mailbox.state.lock().unwrap();
        let Some(pending) = state.as_mut() else {
            return;
        };
        if pending.pending.front().is_some() {
            if let Err(error) = self.mailbox.signal() {
                log::trace!("Desktop decode notification failed: {error}");
                drop(state);
                self.mailbox.renderer.egress.retire();
            }
        } else {
            pending.notified = false;
        }
    }
}
