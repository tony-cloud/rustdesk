use super::{sessions, EventToUI, SessionID, VideoRenderer, TEXTURE_RGBA_RENDERER_PLUGIN};
use crate::{
    client::{desktop_decode::DesktopDecode, desktop_publication::DesktopPublication, Client},
    transport_v1::desktop_io::{DesktopEgress, DisplayEpoch},
};
use flutter_rust_bridge::StreamSink;
use hbb_common::log;
use std::{
    ffi::{c_char, c_void, CStr},
    mem::size_of,
    panic::{catch_unwind, AssertUnwindSafe},
    ptr,
    sync::{
        atomic::{AtomicI32, AtomicU64, Ordering},
        Arc, Mutex, OnceLock, Weak,
    },
};

const VERSION: u32 = 1;
const OK: i32 = 0;
const GONE: i32 = 1;
const LIMIT: i32 = 2;
const INVALID: i32 = 3;
const FAILED: i32 = 4;

const DISPLAYS: usize = 2;
const VIEW_LIMIT: usize = 32;
const WIDTH: usize = 1280;
const HEIGHT: usize = 720;
type ImagePtr = *mut c_void;
type Getter = unsafe extern "C" fn() -> *const RawRenderer;

#[repr(C)]
struct Callbacks {
    version: u32,
    size: u32,
    will_mark: extern "C" fn(u64, u64) -> i32,
    copy_for_engine: extern "C" fn(u64) -> ImagePtr,
    view_closed: extern "C" fn(u64),
}

type Prepare = unsafe extern "C" fn(*const u8, u64, u32, u32, u32, *mut ImagePtr) -> i32;
type ImageRef = unsafe extern "C" fn(ImagePtr);
type QueueMark = unsafe extern "C" fn(u64, u64) -> i32;

#[repr(C)]
struct RawRenderer {
    version: u32,
    size: u32,
    install: Option<unsafe extern "C" fn(*const Callbacks) -> i32>,
    prepare_bgra: Option<Prepare>,
    retain_image: Option<ImageRef>,
    release_image: Option<ImageRef>,
    queue_mark: Option<QueueMark>,
}

struct NativeRenderer {
    prepare: Prepare,
    retain: ImageRef,
    release: ImageRef,
    queue_mark: QueueMark,
}

fn native() -> Option<&'static NativeRenderer> {
    static NATIVE: OnceLock<Option<NativeRenderer>> = OnceLock::new();
    static CALLBACKS: Callbacks = Callbacks {
        version: VERSION,
        size: size_of::<Callbacks>() as u32,
        will_mark,
        copy_for_engine,
        view_closed,
    };
    NATIVE
        .get_or_init(|| unsafe {
            let getter = TEXTURE_RGBA_RENDERER_PLUGIN
                .as_ref()
                .ok()?
                .symbol::<Getter>("rd_rgba_desktop_get_v1")
                .ok()?;
            let table = getter();
            if table.is_null() {
                return None;
            }
            // The two leading words are the common header, even on a short table.
            let header = table.cast::<u32>();
            if *header != VERSION || *header.add(1) < size_of::<RawRenderer>() as u32 {
                return None;
            }
            let table = &*table;
            let native = NativeRenderer {
                prepare: table.prepare_bgra?,
                retain: table.retain_image?,
                release: table.release_image?,
                queue_mark: table.queue_mark?,
            };
            (table.install?(&CALLBACKS) == OK).then_some(native)
        })
        .as_ref()
}

struct Image {
    native: &'static NativeRenderer,
    ptr: std::ptr::NonNull<c_void>,
}

// Preparation publishes an immutable CVPixelBuffer. The native API owns thread-safe CF references.
unsafe impl Send for Image {}
unsafe impl Sync for Image {}

impl Image {
    fn prepare(rgb: &scrap::ImageRgb) -> Result<Arc<Self>, i32> {
        if !matches!(rgb.fmt(), scrap::ImageFormat::ARGB)
            || (rgb.w, rgb.h) != (WIDTH, HEIGHT)
            || !rgb.align().is_power_of_two()
        {
            return Err(INVALID);
        }
        let align_mask = rgb.align() - 1;
        let stride = (WIDTH * 4).checked_add(align_mask).ok_or(INVALID)? & !align_mask;
        if stride.checked_mul(HEIGHT) != Some(rgb.raw.len()) {
            return Err(INVALID);
        }
        let stride = u32::try_from(stride).map_err(|_| INVALID)?;
        let native = native().ok_or(GONE)?;
        let mut out = ptr::null_mut();
        let status = unsafe {
            (native.prepare)(
                rgb.raw.as_ptr(),
                rgb.raw.len() as u64,
                WIDTH as u32,
                HEIGHT as u32,
                stride,
                &mut out,
            )
        };
        if status != OK {
            return Err(status);
        }
        Ok(Arc::new(Self {
            native,
            ptr: std::ptr::NonNull::new(out).ok_or(FAILED)?,
        }))
    }

    fn retain_for_engine(&self) -> ImagePtr {
        unsafe { (self.native.retain)(self.ptr.as_ptr()) };
        self.ptr.as_ptr()
    }
}

impl Drop for Image {
    fn drop(&mut self) {
        unsafe { (self.native.release)(self.ptr.as_ptr()) };
    }
}

#[derive(Default)]
pub(crate) struct Owner {
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    base: bool,
    round: Option<Arc<RoundFence>>,
    slots: [Slot; DISPLAYS],
}

#[derive(Default)]
struct Slot {
    view: Option<ViewState>,
    capture: Option<Capture>,
}

struct ViewState {
    id: u64,
    session: SessionID,
    ready: bool,
    size: Option<(usize, usize)>,
    legacy_ptr: usize,
    failed: bool,
    selected: bool,
}

struct View {
    owner: Weak<Owner>,
    display: usize,
    id: u64,
    legacy: VideoRenderer,
}

type Views = [Option<Arc<View>>; VIEW_LIMIT];
fn views() -> &'static Mutex<Views> {
    static VIEWS: OnceLock<Mutex<Views>> = OnceLock::new();
    VIEWS.get_or_init(|| Mutex::new(std::array::from_fn(|_| None)))
}

fn find_view(id: u64) -> Option<Arc<View>> {
    views()
        .lock()
        .unwrap()
        .iter()
        .flatten()
        .find(|v| v.id == id)
        .cloned()
}

fn next_id() -> Option<u64> {
    static IDS: AtomicU64 = AtomicU64::new(0);
    IDS.fetch_update(Ordering::Relaxed, Ordering::Relaxed, |id| {
        (id < i64::MAX as u64).then(|| id + 1)
    })
    .ok()
    .map(|id| id + 1)
}

struct Capture {
    fence: Arc<FrameFence>,
    candidate: Option<Candidate>,
    front: Option<Arc<Image>>,
    receipt: Option<Receipt>,
}

struct Candidate {
    view: Option<u64>,
    ticket: u64,
    announced: bool,
    requested: bool,
    image: Arc<Image>,
    work: DesktopDecode,
}

struct Receipt {
    ticket: u64,
    claimed: bool,
}

impl Receipt {
    fn accept(&mut self, ticket: u64, claim: bool) -> bool {
        if self.ticket != ticket || (claim && self.claimed) {
            return false;
        }
        self.claimed |= claim;
        self.claimed
    }
}

struct RoundFence {
    publication: Arc<DesktopPublication>,
    egress: DesktopEgress,
    session: SessionID,
    stream: Arc<StreamSink<EventToUI>>,
    failure: AtomicI32,
}

impl RoundFence {
    fn failing(&self) -> bool {
        self.failure.load(Ordering::Acquire) != OK
    }

    fn fail(&self, status: i32) -> bool {
        self.failure
            .compare_exchange(OK, status, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
    }
}

struct FrameFence {
    round: Arc<RoundFence>,
    epoch: DisplayEpoch,
}

impl FrameFence {
    fn with<T>(&self, action: impl FnOnce() -> T) -> Option<T> {
        self.round
            .publication
            .with_round(|| self.round.egress.with_current_display(self.epoch, action))
            .flatten()
    }
}

pub(crate) struct Round {
    owner: Arc<Owner>,
    fence: Arc<RoundFence>,
}

impl Round {
    pub(crate) fn check(&self) -> hbb_common::ResultType<()> {
        let status = self.fence.failure.load(Ordering::Acquire);
        hbb_common::anyhow::ensure!(
            status == OK,
            "Selected desktop renderer failed (status {status})"
        );
        Ok(())
    }

    pub(crate) fn capture(&self, epoch: DisplayEpoch) {
        let Some(display) = usize::try_from(epoch.display)
            .ok()
            .filter(|&d| d < DISPLAYS)
        else {
            return;
        };
        let fence = Arc::new(FrameFence {
            round: self.fence.clone(),
            epoch,
        });
        let mut next = Some(Capture {
            fence: fence.clone(),
            candidate: None,
            front: None,
            receipt: None,
        });
        let previous = fence.with(|| {
            let mut state = self.owner.state.lock().unwrap();
            if self.fence.failing() || !state.is_round(&self.fence) {
                return None;
            }
            let slot = &mut state.slots[display];
            if slot
                .capture
                .as_ref()
                .is_some_and(|c| c.fence.epoch == epoch)
            {
                return None;
            }
            std::mem::replace(&mut slot.capture, next.take())
        });
        drop(previous);
    }

    pub(crate) fn retire_capture(&self, epoch: DisplayEpoch) {
        let Some(display) = usize::try_from(epoch.display)
            .ok()
            .filter(|&d| d < DISPLAYS)
        else {
            return;
        };
        let retired = {
            let mut state = self.owner.state.lock().unwrap();
            if !state.is_round(&self.fence) {
                return;
            }
            let slot = &mut state.slots[display];
            if !slot
                .capture
                .as_ref()
                .is_some_and(|c| c.fence.epoch == epoch)
            {
                return;
            }
            slot.capture.take()
        };
        drop(retired);
    }
}

impl Drop for Round {
    fn drop(&mut self) {
        let retired = {
            let mut state = self.owner.state.lock().unwrap();
            if !state.is_round(&self.fence) {
                return;
            }
            let captures = state.detach_captures();
            (state.round.take(), captures)
        };
        drop(retired);
    }
}

impl State {
    fn is_round(&self, round: &Arc<RoundFence>) -> bool {
        self.round.as_ref().is_some_and(|r| Arc::ptr_eq(r, round))
    }

    fn detach_captures(&mut self) -> [Option<Capture>; DISPLAYS] {
        let [first, second] = &mut self.slots;
        [first.capture.take(), second.capture.take()]
    }
}

impl ViewState {
    fn qualifies(&self, session: SessionID) -> bool {
        self.session == session && !self.failed
    }

    fn eligible(&self) -> bool {
        self.ready && self.size == Some((WIDTH, HEIGHT)) && !self.failed
    }
}

impl Slot {
    fn capture(&mut self, fence: &Arc<FrameFence>) -> Option<&mut Capture> {
        self.capture
            .as_mut()
            .filter(|c| !fence.round.failing() && Arc::ptr_eq(&c.fence, fence))
    }

    fn request(&mut self, fence: &Arc<FrameFence>) -> Option<(u64, u64)> {
        let view = self
            .view
            .as_ref()
            .filter(|v| v.qualifies(fence.round.session) && v.eligible())?
            .id;
        let candidate = self.capture(fence)?.candidate.as_mut()?;
        if candidate.requested || candidate.view.is_some_and(|id| id != view) {
            return None;
        }
        candidate.view = Some(view);
        candidate.requested = true;
        Some((view, candidate.ticket))
    }
}

impl Owner {
    fn begin(
        self: &Arc<Self>,
        session: SessionID,
        display: usize,
        legacy: VideoRenderer,
    ) -> Option<u64> {
        if display >= DISPLAYS || legacy.on_rgba_func.is_none() || native().is_none() {
            return None;
        }
        let id = next_id()?;
        let view = Arc::new(View {
            owner: Arc::downgrade(self),
            display,
            id,
            legacy,
        });
        {
            let mut registry = views().lock().unwrap();
            let empty = registry.iter_mut().find(|entry| entry.is_none())?;
            let mut state = self.state.lock().unwrap();
            if state.base
                || state.slots[display].view.is_some()
                || state
                    .round
                    .as_ref()
                    .is_some_and(|round| round.session != session)
            {
                return None;
            }
            state.slots[display].view = Some(ViewState {
                id,
                session,
                ready: false,
                size: None,
                legacy_ptr: 0,
                failed: false,
                selected: false,
            });
            *empty = Some(view);
        }
        Some(id)
    }

    pub(super) fn qualifies(&self, session: SessionID) -> bool {
        let state = self.state.lock().unwrap();
        !state.base
            && state.slots.iter().any(|slot| {
                slot.view
                    .as_ref()
                    .is_some_and(|view| !view.selected && view.qualifies(session))
            })
    }

    pub(crate) fn select_base(&self) {
        self.state.lock().unwrap().base = true;
    }

    pub(super) fn owner_changed(&self) {
        let failed = self
            .state
            .lock()
            .unwrap()
            .round
            .as_ref()
            .filter(|round| round.fail(GONE))
            .cloned();
        if let Some(round) = failed {
            round.egress.retire();
        }
    }

    pub(super) fn attach(
        self: &Arc<Self>,
        session: SessionID,
        stream: Arc<StreamSink<EventToUI>>,
        publication: Arc<DesktopPublication>,
        egress: DesktopEgress,
    ) -> Option<Round> {
        let fence = Arc::new(RoundFence {
            publication,
            egress,
            session,
            stream,
            failure: AtomicI32::new(OK),
        });
        let previous = self.state.lock().unwrap().round.clone();
        if previous
            .as_ref()
            .is_some_and(|round| !round.failing() && round.publication.with_round(|| ()).is_some())
        {
            return None;
        }
        let retired = {
            let mut state = self.state.lock().unwrap();
            let unchanged = previous
                .as_ref()
                .map_or(state.round.is_none(), |round| state.is_round(round));
            if state.base
                || !unchanged
                || !state.slots.iter().any(|slot| {
                    slot.view
                        .as_ref()
                        .is_some_and(|view| !view.selected && view.qualifies(session))
                })
            {
                return None;
            }
            let captures = state.detach_captures();
            (state.round.replace(fence.clone()), captures)
        };
        drop(retired);
        Some(Round {
            owner: self.clone(),
            fence,
        })
    }

    pub(crate) fn present(&self, work: DesktopDecode, rgb: Option<&scrap::ImageRgb>) {
        let display = work.epoch().display as usize;
        let Some(fence) = self
            .state
            .lock()
            .unwrap()
            .slots
            .get(display)
            .and_then(|slot| slot.capture.as_ref())
            .map(|c| c.fence.clone())
        else {
            return;
        };
        if fence.epoch != work.epoch() || !Arc::ptr_eq(&fence.round.publication, work.publication())
        {
            return;
        }
        let Some(view) = fence
            .with(|| {
                let mut state = self.state.lock().unwrap();
                let slot = &mut state.slots[display];
                slot.capture(&fence)?;
                Some(
                    slot.view
                        .as_ref()
                        .filter(|v| v.qualifies(fence.round.session))
                        .map(|v| v.id),
                )
            })
            .flatten()
        else {
            return;
        };
        let image = match rgb.ok_or(INVALID).and_then(Image::prepare) {
            Ok(image) => image,
            Err(status) => {
                self.fail_frame(display, &fence, view, None, status);
                return;
            }
        };
        let Some(ticket) = next_id() else {
            self.fail_frame(display, &fence, view, None, LIMIT);
            return;
        };
        let mut next = Some(Candidate {
            view,
            ticket,
            image,
            work,
            announced: false,
            requested: false,
        });
        let wake = fence
            .with(|| {
                let mut state = self.state.lock().unwrap();
                let slot = &mut state.slots[display];
                if view
                    .is_some_and(|id| !slot.view.as_ref().is_some_and(|v| v.id == id && !v.failed))
                {
                    return None;
                }
                let current_view = slot
                    .view
                    .as_ref()
                    .filter(|v| v.qualifies(fence.round.session))
                    .map(|v| v.id);
                let capture = slot.capture(&fence)?;
                if capture.candidate.is_some() {
                    return None;
                }
                if let Some(candidate) = next.as_mut() {
                    candidate.view = candidate.view.or(current_view);
                }
                capture.candidate = next.take();
                slot.request(&fence)
            })
            .flatten();
        self.queue(display, &fence, wake);
    }

    fn queue(&self, display: usize, fence: &Arc<FrameFence>, wake: Option<(u64, u64)>) {
        let Some((view, ticket)) = wake else { return };
        let status = native().map_or(GONE, |native| unsafe { (native.queue_mark)(view, ticket) });
        if status != OK {
            self.fail_frame(display, fence, Some(view), Some(ticket), status);
        }
    }

    fn fail_frame(
        &self,
        display: usize,
        fence: &Arc<FrameFence>,
        view: Option<u64>,
        ticket: Option<u64>,
        status: i32,
    ) {
        let failed = fence
            .with(|| {
                let mut state = self.state.lock().unwrap();
                let slot = &mut state.slots[display];
                if view.is_some_and(|id| !slot.view.as_ref().is_some_and(|v| v.id == id)) {
                    return false;
                }
                let Some(capture) = slot.capture(fence) else {
                    return false;
                };
                if ticket
                    .is_some_and(|t| !capture.candidate.as_ref().is_some_and(|c| c.ticket == t))
                {
                    return false;
                }
                if let Some(view) = slot.view.as_mut().filter(|v| Some(v.id) == view) {
                    view.failed = true;
                }
                fence.round.fail(status)
            })
            .unwrap_or(false);
        if failed {
            log::warn!("Selected desktop renderer failed for display {display} (status {status})");
            fence.round.egress.retire();
        }
    }

    fn reconcile(&self, view: &View) {
        let fence = self.state.lock().unwrap().slots[view.display]
            .capture
            .as_ref()
            .map(|c| c.fence.clone());
        if let Some(fence) = fence {
            let wake = fence
                .with(|| {
                    let mut state = self.state.lock().unwrap();
                    let slot = &mut state.slots[view.display];
                    if slot.view.as_ref()?.id != view.id {
                        return None;
                    }
                    slot.request(&fence)
                })
                .flatten();
            self.queue(view.display, &fence, wake);
        }
    }
}

impl View {
    fn edit(&self, owner: &Owner, status: i32, update: impl FnOnce(&mut ViewState)) {
        let failure = {
            let mut state = owner.state.lock().unwrap();
            let State { round, slots, .. } = &mut *state;
            let Some(view) = slots[self.display]
                .view
                .as_mut()
                .filter(|v| v.id == self.id)
            else {
                return;
            };
            let failed = view.failed;
            update(view);
            round
                .as_ref()
                .filter(|round| {
                    !failed && view.failed && view.session == round.session && round.fail(status)
                })
                .cloned()
        };
        if let Some(round) = failure {
            log::warn!(
                "Selected desktop texture is unavailable for display {}",
                self.display
            );
            round.egress.retire();
        }
        owner.reconcile(self);
    }

    fn ready(&self, ptr: usize) {
        let Some(owner) = self.owner.upgrade() else {
            return;
        };
        if ptr == 0 {
            self.edit(&owner, FAILED, |view| view.failed = true);
            return;
        }
        // Reserve storage before taking the selected slot lock.
        let mut legacy = self.legacy.map_display_sessions.write().unwrap();
        if !legacy.contains_key(&self.display) {
            legacy.reserve(1);
        }
        {
            let mut state = owner.state.lock().unwrap();
            let Some(view) = state.slots[self.display]
                .view
                .as_mut()
                .filter(|v| v.id == self.id)
            else {
                return;
            };
            if view.ready {
                return;
            }
            let info = legacy
                .entry(self.display)
                .or_insert_with(|| super::DisplaySessionInfo {
                    texture_rgba_ptr: 0,
                    size: (0, 0),
                    #[cfg(feature = "vram")]
                    gpu_output_ptr: 0,
                    notify_render_type: None,
                });
            info.texture_rgba_ptr = ptr;
            info.notify_render_type = None;
            view.legacy_ptr = ptr;
            view.ready = true;
        }
        drop(legacy);
        owner.reconcile(self);
    }

    fn close(&self, unexpected: bool) {
        let retired = self.owner.upgrade().and_then(|owner| {
            let mut state = owner.state.lock().unwrap();
            let State { round, slots, .. } = &mut *state;
            let slot = &mut slots[self.display];
            if slot.view.as_ref()?.id != self.id {
                return None;
            }
            let view = slot.view.take()?;
            let buffers = slot.capture.as_mut().map(|capture| {
                let candidate = capture
                    .candidate
                    .as_ref()
                    .is_some_and(|c| c.view == Some(self.id))
                    .then(|| capture.candidate.take())
                    .flatten();
                capture.receipt = None;
                (candidate, capture.front.take())
            });
            let failure = round
                .as_ref()
                .filter(|round| unexpected && view.session == round.session && round.fail(GONE))
                .cloned();
            Some((view.legacy_ptr, buffers, failure))
        });
        if let Some((legacy_ptr, buffers, failure)) = retired {
            if legacy_ptr != 0 {
                let mut legacy = self.legacy.map_display_sessions.write().unwrap();
                if let Some(info) = legacy
                    .get_mut(&self.display)
                    .filter(|info| info.texture_rgba_ptr == legacy_ptr)
                {
                    info.texture_rgba_ptr = 0;
                    info.notify_render_type = None;
                    #[cfg(feature = "vram")]
                    let preserve = info.gpu_output_ptr != 0;
                    #[cfg(not(feature = "vram"))]
                    let preserve = false;
                    if !preserve {
                        legacy.remove(&self.display);
                    }
                }
            }
            if let Some(round) = failure {
                log::warn!(
                    "Selected desktop texture closed for display {}",
                    self.display
                );
                round.egress.retire();
            }
            drop(buffers);
        }
    }

    fn capture(&self, owner: &Owner) -> Option<Arc<FrameFence>> {
        let state = owner.state.lock().unwrap();
        let slot = &state.slots[self.display];
        (slot.view.as_ref()?.id == self.id).then_some(())?;
        Some(slot.capture.as_ref()?.fence.clone())
    }
}

fn close_view(id: u64, unexpected: bool) {
    let view = {
        let mut registry = views().lock().unwrap();
        registry
            .iter_mut()
            .find(|entry| entry.as_ref().is_some_and(|v| v.id == id))
            .and_then(Option::take)
    };
    if let Some(view) = view {
        view.close(unexpected);
    }
}

fn guarded<T>(default: T, action: impl FnOnce() -> T) -> T {
    catch_unwind(AssertUnwindSafe(action)).unwrap_or(default)
}

extern "C" fn will_mark(id: u64, ticket: u64) -> i32 {
    guarded(GONE, || {
        let Some(view) = find_view(id) else {
            return GONE;
        };
        let Some(owner) = view.owner.upgrade() else {
            return GONE;
        };
        let Some(fence) = view.capture(&owner) else {
            return GONE;
        };
        fence
            .with(|| {
                let mut state = owner.state.lock().unwrap();
                let slot = &mut state.slots[view.display];
                if !slot
                    .view
                    .as_ref()
                    .is_some_and(|v| v.id == id && v.eligible() && v.qualifies(fence.round.session))
                {
                    return GONE;
                }
                let Some(candidate) = slot.capture(&fence).and_then(|c| c.candidate.as_mut())
                else {
                    return GONE;
                };
                if candidate.view != Some(id)
                    || candidate.ticket != ticket
                    || !candidate.requested
                    || candidate.announced
                {
                    return GONE;
                }
                candidate.announced = true;
                if let Some(view) = slot.view.as_mut() {
                    view.selected = true;
                }
                OK
            })
            .unwrap_or(GONE)
    })
}

extern "C" fn copy_for_engine(id: u64) -> ImagePtr {
    guarded(ptr::null_mut(), || {
        let committed = (|| {
            let view = find_view(id)?;
            let owner = view.owner.upgrade()?;
            let fence = view.capture(&owner)?;
            let ticket = {
                let mut state = owner.state.lock().unwrap();
                state.slots[view.display]
                    .capture(&fence)?
                    .candidate
                    .as_ref()
                    .filter(|c| c.announced && c.view == Some(id))
                    .map(|c| c.ticket)
            };
            let (image, cleanup) = fence
                .with(|| {
                    let mut state = owner.state.lock().unwrap();
                    let slot = &mut state.slots[view.display];
                    if !slot.view.as_ref().is_some_and(|v| {
                        v.id == id && v.eligible() && v.qualifies(fence.round.session)
                    }) {
                        return None;
                    }
                    let capture = slot.capture(&fence)?;
                    if let Some(ticket) = ticket {
                        if capture.candidate.as_ref().is_some_and(|c| {
                            c.ticket == ticket && c.announced && c.view == Some(id)
                        }) {
                            let candidate = capture.candidate.take()?;
                            candidate.work.rendered();
                            let image = candidate.image.clone();
                            let previous = capture.front.replace(candidate.image);
                            let first = capture.receipt.is_none();
                            if first {
                                capture.receipt = Some(Receipt {
                                    ticket,
                                    claimed: false,
                                });
                            }
                            return Some((
                                image,
                                Some((previous, candidate.work, first.then_some(ticket))),
                            ));
                        }
                    }
                    Some((capture.front.as_ref()?.clone(), None))
                })
                .flatten()?;
            Some((view, fence, image, cleanup))
        })();
        let Some((view, fence, image, cleanup)) = committed else {
            return ptr::null_mut();
        };
        let retained = image.retain_for_engine();
        if let Some((previous, work, first)) = cleanup {
            guarded((), || {
                drop(previous);
                drop(work);
                if let Some(ticket) = first {
                    let event = serde_json::json!({
                        "name": "selected_desktop_first_image",
                        "view": view.id.to_string(),
                        "receipt": ticket.to_string(),
                        "display": view.display,
                    });
                    if !fence.round.stream.add(EventToUI::Event(event.to_string())) {
                        log::trace!("Selected desktop first image stream closed");
                    }
                }
            });
        }
        retained
    })
}

extern "C" fn view_closed(id: u64) {
    guarded((), || close_view(id, true));
}

#[no_mangle]
pub unsafe extern "C" fn rd_desktop_begin_view(uuid: *const c_char, display: u32) -> u64 {
    guarded(0, || {
        (|| {
            if uuid.is_null() {
                return None;
            }
            let id: SessionID = unsafe { CStr::from_ptr(uuid) }
                .to_str()
                .ok()?
                .parse()
                .ok()?;
            let session = sessions::get_session_by_session_id(&id)?;
            if !session.is_default()
                || !Client::may_select_desktop_recovery(&session.lc.read().unwrap())
            {
                return None;
            }
            let legacy = {
                let handlers = session.ui_handler.session_handlers.read().unwrap();
                if handlers.len() != 1 {
                    return None;
                }
                handlers.get(&id)?.renderer.clone()
            };
            session
                .ui_handler
                .desktop_render
                .begin(id, display as usize, legacy)
        })()
        .unwrap_or(0)
    })
}

#[no_mangle]
pub extern "C" fn rd_desktop_view_ready(id: u64, legacy_ptr: usize) {
    guarded((), || {
        if let Some(view) = find_view(id) {
            view.ready(legacy_ptr);
        }
    });
}

#[no_mangle]
pub extern "C" fn rd_desktop_view_size(id: u64, width: u32, height: u32) {
    guarded((), || {
        if width == 0 || height == 0 {
            return;
        }
        let Some(view) = find_view(id) else { return };
        if let Some(owner) = view.owner.upgrade() {
            view.edit(&owner, INVALID, |state| {
                let size = (width as usize, height as usize);
                state.size = Some(size);
                state.failed |= size != (WIDTH, HEIGHT);
            });
        }
    });
}

#[no_mangle]
pub extern "C" fn rd_desktop_end_view(id: u64) {
    guarded((), || close_view(id, false));
}

#[no_mangle]
pub extern "C" fn rd_desktop_view_receipt(id: u64, ticket: u64, claim: i32) -> i32 {
    guarded(0, || {
        let Some(view) = find_view(id) else { return 0 };
        let Some(owner) = view.owner.upgrade() else {
            return 0;
        };
        if ticket == 0 {
            let state = owner.state.lock().unwrap();
            return i32::from(state.slots[view.display].view.as_ref().is_some_and(|v| {
                v.id == id
                    && (v.selected
                        || state
                            .round
                            .as_ref()
                            .is_some_and(|r| !r.failing() && v.qualifies(r.session)))
            }));
        }
        let Some(fence) = view.capture(&owner) else {
            return 0;
        };
        fence
            .with(|| {
                let mut state = owner.state.lock().unwrap();
                let slot = &mut state.slots[view.display];
                if !slot
                    .view
                    .as_ref()
                    .is_some_and(|v| v.id == id && v.eligible() && v.qualifies(fence.round.session))
                {
                    return 0;
                }
                let Some(receipt) = slot.capture(&fence).and_then(|c| c.receipt.as_mut()) else {
                    return 0;
                };
                i32::from(receipt.accept(ticket, claim != 0))
            })
            .unwrap_or(0)
    })
}

#[cfg(test)]
mod tests {
    use super::Receipt;

    #[test]
    fn first_image_receipt_requires_the_original_ticket_and_one_claim() {
        let mut receipt = Receipt {
            ticket: 42,
            claimed: false,
        };
        assert!(!receipt.accept(41, true));
        assert!(!receipt.accept(42, false));
        assert!(receipt.accept(42, true));
        assert!(!receipt.accept(42, true));
        assert!(!receipt.accept(41, false));
        assert!(receipt.accept(42, false));
    }
}
