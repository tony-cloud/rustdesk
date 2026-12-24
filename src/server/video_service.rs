// 24FPS (actually 23.976FPS) is what video professionals ages ago determined to be the
// slowest playback rate that still looks smooth enough to feel real.
// Our eyes can see a slight difference and even though 30FPS actually shows
// more information and is more realistic.
// 60FPS is commonly used in game, teamviewer 12 support this for video editing user.

// how to capture with mouse cursor:
// https://docs.microsoft.com/zh-cn/windows/win32/direct3ddxgi/desktop-dup-api?redirectedfrom=MSDN

// RECORD: The following Project has implemented audio capture, hardware codec and mouse cursor drawn.
// https://github.com/PHZ76/DesktopSharing

// dxgi memory leak issue
// https://stackoverflow.com/questions/47801238/memory-leak-in-creating-direct2d-device
// but per my test, it is more related to AcquireNextFrame,
// https://forums.developer.nvidia.com/t/dxgi-outputduplication-memory-leak-when-using-nv-but-not-amd-drivers/108582

// to-do:
// https://slhck.info/video/2017/03/01/rate-control.html

use super::{display_service::check_display_changed, service::ServiceTmpl, video_qos::VideoQoS, *};
#[cfg(target_os = "linux")]
use crate::common::SimpleCallOnReturn;
#[cfg(target_os = "linux")]
use crate::platform::linux::is_x11;
use crate::privacy_mode::{get_privacy_mode_conn_id, INVALID_PRIVACY_MODE_CONN_ID};
#[cfg(windows)]
use crate::{
    platform::windows::is_process_consent_running,
    privacy_mode::{is_current_privacy_mode_impl, PRIVACY_MODE_IMPL_WIN_MAG},
    ui_interface::is_installed,
};
use hbb_common::{
    anyhow::anyhow,
    config,
    tokio::sync::{
        mpsc::{unbounded_channel, UnboundedReceiver, UnboundedSender},
        Mutex as TokioMutex,
    },
};
#[cfg(feature = "hwcodec")]
use scrap::hwcodec::{HwRamEncoder, HwRamEncoderConfig};
#[cfg(all(feature = "rkmpp", target_os = "linux", target_arch = "aarch64"))]
use scrap::hwcodec::{rkmpp_codec_format, RkmppEncodeError};
#[cfg(feature = "vram")]
use scrap::vram::{VRamEncoder, VRamEncoderConfig};
#[cfg(not(windows))]
use scrap::Capturer;
use scrap::{
    aom::AomEncoderConfig,
    codec::{Encoder, EncoderCfg},
    record::{Recorder, RecorderContext},
    vpxcodec::{VpxEncoderConfig, VpxVideoCodecId},
    CodecFormat, Display, EncodeInput, TraitCapturer, TraitPixelBuffer,
};
#[cfg(windows)]
use std::io::ErrorKind::ConnectionReset;
#[cfg(windows)]
use std::sync::Once;
use std::{
    collections::HashSet,
    io::ErrorKind::WouldBlock,
    ops::{Deref, DerefMut},
    time::{self, Duration, Instant},
};

pub const OPTION_REFRESH: &'static str = "refresh";

#[cfg(all(
    feature = "transport-v1",
    any(windows, target_os = "linux", target_os = "macos")
))]
pub(super) mod desktop_v1;
mod static_refresh;
#[cfg(all(feature = "rkmpp", target_os = "linux", target_arch = "aarch64"))]
mod rkmpp;

#[cfg(windows)]
const DXGI_RECOVERY_LIMIT: usize = 3;
#[cfg(windows)]
const DXGI_RECOVERY_WINDOW: Duration = Duration::from_secs(10);
#[cfg(windows)]
const DXGI_RECOVERY_FRAME_GRACE: Duration = Duration::from_secs(2);

#[cfg(windows)]
struct DxgiRecoveryState {
    attempts: usize,
    window_started: Option<Instant>,
    restart_pending: bool,
    fallback_pending: bool,
}

#[cfg(windows)]
impl DxgiRecoveryState {
    fn new() -> Self {
        Self {
            attempts: 0,
            window_started: None,
            restart_pending: false,
            fallback_pending: false,
        }
    }

    fn next_attempt(&mut self) -> Option<usize> {
        if self
            .window_started
            .map(|started| started.elapsed() > DXGI_RECOVERY_WINDOW)
            .unwrap_or(true)
        {
            self.attempts = 0;
            self.window_started = Some(Instant::now());
        }
        if self.attempts >= DXGI_RECOVERY_LIMIT {
            self.fallback_pending = true;
            return None;
        }
        self.attempts += 1;
        self.restart_pending = true;
        Some(self.attempts)
    }

    fn take_restart_pending(&mut self) -> bool {
        std::mem::take(&mut self.restart_pending)
    }

    fn take_fallback_pending(&mut self) -> bool {
        std::mem::take(&mut self.fallback_pending)
    }
}

type FrameFetchedNotifierSender = UnboundedSender<(i32, Option<Instant>)>;
type FrameFetchedNotifierReceiver = Arc<TokioMutex<UnboundedReceiver<(i32, Option<Instant>)>>>;

lazy_static::lazy_static! {
    static ref FRAME_FETCHED_NOTIFIERS: Mutex<HashMap<usize, (FrameFetchedNotifierSender, FrameFetchedNotifierReceiver)>> = Mutex::new(HashMap::default());

    // display_idx -> set of conn id.
    // Used to record which connections need to be notified when
    // 1. A new frame is received from a web client.
    //   Because web client does not send the display index in message `VideoReceived`.
    // 2. The client is closing.
    static ref DISPLAY_CONN_IDS: Arc<Mutex<HashMap<usize, HashSet<i32>>>> = Default::default();
    pub static ref VIDEO_QOS: Arc<Mutex<VideoQoS>> = Default::default();
    pub static ref IS_UAC_RUNNING: Arc<Mutex<bool>> = Default::default();
    pub static ref IS_FOREGROUND_WINDOW_ELEVATED: Arc<Mutex<bool>> = Default::default();
    static ref SCREENSHOTS: Mutex<HashMap<(VideoSource, usize), Screenshot>> = Default::default();
}

struct Screenshot {
    sid: String,
    tx: Sender,
    restore_vram: bool,
}

#[inline]
pub fn notify_video_frame_fetched(display_idx: usize, conn_id: i32, frame_tm: Option<Instant>) {
    if let Some(notifier) = FRAME_FETCHED_NOTIFIERS.lock().unwrap().get(&display_idx) {
        notifier.0.send((conn_id, frame_tm)).ok();
    }
}

#[inline]
pub fn notify_video_frame_fetched_by_conn_id(conn_id: i32, frame_tm: Option<Instant>) {
    let vec_display_idx: Vec<usize> = {
        let display_conn_ids = DISPLAY_CONN_IDS.lock().unwrap();
        display_conn_ids
            .iter()
            .filter_map(|(display_idx, conn_ids)| {
                if conn_ids.contains(&conn_id) {
                    Some(*display_idx)
                } else {
                    None
                }
            })
            .collect()
    };
    let notifiers = FRAME_FETCHED_NOTIFIERS.lock().unwrap();
    for display_idx in vec_display_idx {
        if let Some(notifier) = notifiers.get(&display_idx) {
            notifier.0.send((conn_id, frame_tm)).ok();
        }
    }
}

struct VideoFrameController {
    display_idx: usize,
    cur: Instant,
    send_conn_ids: HashSet<i32>,
}

impl VideoFrameController {
    fn new(display_idx: usize) -> Self {
        Self {
            display_idx,
            cur: Instant::now(),
            send_conn_ids: HashSet::new(),
        }
    }

    fn reset(&mut self) {
        self.send_conn_ids.clear();
    }

    fn set_send(&mut self, tm: Instant, conn_ids: HashSet<i32>) {
        if !conn_ids.is_empty() {
            self.cur = tm;
            self.send_conn_ids = conn_ids;
            DISPLAY_CONN_IDS
                .lock()
                .unwrap()
                .insert(self.display_idx, self.send_conn_ids.clone());
        }
    }

    #[tokio::main(flavor = "current_thread")]
    async fn try_wait_next(&mut self, fetched_conn_ids: &mut HashSet<i32>, timeout_millis: u64) {
        if self.send_conn_ids.is_empty() {
            return;
        }

        let timeout_dur = Duration::from_millis(timeout_millis as u64);
        let receiver = {
            match FRAME_FETCHED_NOTIFIERS
                .lock()
                .unwrap()
                .get(&self.display_idx)
            {
                Some(notifier) => notifier.1.clone(),
                None => {
                    return;
                }
            }
        };
        let mut receiver_guard = receiver.lock().await;
        match tokio::time::timeout(timeout_dur, receiver_guard.recv()).await {
            Err(_) => {
                // break if timeout
                // log::error!("blocking wait frame receiving timeout {}", timeout_millis);
            }
            Ok(Some((id, instant))) => {
                if let Some(tm) = instant {
                    log::trace!("Channel recv latency: {}", tm.elapsed().as_secs_f32());
                }
                fetched_conn_ids.insert(id);
            }
            Ok(None) => {
                // this branch would never be reached
            }
        }
        while !receiver_guard.is_empty() {
            if let Some((id, instant)) = receiver_guard.recv().await {
                if let Some(tm) = instant {
                    log::trace!("Channel recv latency: {}", tm.elapsed().as_secs_f32());
                }
                fetched_conn_ids.insert(id);
            }
        }
    }
}

#[derive(Clone, Copy, Debug, Hash, PartialEq, Eq)]
pub enum VideoSource {
    Monitor,
    Camera,
    #[cfg(target_os = "linux")]
    HardwareKvm,
}

impl VideoSource {
    pub fn service_name_prefix(&self) -> &'static str {
        match self {
            VideoSource::Monitor => "monitor",
            VideoSource::Camera => "camera",
            #[cfg(target_os = "linux")]
            VideoSource::HardwareKvm => "hardware_kvm",
        }
    }

    pub fn is_monitor(&self) -> bool {
        matches!(self, VideoSource::Monitor)
    }

    pub fn is_camera(&self) -> bool {
        matches!(self, VideoSource::Camera)
    }

    pub fn frame_feedback_key(self, display: usize) -> usize {
        #[cfg(target_os = "linux")]
        if self == VideoSource::HardwareKvm {
            return super::hardware_kvm::frame_key(display);
        }
        display
    }

    fn is_hardware_kvm(self) -> bool {
        #[cfg(target_os = "linux")]
        return self == VideoSource::HardwareKvm;
        #[cfg(not(target_os = "linux"))]
        false
    }
}

#[derive(Clone)]
pub struct VideoService {
    sp: GenericService,
    idx: usize,
    source: VideoSource,
    #[cfg(windows)]
    dxgi_recovery_state: Arc<Mutex<DxgiRecoveryState>>,
}

impl Deref for VideoService {
    type Target = ServiceTmpl<ConnInner>;

    fn deref(&self) -> &Self::Target {
        &self.sp
    }
}

impl DerefMut for VideoService {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.sp
    }
}

pub fn get_service_name(source: VideoSource, idx: usize) -> String {
    format!("{}{}", source.service_name_prefix(), idx)
}

pub fn new(source: VideoSource, idx: usize) -> GenericService {
    if !source.is_hardware_kvm() {
        let _ = FRAME_FETCHED_NOTIFIERS
            .lock()
            .unwrap()
            .entry(idx)
            .or_insert_with(|| {
                let (tx, rx) = unbounded_channel();
                (tx, Arc::new(TokioMutex::new(rx)))
            });
    }
    let vs = VideoService {
        sp: GenericService::new(get_service_name(source, idx), true),
        idx,
        source,
        #[cfg(windows)]
        dxgi_recovery_state: Arc::new(Mutex::new(DxgiRecoveryState::new())),
    };
    #[cfg(all(feature = "rkmpp", target_os = "linux", target_arch = "aarch64"))]
    {
        let mut failures = rkmpp::EncoderFailures::default();
        GenericService::run(&vs, move |vs| run(vs, &mut failures));
    }
    #[cfg(not(all(feature = "rkmpp", target_os = "linux", target_arch = "aarch64")))]
    GenericService::run(&vs, run);
    vs.sp
}

// Capturer object is expensive, avoiding to create it frequently.
fn create_capturer(
    privacy_mode_id: i32,
    display: Display,
    _current: usize,
    _portable_service_running: bool,
) -> ResultType<Box<dyn TraitCapturer>> {
    #[cfg(not(windows))]
    let c: Option<Box<dyn TraitCapturer>> = None;
    #[cfg(windows)]
    let mut c: Option<Box<dyn TraitCapturer>> = None;
    if privacy_mode_id > 0 {
        #[cfg(windows)]
        {
            // Windows Mode 1 can cover every local monitor with overlay windows,
            // but the legacy magnifier capture backend is still single-monitor
            // constrained. Keep display-switch gating aligned with that backend
            // limit, not just the overlay coverage.
            if let Some(c1) = crate::privacy_mode::win_mag::create_capturer(
                privacy_mode_id,
                display.origin(),
                display.width(),
                display.height(),
            )? {
                c = Some(Box::new(c1));
            }
        }
    }

    match c {
        Some(c1) => return Ok(c1),
        None => {
            #[cfg(windows)]
            {
                log::debug!("Create capturer dxgi|gdi");
                return crate::portable_service::client::create_capturer(
                    _current,
                    display,
                    _portable_service_running,
                );
            }
            #[cfg(not(windows))]
            {
                log::debug!("Create capturer from scrap");
                return Ok(Box::new(
                    Capturer::new(display).with_context(|| "Failed to create capturer")?,
                ));
            }
        }
    };
}

// This function works on privacy mode. Windows only for now.
pub fn test_create_capturer(
    privacy_mode_id: i32,
    display_idx: usize,
    timeout_millis: u64,
) -> String {
    let test_begin = Instant::now();
    loop {
        let err = match Display::all() {
            Ok(mut displays) => {
                if displays.len() <= display_idx {
                    anyhow!(
                        "Failed to get display {}, the displays' count is {}",
                        display_idx,
                        displays.len()
                    )
                } else {
                    let display = displays.remove(display_idx);
                    match create_capturer(privacy_mode_id, display, display_idx, false) {
                        Ok(_) => return "".to_owned(),
                        Err(e) => e,
                    }
                }
            }
            Err(e) => e.into(),
        };
        if test_begin.elapsed().as_millis() >= timeout_millis as _ {
            return err.to_string();
        }
        std::thread::sleep(Duration::from_millis(300));
    }
}

// Note: This function is extremely expensive, do not call it frequently.
#[cfg(windows)]
fn check_uac_switch(privacy_mode_id: i32, capturer_privacy_mode_id: i32) -> ResultType<()> {
    if capturer_privacy_mode_id != INVALID_PRIVACY_MODE_CONN_ID
        && is_current_privacy_mode_impl(PRIVACY_MODE_IMPL_WIN_MAG)
    {
        if !is_installed() {
            if privacy_mode_id != capturer_privacy_mode_id {
                if !is_process_consent_running()? {
                    bail!("consent.exe is not running");
                }
            }
            if is_process_consent_running()? {
                bail!("consent.exe is running");
            }
        }
    }
    Ok(())
}

pub(super) struct CapturerInfo {
    pub origin: (i32, i32),
    pub width: usize,
    pub height: usize,
    pub ndisplay: usize,
    pub current: usize,
    pub privacy_mode_id: i32,
    pub _capturer_privacy_mode_id: i32,
    pub capturer: Box<dyn TraitCapturer>,
    #[cfg(all(feature = "transport-v1", target_os = "macos"))]
    desktop_identity: Option<desktop_v1::SourceIdentity>,
}

impl Deref for CapturerInfo {
    type Target = Box<dyn TraitCapturer>;

    fn deref(&self) -> &Self::Target {
        &self.capturer
    }
}

impl DerefMut for CapturerInfo {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.capturer
    }
}

fn get_capturer_monitor(
    current: usize,
    portable_service_running: bool,
) -> ResultType<CapturerInfo> {
    #[cfg(target_os = "linux")]
    {
        if !is_x11() {
            return super::wayland::get_capturer_for_display(current);
        }
    }

    let mut displays = Display::all()?;
    let ndisplay = displays.len();
    if ndisplay <= current {
        bail!(
            "Failed to get display {}, displays len: {}",
            current,
            ndisplay
        );
    }

    let display = displays.remove(current);

    #[cfg(target_os = "linux")]
    if let Display::X11(inner) = &display {
        if let Err(err) = inner.get_shm_status() {
            log::warn!(
                "MIT-SHM extension not working properly on select X11 server: {:?}",
                err
            );
        }
    }

    let (origin, width, height) = (display.origin(), display.width(), display.height());
    let name = display.name();
    log::debug!(
        "#displays={}, current={}, origin: {:?}, width={}, height={}, cpus={}/{}, name:{}",
        ndisplay,
        current,
        &origin,
        width,
        height,
        num_cpus::get_physical(),
        num_cpus::get(),
        &name,
    );

    let privacy_mode_id = get_privacy_mode_conn_id().unwrap_or(INVALID_PRIVACY_MODE_CONN_ID);
    #[cfg(not(windows))]
    let capturer_privacy_mode_id = privacy_mode_id;
    #[cfg(windows)]
    let mut capturer_privacy_mode_id = privacy_mode_id;
    #[cfg(windows)]
    {
        if capturer_privacy_mode_id != INVALID_PRIVACY_MODE_CONN_ID
            && is_current_privacy_mode_impl(PRIVACY_MODE_IMPL_WIN_MAG)
        {
            if !is_installed() {
                if is_process_consent_running()? {
                    capturer_privacy_mode_id = INVALID_PRIVACY_MODE_CONN_ID;
                }
            }
        }
    }
    log::debug!(
        "Try create capturer with capturer privacy mode id {}",
        capturer_privacy_mode_id,
    );

    if privacy_mode_id != INVALID_PRIVACY_MODE_CONN_ID {
        if privacy_mode_id != capturer_privacy_mode_id {
            log::info!("In privacy mode, but show UAC prompt window for now");
        } else {
            log::info!("In privacy mode, the peer side cannot watch the screen");
        }
    }
    let capturer = create_capturer(
        capturer_privacy_mode_id,
        display,
        current,
        portable_service_running,
    )?;
    Ok(CapturerInfo {
        origin,
        width,
        height,
        ndisplay,
        current,
        privacy_mode_id,
        _capturer_privacy_mode_id: capturer_privacy_mode_id,
        capturer,
        #[cfg(all(feature = "transport-v1", target_os = "macos"))]
        desktop_identity: Some(desktop_v1::SourceIdentity {
            name,
            origin,
            size: (width, height),
        }),
    })
}

fn get_capturer_camera(current: usize) -> ResultType<CapturerInfo> {
    let cameras = camera::Cameras::get_sync_cameras();
    let ncamera = cameras.len();
    if ncamera <= current {
        bail!("Failed to get camera {}, cameras len: {}", current, ncamera,);
    }
    let Some(camera) = cameras.get(current) else {
        bail!(
            "Camera of index {} doesn't exist or platform not supported",
            current
        );
    };
    let capturer = camera::Cameras::get_capturer(current)?;
    let (width, height) = (camera.width as usize, camera.height as usize);
    let origin = (camera.x as i32, camera.y as i32);
    let name = &camera.name;
    let privacy_mode_id = get_privacy_mode_conn_id().unwrap_or(INVALID_PRIVACY_MODE_CONN_ID);
    let _capturer_privacy_mode_id = privacy_mode_id;
    log::debug!(
        "#cameras={}, current={}, origin: {:?}, width={}, height={}, cpus={}/{}, name:{}",
        ncamera,
        current,
        &origin,
        width,
        height,
        num_cpus::get_physical(),
        num_cpus::get(),
        name,
    );
    return Ok(CapturerInfo {
        origin,
        width,
        height,
        ndisplay: ncamera,
        current,
        privacy_mode_id,
        _capturer_privacy_mode_id: privacy_mode_id,
        capturer,
        #[cfg(all(feature = "transport-v1", target_os = "macos"))]
        desktop_identity: None,
    });
}
fn get_capturer(
    source: VideoSource,
    current: usize,
    portable_service_running: bool,
) -> ResultType<CapturerInfo> {
    match source {
        VideoSource::Monitor => get_capturer_monitor(current, portable_service_running),
        VideoSource::Camera => get_capturer_camera(current),
        #[cfg(target_os = "linux")]
        VideoSource::HardwareKvm => super::hardware_kvm::capturer_info(current),
    }
}

fn run(
    vs: VideoService,
    #[cfg(all(feature = "rkmpp", target_os = "linux", target_arch = "aarch64"))]
    rkmpp_failures: &mut rkmpp::EncoderFailures,
) -> ResultType<()> {
    let frame_key = vs.source.frame_feedback_key(vs.idx);
    #[cfg(target_os = "linux")]
    if vs.source.is_hardware_kvm() {
        FRAME_FETCHED_NOTIFIERS.lock().unwrap().entry(frame_key).or_insert_with(|| {
            let (tx, rx) = unbounded_channel();
            (tx, Arc::new(TokioMutex::new(rx)))
        });
    }
    let mut _raii = Raii::new(frame_key, vs.sp.name());
    // Wayland only support one video capturer for now. It is ok to call ensure_inited() here.
    //
    // ensure_inited() is needed because clear() may be called.
    // to-do: wayland ensure_inited should pass current display index.
    // But for now, we do not support multi-screen capture on wayland.
    #[cfg(target_os = "linux")]
    let _wayland_call_on_ret = if !vs.source.is_hardware_kvm() {
        super::wayland::ensure_inited()?;
        // Increment active display count when starting
        let _display_count = super::wayland::increment_active_display_count();

        Some(SimpleCallOnReturn {
            b: true,
            f: Box::new(|| {
                // Decrement active display count and only clear if this was the last display
                let remaining_count = super::wayland::decrement_active_display_count();
                if remaining_count == 0 {
                    super::wayland::clear();
                }
            }),
        })
    } else {
        None
    };

    #[cfg(windows)]
    let last_portable_service_running = crate::portable_service::client::running();
    #[cfg(not(windows))]
    let last_portable_service_running = false;

    let display_idx = if vs.source.is_hardware_kvm() { 0 } else { vs.idx };
    #[cfg(windows)]
    let dxgi_recovery_state = vs.dxgi_recovery_state.clone();
    let sp = vs.sp;
    let capturer = get_capturer(vs.source, vs.idx, last_portable_service_running);
    #[cfg(all(
        feature = "transport-v1",
        any(windows, target_os = "linux", target_os = "macos")
    ))]
    if vs.source.is_monitor() && capturer.is_err() {
        if let Ok(display) = i32::try_from(display_idx) {
            sp.desktop_video_audience(display, true, None)
                .retire_wrong_source();
        }
    }
    let mut c = capturer?;
    #[cfg(windows)]
    // ACCESS_LOST marks the next successful capturer creation as a recovery. This timestamp is
    // consumed once and temporarily holds off the normal WouldBlock-to-GDI fallback, giving the
    // replacement DXGI capturer time to produce its first frame. Normal startup is unaffected.
    let dxgi_recovery_started = dxgi_recovery_state
        .lock()
        .unwrap()
        .take_restart_pending()
        .then(Instant::now);
    #[cfg(windows)]
    if dxgi_recovery_state.lock().unwrap().take_fallback_pending() {
        c.set_gdi();
        log::info!("dxgi recovery exhausted, fall back to gdi");
    }
    #[cfg(windows)]
    if !scrap::codec::enable_directx_capture() && !c.is_gdi() {
        log::info!("disable dxgi with option, fall back to gdi");
        c.set_gdi();
    }
    let mut video_qos = VIDEO_QOS.lock().unwrap();
    let mut spf = video_qos.spf();
    let mut quality = video_qos.ratio();
    let record_incoming = !vs.source.is_hardware_kvm()
        && Config::get_bool_option(base::config::keys::OPTION_ALLOW_AUTO_RECORD_INCOMING);
    let client_record = !vs.source.is_hardware_kvm() && video_qos.record();
    drop(video_qos);
    #[cfg(all(feature = "rkmpp", target_os = "linux", target_arch = "aarch64"))]
    let mut rkmpp_fallback = {
        let requested = Encoder::negotiated_codec();
        rkmpp_failures.selected_codec(&sp, requested) != requested
    };
    #[cfg(all(
        feature = "transport-v1",
        any(windows, target_os = "linux", target_os = "macos")
    ))]
    let mut desktop_capture = None;
    let (mut encoder, encoder_cfg, codec_format, use_i444, recorder) = match setup_encoder(
        &c,
        &sp,
        quality,
        client_record,
        record_incoming,
        last_portable_service_running,
        vs.source,
        display_idx,
        #[cfg(all(
            feature = "transport-v1",
            any(windows, target_os = "linux", target_os = "macos")
        ))]
        (spf, &mut desktop_capture),
        #[cfg(all(feature = "rkmpp", target_os = "linux", target_arch = "aarch64"))]
        rkmpp_fallback,
    ) {
        Ok(result) => result,
        #[cfg(all(
            feature = "transport-v1",
            any(windows, target_os = "linux", target_os = "macos")
        ))]
        Err(err) if err.is::<desktop_v1::SetupFailed>() => return Err(err),
        Err(err) => {
            log::error!("Failed to create encoder: {err:?}, fallback to VP9");
            let update_global_codec = true;
            #[cfg(all(feature = "rkmpp", target_os = "linux", target_arch = "aarch64"))]
            let update_global_codec = if let Some(RkmppEncodeError::Failed(codec)) =
                err.downcast_ref::<RkmppEncodeError>()
            {
                rkmpp_failures.record(&sp, *codec);
                let requested = Encoder::negotiated_codec();
                rkmpp_fallback = rkmpp_failures.selected_codec(&sp, requested) != requested;
                false
            } else {
                update_global_codec && !rkmpp_fallback
            };
            if update_global_codec {
                Encoder::set_fallback(&EncoderCfg::VPX(VpxEncoderConfig {
                    width: c.width as _,
                    height: c.height as _,
                    quality,
                    codec: VpxVideoCodecId::VP9,
                    keyframe_interval: None,
                }));
            }
            setup_encoder(
                &c,
                &sp,
                quality,
                client_record,
                record_incoming,
                last_portable_service_running,
                vs.source,
                display_idx,
                #[cfg(all(
                    feature = "transport-v1",
                    any(windows, target_os = "linux", target_os = "macos")
                ))]
                (spf, &mut desktop_capture),
                #[cfg(all(feature = "rkmpp", target_os = "linux", target_arch = "aarch64"))]
                rkmpp_fallback,
            )?
        }
    };
    #[cfg(all(feature = "rkmpp", target_os = "linux", target_arch = "aarch64"))]
    let rkmpp_encoder = matches!(&encoder_cfg, EncoderCfg::HWRAM(hw) if rkmpp_codec_format(&hw.name).is_some());
    #[cfg(feature = "vram")]
    c.set_output_texture(encoder.input_texture());
    #[cfg(target_os = "android")]
    if vs.source.is_monitor() {
        if let Err(e) = check_change_scale(encoder.is_hardware()) {
            try_broadcast_display_changed(&sp, display_idx, &c, true).ok();
            bail!(e);
        }
    }
    #[cfg(windows)]
    if vs.source.is_monitor() {
        announce_privacy_mode_display(&sp, display_idx, &c)?;
    }
    {
        let mut video_qos = VIDEO_QOS.lock().unwrap();
        video_qos.store_bitrate(encoder.bitrate());
        video_qos.set_support_changing_quality(&sp.name(), encoder.support_changing_quality());
        video_qos.set_hardware_encoding(&sp.name(), encoder.is_hardware());
    }
    log::info!("initial quality: {quality:?}");

    if sp.is_option_true(OPTION_REFRESH) {
        sp.set_option_bool(OPTION_REFRESH, false);
    }

    let mut frame_controller = VideoFrameController::new(frame_key);

    let start = time::Instant::now();
    let mut last_check_displays = time::Instant::now();
    #[cfg(windows)]
    let mut try_gdi = 1;
    #[cfg(windows)]
    log::info!("gdi: {}", c.is_gdi());
    #[cfg(windows)]
    start_uac_elevation_check();

    #[cfg(target_os = "linux")]
    let mut would_block_count = 0u32;
    let mut yuv = Vec::new();
    let mut mid_data = Vec::new();
    let mut repeat_encode_counter = 0;
    let repeat_encode_max = 10;
    let mut encode_fail_counter = 0;
    let mut first_frame = true;
    // Set once the encoder emits its first packet; until then it may legitimately return nothing.
    let mut encoder_warmed_up = false;
    let capture_width = c.width;
    let capture_height = c.height;
    let mut static_refresh = static_refresh::StaticRefresh::new(
        vs.source,
        codec_format,
        &encoder_cfg,
        &sp,
        &recorder,
        display_idx,
        capture_width,
        capture_height,
    );
    #[cfg(all(
        feature = "transport-v1",
        any(windows, target_os = "linux", target_os = "macos")
    ))]
    {
        static_refresh.desktop_capture = desktop_capture.as_ref();
    }
    let (mut second_instant, mut send_counter) = (Instant::now(), 0);

    while sp.ok() {
        #[cfg(windows)]
        check_uac_switch(c.privacy_mode_id, c._capturer_privacy_mode_id)?;
        check_qos(
            &mut encoder,
            &mut quality,
            &mut spf,
            client_record,
            &mut send_counter,
            &mut second_instant,
            &sp.name(),
            #[cfg(all(feature = "rkmpp", target_os = "linux", target_arch = "aarch64"))]
            rkmpp_encoder,
        )?;
        // On macOS, a refresh here would destroy a hardware encoder that has been fed a frame but
        // not yet produced its first packet, restarting the warm-up forever. Defer until it has;
        // one that never does is still switched away from by max_fail_times in handle_one_frame.
        if sp.is_option_true(OPTION_REFRESH)
            && refresh_allowed(first_frame, encoder_warmed_up, encoder.latency_free())
        {
            if vs.source.is_monitor() {
                let _ = try_broadcast_display_changed(&sp, display_idx, &c, true);
            }
            log::info!("switch to refresh");
            bail!("SWITCH");
        }
        let selected_codec = Encoder::negotiated_codec();
        #[cfg(all(feature = "rkmpp", target_os = "linux", target_arch = "aarch64"))]
        let selected_codec = rkmpp_failures.selected_codec(&sp, selected_codec);
        if codec_format != selected_codec {
            log::info!(
                "switch due to codec changed, {:?} -> {:?}",
                codec_format,
                selected_codec
            );
            bail!("SWITCH");
        }
        #[cfg(windows)]
        if last_portable_service_running != crate::portable_service::client::running() {
            log::info!("switch due to portable service running changed");
            bail!("SWITCH");
        }
        if Encoder::use_i444(&encoder_cfg) != use_i444 {
            log::info!("switch due to i444 changed");
            bail!("SWITCH");
        }
        #[cfg(all(windows, feature = "vram"))]
        if c.is_gdi() && encoder.input_texture() {
            log::info!("changed to gdi when using vram");
            VRamEncoder::set_fallback_gdi(sp.name(), true);
            bail!("SWITCH");
        }
        if vs.source.is_monitor() {
            check_privacy_mode_changed(&sp, display_idx, &c)?;
        }
        #[cfg(windows)]
        {
            if crate::platform::windows::desktop_changed()
                && !crate::portable_service::client::running()
            {
                bail!("Desktop changed");
            }
        }
        let now = time::Instant::now();
        if vs.source.is_monitor() && last_check_displays.elapsed().as_millis() > 1000 {
            last_check_displays = now;
            // This check may be redundant, but it is better to be safe.
            // The previous check in `sp.is_option_true(OPTION_REFRESH)` block may be enough.
            try_broadcast_display_changed(&sp, display_idx, &c, false)?;
        }

        frame_controller.reset();

        let time = now - start;
        let ms = (time.as_secs() * 1000 + time.subsec_millis() as u64) as i64;
        let res = match c.frame(spf) {
            Ok(frame) => {
                repeat_encode_counter = 0;
                if frame.valid() {
                    #[cfg(all(
                        feature = "transport-v1",
                        any(windows, target_os = "linux", target_os = "macos")
                    ))]
                    if let Some(capture) = desktop_capture.as_ref() {
                        let size = match &frame {
                            scrap::Frame::PixelBuffer(pixels) => {
                                Some((pixels.width(), pixels.height()))
                            }
                            _ => None,
                        };
                        capture.check_raw_size(&sp, &recorder, size)?;
                    }
                    let screenshot_key = (vs.source, display_idx);
                    let screenshot = SCREENSHOTS.lock().unwrap().remove(&screenshot_key);
                    if let Some(mut screenshot) = screenshot {
                        let restore_vram = screenshot.restore_vram;
                        let (msg, w, h, data) = match &frame {
                            scrap::Frame::PixelBuffer(f) => match get_rgba_from_pixelbuf(f) {
                                Ok(rgba) => ("".to_owned(), f.width(), f.height(), rgba),
                                Err(e) => {
                                    let serr = e.to_string();
                                    log::error!(
                                        "Failed to convert the pix format into rgba, {}",
                                        &serr
                                    );
                                    (format!("Convert pixfmt: {}", serr), 0, 0, vec![])
                                }
                            },
                            scrap::Frame::Texture(_) => {
                                if restore_vram {
                                    // Already set one time, just ignore to break infinite loop.
                                    // Though it's unreachable, this branch is kept to avoid infinite loop.
                                    (
                                        "Please change codec and try again.".to_owned(),
                                        0,
                                        0,
                                        vec![],
                                    )
                                } else {
                                    #[cfg(all(windows, feature = "vram"))]
                                    VRamEncoder::set_not_use(sp.name(), true);
                                    screenshot.restore_vram = true;
                                    SCREENSHOTS
                                        .lock()
                                        .unwrap()
                                        .insert(screenshot_key, screenshot);
                                    _raii.try_vram = false;
                                    bail!("SWITCH");
                                }
                            }
                        };
                        std::thread::spawn(move || {
                            handle_screenshot(screenshot, msg, w, h, data);
                        });
                        if restore_vram {
                            bail!("SWITCH");
                        }
                    }

                    let frame = frame.to(encoder.yuvfmt(), &mut yuv, &mut mid_data)?;
                    static_refresh.on_frame(&frame);
                    let result = handle_capture_frame(
                        display_idx,
                        &sp,
                        frame,
                        ms,
                        &mut encoder,
                        recorder.clone(),
                        &mut encode_fail_counter,
                        &mut first_frame,
                        &mut encoder_warmed_up,
                        capture_width,
                        capture_height,
                        #[cfg(all(
                            feature = "transport-v1",
                            any(windows, target_os = "linux", target_os = "macos")
                        ))]
                        desktop_capture.as_ref().map(|capture| (capture, spf)),
                    );
                    #[cfg(all(feature = "rkmpp", target_os = "linux", target_arch = "aarch64"))]
                    let result = rkmpp_failures.record_error(&sp, result);
                    let result = result?;
                    static_refresh.on_frame_encoded(&result);
                    frame_controller.set_send(now, result.send_conn_ids);
                    send_counter += 1;
                }
                #[cfg(windows)]
                {
                    #[cfg(feature = "vram")]
                    if try_gdi == 1 && !c.is_gdi() {
                        VRamEncoder::set_fallback_gdi(sp.name(), false);
                    }
                    try_gdi = 0;
                }
                Ok(())
            }
            Err(err) => Err(err),
        };

        match res {
            Err(ref e) if e.kind() == WouldBlock => {
                #[cfg(windows)]
                if dxgi_recovery_started
                    .map(|started| started.elapsed() >= DXGI_RECOVERY_FRAME_GRACE)
                    .unwrap_or(true)
                {
                    if try_gdi > 0 && !c.is_gdi() {
                        if try_gdi > 3 {
                            c.set_gdi();
                            try_gdi = 0;
                            log::info!("No image, fall back to gdi");
                        }
                        try_gdi += 1;
                    }
                }
                #[cfg(target_os = "linux")]
                {
                    would_block_count += 1;
                    if !vs.source.is_hardware_kvm() && !is_x11() {
                        if would_block_count >= 100 {
                            // to-do: Unknown reason for WouldBlock 100 times (seconds = 100 * 1 / fps)
                            // https://github.com/rustdesk/rustdesk/blob/63e6b2f8ab51743e77a151e2b7ff18816f5fa2fb/libs/scrap/src/common/wayland.rs#L81
                            //
                            // Do not reset the capturer for now, as it will cause the prompt to show every few minutes.
                            // https://github.com/rustdesk/rustdesk/issues/4276
                            //
                            // super::wayland::clear();
                            // bail!("Wayland capturer none 100 times, try restart capture");
                        }
                    }
                }
                if !encoder.latency_free() && yuv.len() > 0 {
                    // yun.len() > 0 means the frame is not texture.
                    if repeat_encode_counter < repeat_encode_max {
                        repeat_encode_counter += 1;
                        let result = handle_capture_frame(
                            display_idx,
                            &sp,
                            EncodeInput::YUV(&yuv),
                            ms,
                            &mut encoder,
                            recorder.clone(),
                            &mut encode_fail_counter,
                            &mut first_frame,
                            &mut encoder_warmed_up,
                            capture_width,
                            capture_height,
                            #[cfg(all(
                                feature = "transport-v1",
                                any(windows, target_os = "linux", target_os = "macos")
                            ))]
                            desktop_capture.as_ref().map(|capture| (capture, spf)),
                        );
                        #[cfg(all(feature = "rkmpp", target_os = "linux", target_arch = "aarch64"))]
                        let result = rkmpp_failures.record_error(&sp, result);
                        let result = result?;
                        static_refresh.on_encoded(result.sent_output());
                        frame_controller.set_send(now, result.send_conn_ids);
                        send_counter += 1;
                    }
                }
                static_refresh.try_encode(
                    &yuv,
                    spf,
                    quality,
                    now,
                    ms,
                    &mut encoder,
                    &mut frame_controller,
                )?;
            }
            Err(err) => {
                #[cfg(windows)]
                // The display-change check can restart capture before error handling below.
                let recovery_attempt = if !c.is_gdi() && err.kind() == ConnectionReset {
                    dxgi_recovery_state.lock().unwrap().next_attempt()
                } else {
                    None
                };
                // This check may be redundant, but it is better to be safe.
                // The previous check in `sp.is_option_true(OPTION_REFRESH)` block may be enough.
                if vs.source.is_monitor() {
                    try_broadcast_display_changed(&sp, display_idx, &c, true)?;
                }

                #[cfg(windows)]
                if !c.is_gdi() {
                    if err.kind() == ConnectionReset {
                        if let Some(attempt) = recovery_attempt {
                            log::debug!(
                                "dxgi access lost, restart capture: attempt {attempt}, error: {err:?}"
                            );
                            bail!("SWITCH");
                        }
                        log::warn!(
                            "dxgi access lost after {DXGI_RECOVERY_LIMIT} restarts in {} seconds, fall back to gdi: {err:?}",
                            DXGI_RECOVERY_WINDOW.as_secs()
                        );
                        dxgi_recovery_state.lock().unwrap().take_fallback_pending();
                    }
                    c.set_gdi();
                    log::info!("dxgi error, fall back to gdi: {:?}", err);
                    continue;
                }
                return Err(err.into());
            }
            _ => {
                #[cfg(target_os = "linux")]
                {
                    would_block_count = 0;
                }
            }
        }

        let mut fetched_conn_ids = HashSet::new();
        let timeout_millis = if vs.source.is_hardware_kvm() { 900 } else { 3_000u64 };
        let wait_begin = Instant::now();
        while wait_begin.elapsed().as_millis() < timeout_millis as _ {
            if vs.source.is_monitor() {
                check_privacy_mode_changed(&sp, display_idx, &c)?;
            }
            let wait_millis = if vs.source.is_hardware_kvm() {
                300.min(timeout_millis.saturating_sub(wait_begin.elapsed().as_millis() as u64))
            } else {
                300
            };
            frame_controller.try_wait_next(&mut fetched_conn_ids, wait_millis);
            // break if all connections have received current frame
            #[cfg(all(
                feature = "transport-v1",
                any(windows, target_os = "linux", target_os = "macos")
            ))]
            if let Some(capture) = desktop_capture.as_ref() {
                capture.account_fetched(&mut fetched_conn_ids);
                if frame_controller.send_conn_ids.is_subset(&fetched_conn_ids) {
                    break;
                }
                continue;
            }
            if fetched_conn_ids.len() >= frame_controller.send_conn_ids.len() {
                break;
            }
        }
        DISPLAY_CONN_IDS.lock().unwrap().remove(&frame_key);

        let elapsed = now.elapsed();
        // may need to enable frame(timeout)
        log::trace!("{:?} {:?}", time::Instant::now(), elapsed);
        if elapsed < spf {
            std::thread::sleep(spf - elapsed);
        }
        #[cfg(all(
            feature = "transport-v1",
            any(windows, target_os = "linux", target_os = "macos")
        ))]
        if let Some(capture) = desktop_capture.as_ref() {
            capture.account_fetched(&mut fetched_conn_ids);
        }
    }

    Ok(())
}

struct Raii {
    display_idx: usize,
    name: String,
    try_vram: bool,
}

impl Raii {
    fn new(display_idx: usize, name: String) -> Self {
        log::info!("new video service: {}", name);
        VIDEO_QOS.lock().unwrap().new_display(name.clone());
        Raii {
            display_idx,
            name,
            try_vram: true,
        }
    }
}

impl Drop for Raii {
    fn drop(&mut self) {
        log::info!("stop video service: {}", self.name);
        #[cfg(feature = "vram")]
        if self.try_vram {
            VRamEncoder::set_not_use(self.name.clone(), false);
        }
        #[cfg(feature = "vram")]
        Encoder::update(scrap::codec::EncodingUpdate::Check);
        VIDEO_QOS.lock().unwrap().remove_display(&self.name);
        DISPLAY_CONN_IDS.lock().unwrap().remove(&self.display_idx);
        #[cfg(target_os = "linux")]
        if self.display_idx & super::hardware_kvm::FRAME_KEY_FLAG != 0 {
            FRAME_FETCHED_NOTIFIERS.lock().unwrap().remove(&self.display_idx);
        }
    }
}

fn setup_encoder(
    c: &CapturerInfo,
    sp: &GenericService,
    quality: f32,
    client_record: bool,
    record_incoming: bool,
    last_portable_service_running: bool,
    source: VideoSource,
    display_idx: usize,
    #[cfg(all(
        feature = "transport-v1",
        any(windows, target_os = "linux", target_os = "macos")
    ))]
    desktop: (Duration, &mut Option<desktop_v1::Capture>),
    #[cfg(all(feature = "rkmpp", target_os = "linux", target_arch = "aarch64"))]
    rkmpp_fallback: bool,
) -> ResultType<(
    Encoder,
    EncoderCfg,
    CodecFormat,
    bool,
    Arc<Mutex<Option<Recorder>>>,
)> {
    let encoder_cfg = get_encoder_config(
        &c,
        sp.name(),
        quality,
        client_record || record_incoming,
        last_portable_service_running,
        source,
        #[cfg(all(feature = "rkmpp", target_os = "linux", target_arch = "aarch64"))]
        rkmpp_fallback,
    );
    #[cfg(all(
        feature = "transport-v1",
        any(windows, target_os = "linux", target_os = "macos")
    ))]
    if source.is_monitor() {
        #[cfg(target_os = "macos")]
        let identity = c.desktop_identity.as_ref();
        #[cfg(not(target_os = "macos"))]
        let identity = None;
        if let Some((encoder, cfg, capture)) = desktop_v1::setup(
            sp,
            display_idx,
            identity,
            &encoder_cfg,
            desktop.0,
            record_incoming,
        )? {
            *desktop.1 = Some(capture);
            let recorder = get_recorder(sp, record_incoming, display_idx, false);
            return Ok((encoder, cfg, CodecFormat::VP8, false, recorder));
        }
    }
    let codec_format = None;
    #[cfg(all(feature = "rkmpp", target_os = "linux", target_arch = "aarch64"))]
    let codec_format = if rkmpp_fallback {
        Some(CodecFormat::VP9)
    } else if let EncoderCfg::HWRAM(hw) = &encoder_cfg {
        rkmpp_codec_format(&hw.name)
    } else {
        codec_format
    };
    let codec_format = codec_format.unwrap_or_else(|| {
        Encoder::set_fallback(&encoder_cfg);
        Encoder::negotiated_codec()
    });
    let recorder = get_recorder(
        sp,
        record_incoming,
        display_idx,
        source == VideoSource::Camera,
    );
    let use_i444 = Encoder::use_i444(&encoder_cfg);
    let encoder = Encoder::new(encoder_cfg.clone(), use_i444)?;
    Ok((encoder, encoder_cfg, codec_format, use_i444, recorder))
}

fn get_encoder_config(
    c: &CapturerInfo,
    _name: String,
    quality: f32,
    record: bool,
    _portable_service: bool,
    _source: VideoSource,
    #[cfg(all(feature = "rkmpp", target_os = "linux", target_arch = "aarch64"))]
    rkmpp_fallback: bool,
) -> EncoderCfg {
    #[cfg(all(windows, feature = "vram"))]
    if _portable_service || c.is_gdi() || _source == VideoSource::Camera {
        log::info!("gdi:{}, portable:{}", c.is_gdi(), _portable_service);
        VRamEncoder::set_not_use(_name, true);
    }
    #[cfg(feature = "vram")]
    Encoder::update(scrap::codec::EncodingUpdate::Check);
    // https://www.wowza.com/community/t/the-correct-keyframe-interval-in-obs-studio/95162
    let keyframe_interval = if record { Some(240) } else { None };
    let negotiated_codec = Encoder::negotiated_codec();
    #[cfg(all(feature = "rkmpp", target_os = "linux", target_arch = "aarch64"))]
    let negotiated_codec = if rkmpp_fallback {
        CodecFormat::VP9
    } else {
        negotiated_codec
    };
    match negotiated_codec {
        CodecFormat::H264 | CodecFormat::H265 => {
            #[cfg(feature = "vram")]
            if let Some(feature) = VRamEncoder::try_get(&c.device(), negotiated_codec) {
                return EncoderCfg::VRAM(VRamEncoderConfig {
                    device: c.device(),
                    width: c.width,
                    height: c.height,
                    quality,
                    feature,
                    keyframe_interval,
                });
            }
            #[cfg(feature = "hwcodec")]
            if let Some(hw) = HwRamEncoder::try_get(negotiated_codec) {
                return EncoderCfg::HWRAM(HwRamEncoderConfig {
                    name: hw.name,
                    mc_name: hw.mc_name,
                    width: c.width,
                    height: c.height,
                    quality,
                    keyframe_interval,
                });
            }
            EncoderCfg::VPX(VpxEncoderConfig {
                width: c.width as _,
                height: c.height as _,
                quality,
                codec: VpxVideoCodecId::VP9,
                keyframe_interval,
            })
        }
        format @ (CodecFormat::VP8 | CodecFormat::VP9) => {
            if !Encoder::prefers_i444(format) {
                #[cfg(feature = "vram")]
                if let Some(feature) = VRamEncoder::try_get(&c.device(), format) {
                    return EncoderCfg::VRAM(VRamEncoderConfig {
                        device: c.device(),
                        width: c.width,
                        height: c.height,
                        quality,
                        feature,
                        keyframe_interval,
                    });
                }
                #[cfg(feature = "hwcodec")]
                if let Some(hw) = HwRamEncoder::try_get(format) {
                    return EncoderCfg::HWRAM(HwRamEncoderConfig {
                        name: hw.name,
                        mc_name: hw.mc_name,
                        width: c.width,
                        height: c.height,
                        quality,
                        keyframe_interval,
                    });
                }
            }
            EncoderCfg::VPX(VpxEncoderConfig {
                width: c.width as _,
                height: c.height as _,
                quality,
                codec: if format == CodecFormat::VP8 {
                    VpxVideoCodecId::VP8
                } else {
                    VpxVideoCodecId::VP9
                },
                keyframe_interval,
            })
        }
        CodecFormat::AV1 => {
            if !Encoder::prefers_i444(CodecFormat::AV1) {
                #[cfg(feature = "vram")]
                if let Some(feature) = VRamEncoder::try_get(&c.device(), CodecFormat::AV1) {
                    return EncoderCfg::VRAM(VRamEncoderConfig {
                        device: c.device(),
                        width: c.width,
                        height: c.height,
                        quality,
                        feature,
                        keyframe_interval,
                    });
                }
                #[cfg(feature = "hwcodec")]
                if let Some(hw) = HwRamEncoder::try_get(CodecFormat::AV1) {
                    return EncoderCfg::HWRAM(HwRamEncoderConfig {
                        name: hw.name,
                        mc_name: hw.mc_name,
                        width: c.width,
                        height: c.height,
                        quality,
                        keyframe_interval,
                    });
                }
            }
            EncoderCfg::AOM(AomEncoderConfig {
                width: c.width as _,
                height: c.height as _,
                quality,
                keyframe_interval,
            })
        }
        _ => EncoderCfg::VPX(VpxEncoderConfig {
            width: c.width as _,
            height: c.height as _,
            quality,
            codec: VpxVideoCodecId::VP9,
            keyframe_interval,
        }),
    }
}

fn get_recorder(
    _sp: &GenericService,
    record_incoming: bool,
    display_idx: usize,
    camera: bool,
) -> Arc<Mutex<Option<Recorder>>> {
    #[cfg(any(windows, target_os = "linux", target_os = "macos"))]
    if record_incoming && _sp.incoming_recording_vetoed(true) {
        return Default::default();
    }
    #[cfg(windows)]
    let root = crate::platform::is_root();
    #[cfg(not(windows))]
    let root = false;
    let recorder = if record_incoming {
        use crate::hbbs_http::record_upload;

        let tx = if record_upload::is_enable() {
            let (tx, rx) = std::sync::mpsc::channel();
            record_upload::run(rx);
            Some(tx)
        } else {
            None
        };
        Recorder::new(RecorderContext {
            server: true,
            id: Config::get_id(),
            dir: crate::ui_interface::video_save_directory(root),
            display_idx,
            camera,
            tx,
        })
        .map_or(Default::default(), |r| Arc::new(Mutex::new(Some(r))))
    } else {
        Default::default()
    };

    recorder
}

#[cfg(any(windows, target_os = "linux", target_os = "macos"))]
fn close_vetoed_recorder(sp: &GenericService, recorder: &Mutex<Option<Recorder>>) {
    if sp.incoming_recording_vetoed(false) {
        let previous = recorder.lock().unwrap().take();
        drop(previous);
    }
}

fn write_incoming_recording_frame(
    _sp: &GenericService,
    recorder: &Mutex<Option<Recorder>>,
    msg: &Message,
    width: usize,
    height: usize,
) {
    let mut recorder = recorder.lock().unwrap();
    let Some(sink) = recorder.as_mut() else {
        return;
    };
    #[cfg(any(windows, target_os = "linux", target_os = "macos"))]
    if _sp.incoming_recording_vetoed(false) {
        let previous = recorder.take();
        drop(recorder);
        drop(previous);
        return;
    }
    sink.write_message(msg, width, height);
}

#[cfg(target_os = "android")]
fn check_change_scale(hardware: bool) -> ResultType<()> {
    use base::config::keys::OPTION_ENABLE_ANDROID_SOFTWARE_ENCODING_HALF_SCALE as SCALE_SOFT;

    // isStart flag is set at the end of startCapture() in Android, wait it to be set.
    let n = 60; // 3s
    for i in 0..n {
        if scrap::is_start() == Some(true) {
            log::info!("start flag is set");
            break;
        }
        log::info!("wait for start, {i}");
        std::thread::sleep(Duration::from_millis(50));
        if i == n - 1 {
            log::error!("wait for start timeout");
        }
    }
    let screen_size = scrap::screen_size();
    let scale_soft = hbb_common::config::option2bool(SCALE_SOFT, &Config::get_option(SCALE_SOFT));
    let half_scale = !hardware && scale_soft;
    log::info!("hardware: {hardware}, scale_soft: {scale_soft}, screen_size: {screen_size:?}",);
    scrap::android::call_main_service_set_by_name(
        "half_scale",
        Some(half_scale.to_string().as_str()),
        None,
    )
    .ok();
    let old_scale = screen_size.2;
    let new_scale = scrap::screen_size().2;
    log::info!("old_scale: {old_scale}, new_scale: {new_scale}");
    if old_scale != new_scale {
        log::info!("switch due to scale changed, {old_scale} -> {new_scale}");
        // switch is not a must, but it is better to do so.
        bail!("SWITCH");
    }
    Ok(())
}

fn check_privacy_mode_changed(
    sp: &GenericService,
    display_idx: usize,
    ci: &CapturerInfo,
) -> ResultType<()> {
    // Linux privacy mode leaves capture as it is, and the Wayland and DRM capturers do not
    // record the owner, so a check would restart them on every tick.
    if cfg!(target_os = "linux") {
        return Ok(());
    }
    let privacy_mode_id_2 = get_privacy_mode_conn_id().unwrap_or(INVALID_PRIVACY_MODE_CONN_ID);
    if ci.privacy_mode_id != privacy_mode_id_2 {
        if privacy_mode_id_2 != INVALID_PRIVACY_MODE_CONN_ID {
            let msg_out = crate::common::make_privacy_mode_msg(
                back_notification::PrivacyModeState::PrvOnByOther,
                "".to_owned(),
            );
            sp.send_to_others(msg_out, privacy_mode_id_2);
        }
        log::info!("switch due to privacy mode changed");
        try_broadcast_display_changed(&sp, display_idx, ci, true).ok();
        bail!("SWITCH");
    }
    Ok(())
}

// Privacy mode 2 can switch to the virtual display between two runs of this service: one run
// exits before the switch, the next starts on the new display with the new privacy id, and no
// check sees a change. Announce the display whenever capture starts in privacy mode 2.
#[cfg(windows)]
fn announce_privacy_mode_display(
    sp: &GenericService,
    display_idx: usize,
    ci: &CapturerInfo,
) -> ResultType<()> {
    if ci.privacy_mode_id == INVALID_PRIVACY_MODE_CONN_ID
        || !is_current_privacy_mode_impl(crate::privacy_mode::PRIVACY_MODE_IMPL_WIN_VIRTUAL_DISPLAY)
    {
        return Ok(());
    }
    crate::display_service::check_displays_changed().ok();
    let display = display_service::get_display_info(ci.current);
    let Some(msg_out) = make_display_changed_msg(display_idx, display, VideoSource::Monitor) else {
        return Ok(());
    };
    let msg_out = Arc::new(msg_out);
    sp.send_shared(msg_out.clone());
    sp.snapshot(move |sps| {
        sps.send_shared(msg_out.clone());
        Ok(())
    })
}

#[inline]
fn refresh_allowed(unfed: bool, warmed_up: bool, latency_free: bool) -> bool {
    // Only VideoToolbox has been seen to need this; other platforms keep refreshing as before.
    !cfg!(target_os = "macos") || unfed || warmed_up || latency_free
}

#[inline]
fn handle_capture_frame(
    display: usize,
    sp: &GenericService,
    frame: EncodeInput,
    ms: i64,
    encoder: &mut Encoder,
    recorder: Arc<Mutex<Option<Recorder>>>,
    encode_fail_counter: &mut usize,
    first_frame: &mut bool,
    encoder_warmed_up: &mut bool,
    width: usize,
    height: usize,
    #[cfg(all(
        feature = "transport-v1",
        any(windows, target_os = "linux", target_os = "macos")
    ))]
    desktop: Option<(&desktop_v1::Capture, Duration)>,
) -> ResultType<static_refresh::FrameEncodeResult> {
    sp.snapshot(|sps| {
        let had_subscribers = sps.has_subscribes();
        #[cfg(any(windows, target_os = "linux", target_os = "macos"))]
        {
            drop(sps);
            close_vetoed_recorder(sp, &recorder);
        }
        // so that new sub and old sub share the same encoder after switch
        if had_subscribers {
            log::info!("switch due to new subscriber");
            bail!("SWITCH");
        }
        Ok(())
    })?;

    let mut send_conn_ids: HashSet<i32> = Default::default();
    let mut vpx_no_output = false;
    let first = *first_frame;
    *first_frame = false;
    #[cfg(all(
        feature = "transport-v1",
        any(windows, target_os = "linux", target_os = "macos")
    ))]
    let result = if let Some((capture, spf)) = desktop {
        match capture.encode(sp, &recorder, frame, ms, spf) {
            Ok(send_conn_ids) => {
                *encode_fail_counter = 0;
                *encoder_warmed_up = true;
                return Ok(static_refresh::FrameEncodeResult {
                    send_conn_ids,
                    vpx_no_output: false,
                    desktop_output: true,
                });
            }
            Err(error) => Err(error),
        }
    } else {
        desktop_v1::require_setup_for_new_subscribers(sp, display)?;
        encoder.encode_to_message(frame, ms)
    };
    #[cfg(not(all(
        feature = "transport-v1",
        any(windows, target_os = "linux", target_os = "macos")
    )))]
    let result = encoder.encode_to_message(frame, ms);
    match result {
        Ok(mut vf) => {
            *encode_fail_counter = 0;
            *encoder_warmed_up = true;
            vf.display = display as _;
            let mut msg = Message::new();
            msg.set_video_frame(vf);
            write_incoming_recording_frame(sp, &recorder, &msg, width, height);
            send_conn_ids = send_baseline_video(sp, msg);
        }
        Err(e) => {
            #[cfg(all(feature = "rkmpp", target_os = "linux", target_arch = "aarch64"))]
            if let Some(error) = e.downcast_ref::<RkmppEncodeError>() {
                *encode_fail_counter += 1;
                if matches!(error, RkmppEncodeError::Failed(_)) || *encode_fail_counter >= 3 {
                    return Err(e);
                }
                return Ok(static_refresh::FrameEncodeResult {
                    send_conn_ids,
                    vpx_no_output,
                    #[cfg(all(
                        feature = "transport-v1",
                        any(windows, target_os = "linux", target_os = "macos")
                    ))]
                    desktop_output: false,
                });
            }
            vpx_no_output = e.is::<scrap::VpxNoOutput>();
            *encode_fail_counter += 1;
            #[cfg(all(
                feature = "transport-v1",
                any(windows, target_os = "linux", target_os = "macos")
            ))]
            let desktop_encoding = desktop.is_some();
            #[cfg(not(all(
                feature = "transport-v1",
                any(windows, target_os = "linux", target_os = "macos")
            )))]
            let desktop_encoding = false;
            // Encoding errors are not frequent except on Android
            if !cfg!(target_os = "android") && !desktop_encoding {
                log::error!("encode fail: {e:?}, times: {}", *encode_fail_counter,);
            }
            #[cfg(all(
                feature = "transport-v1",
                any(windows, target_os = "linux", target_os = "macos")
            ))]
            if desktop_encoding {
                if vpx_no_output {
                    log::trace!("QUIC VP8 encode produced no output");
                } else {
                    hbb_common::throttled_log!(
                        Duration::from_secs(1),
                        error,
                        "QUIC VP8 encode failed ({})",
                        e
                    );
                }
            }
            let max_fail_times = if cfg!(target_os = "android") && encoder.is_hardware() {
                9
            } else {
                3
            };
            let repeat = !encoder.latency_free();
            // repeat encoders can reach max_fail_times on the first frame
            if (first && !repeat) || *encode_fail_counter >= max_fail_times {
                *encode_fail_counter = 0;
                if encoder.is_hardware() {
                    encoder.disable();
                    log::error!("switch due to encoding fails, first frame: {first}, error: {e:?}");
                    bail!("SWITCH");
                }
            }
            match e.to_string().as_str() {
                scrap::codec::ENCODE_NEED_SWITCH => {
                    encoder.disable();
                    log::error!("switch due to encoder need switch");
                    bail!("SWITCH");
                }
                _ => {}
            }
        }
    }
    Ok(static_refresh::FrameEncodeResult {
        send_conn_ids,
        vpx_no_output,
        #[cfg(all(
            feature = "transport-v1",
            any(windows, target_os = "linux", target_os = "macos")
        ))]
        desktop_output: false,
    })
}

#[cfg(test)]
fn handle_one_frame(
    display: usize,
    sp: &GenericService,
    frame: EncodeInput,
    ms: i64,
    encoder: &mut Encoder,
    recorder: Arc<Mutex<Option<Recorder>>>,
    encode_fail_counter: &mut usize,
    first_frame: &mut bool,
    encoder_warmed_up: &mut bool,
    width: usize,
    height: usize,
) -> ResultType<static_refresh::FrameEncodeResult> {
    handle_capture_frame(
        display,
        sp,
        frame,
        ms,
        encoder,
        recorder,
        encode_fail_counter,
        first_frame,
        encoder_warmed_up,
        width,
        height,
        #[cfg(all(
            feature = "transport-v1",
            any(windows, target_os = "linux", target_os = "macos")
        ))]
        None,
    )
}

fn send_baseline_video(sp: &GenericService, msg: Message) -> HashSet<i32> {
    #[cfg(all(
        feature = "transport-v1",
        any(windows, target_os = "linux", target_os = "macos")
    ))]
    if sp.has_desktop_video_subscriber(None) {
        return sp.send_ordinary_video(Arc::new(msg));
    }
    sp.send_video_frame(msg)
}

#[inline]
pub fn refresh() {
    #[cfg(target_os = "android")]
    Display::refresh_size();
}

#[cfg(windows)]
fn start_uac_elevation_check() {
    static START: Once = Once::new();
    START.call_once(|| {
        if !crate::platform::is_installed() && !crate::platform::is_root() {
            std::thread::spawn(|| loop {
                std::thread::sleep(std::time::Duration::from_secs(1));
                if let Ok(uac) = is_process_consent_running() {
                    *IS_UAC_RUNNING.lock().unwrap() = uac;
                }
                if !crate::platform::is_elevated(None).unwrap_or(false) {
                    if let Ok(elevated) = crate::platform::is_foreground_window_elevated() {
                        *IS_FOREGROUND_WINDOW_ELEVATED.lock().unwrap() = elevated;
                    }
                }
            });
        }
    });
}

#[inline]
fn try_broadcast_display_changed(
    sp: &GenericService,
    display_idx: usize,
    cap: &CapturerInfo,
    refresh: bool,
) -> ResultType<()> {
    if refresh {
        // Get display information immediately.
        crate::display_service::check_displays_changed().ok();
    }
    if let Some(display) = check_display_changed(
        cap.ndisplay,
        cap.current,
        (cap.origin.0, cap.origin.1, cap.width, cap.height),
    ) {
        log::info!("Display {} changed", display);
        if let Some(msg_out) =
            make_display_changed_msg(display_idx, Some(display), VideoSource::Monitor)
        {
            let msg_out = Arc::new(msg_out);
            sp.send_shared(msg_out.clone());
            // switch display may occur before the first video frame, add snapshot to send to new subscribers
            sp.snapshot(move |sps| {
                sps.send_shared(msg_out.clone());
                Ok(())
            })?;
            bail!("SWITCH");
        }
    }
    Ok(())
}

pub fn make_display_changed_msg(
    display_idx: usize,
    opt_display: Option<DisplayInfo>,
    source: VideoSource,
) -> Option<Message> {
    let display = match opt_display {
        Some(d) => d,
        None => match source {
            VideoSource::Monitor => display_service::get_display_info(display_idx)?,
            VideoSource::Camera => camera::Cameras::get_sync_cameras()
                .get(display_idx)?
                .clone(),
            #[cfg(target_os = "linux")]
            VideoSource::HardwareKvm => return None,
        },
    };
    let mut misc = Misc::new();
    misc.set_switch_display(SwitchDisplay {
        display: display_idx as _,
        x: display.x,
        y: display.y,
        width: display.width,
        height: display.height,
        cursor_embedded: match source {
            VideoSource::Monitor => display_service::capture_cursor_embedded(),
            VideoSource::Camera => false,
            #[cfg(target_os = "linux")]
            VideoSource::HardwareKvm => true,
        },
        #[cfg(not(target_os = "android"))]
        resolutions: Some(SupportedResolutions {
            resolutions: match source {
                VideoSource::Monitor => {
                    if display.name.is_empty() {
                        vec![]
                    } else {
                        crate::platform::resolutions(&display.name)
                    }
                }
                VideoSource::Camera => camera::Cameras::get_camera_resolution(display_idx)
                    .ok()
                    .into_iter()
                    .collect(),
                #[cfg(target_os = "linux")]
                VideoSource::HardwareKvm => vec![],
            },
            ..SupportedResolutions::default()
        })
        .into(),
        original_resolution: display.original_resolution,
        ..Default::default()
    });
    let mut msg_out = Message::new();
    msg_out.set_misc(misc);
    Some(msg_out)
}

fn check_qos(
    encoder: &mut Encoder,
    ratio: &mut f32,
    spf: &mut Duration,
    client_record: bool,
    send_counter: &mut usize,
    second_instant: &mut Instant,
    name: &str,
    #[cfg(all(feature = "rkmpp", target_os = "linux", target_arch = "aarch64"))]
    rkmpp_encoder: bool,
) -> ResultType<()> {
    let mut video_qos = VIDEO_QOS.lock().unwrap();
    *spf = video_qos.spf();
    if *ratio != video_qos.ratio() {
        *ratio = video_qos.ratio();
        if encoder.support_changing_quality() {
            allow_err!(encoder.set_quality(*ratio));
            video_qos.store_bitrate(encoder.bitrate());
        } else {
            #[cfg(all(feature = "rkmpp", target_os = "linux", target_arch = "aarch64"))]
            if rkmpp_encoder {
                log::info!("Reopen RKMPP encoder to apply quality change");
                bail!("SWITCH");
            }
            // Now only vaapi doesn't support changing quality
            if !video_qos.in_vbr_state() && !video_qos.latest_quality().is_custom() {
                log::info!("switch to change quality");
                bail!("SWITCH");
            }
        }
    }
    if client_record != video_qos.record() {
        log::info!("switch due to record changed");
        bail!("SWITCH");
    }
    if second_instant.elapsed() > Duration::from_secs(1) {
        *second_instant = Instant::now();
        video_qos.update_display_data(&name, *send_counter);
        *send_counter = 0;
    }
    drop(video_qos);
    Ok(())
}

pub fn set_take_screenshot(source: VideoSource, display_idx: usize, sid: String, tx: Sender) {
    SCREENSHOTS.lock().unwrap().insert(
        (source, display_idx),
        Screenshot {
            sid,
            tx,
            restore_vram: false,
        },
    );
}

// We need to this function, because the `stride` may be larger than `width * 4`.
fn get_rgba_from_pixelbuf<'a>(pixbuf: &scrap::PixelBuffer<'a>) -> ResultType<Vec<u8>> {
    let w = pixbuf.width();
    let h = pixbuf.height();
    let stride = pixbuf.stride();
    let Some(s) = stride.get(0) else {
        bail!("Invalid pixel buf stride.")
    };

    if *s == w * 4 {
        let mut rgba = vec![];
        scrap::convert(pixbuf, scrap::Pixfmt::RGBA, &mut rgba)?;
        Ok(rgba)
    } else {
        let bgra = pixbuf.data();
        let mut bit_flipped = Vec::with_capacity(w * h * 4);
        for y in 0..h {
            for x in 0..w {
                let i = s * y + 4 * x;
                bit_flipped.extend_from_slice(&[bgra[i + 2], bgra[i + 1], bgra[i], bgra[i + 3]]);
            }
        }
        Ok(bit_flipped)
    }
}

fn handle_screenshot(screenshot: Screenshot, msg: String, w: usize, h: usize, data: Vec<u8>) {
    let mut response = ScreenshotResponse::new();
    response.sid = screenshot.sid;
    if msg.is_empty() {
        if data.is_empty() {
            response.msg = "Failed to take screenshot, please try again later.".to_owned();
        } else {
            fn encode_png(width: usize, height: usize, rgba: Vec<u8>) -> ResultType<Vec<u8>> {
                let mut png = Vec::new();
                let mut encoder =
                    repng::Options::smallest(width as _, height as _).build(&mut png)?;
                encoder.write(&rgba)?;
                encoder.finish()?;
                Ok(png)
            }
            match encode_png(w as _, h as _, data) {
                Ok(png) => {
                    response.data = png.into();
                }
                Err(e) => {
                    response.msg = format!("Error encoding png: {}", e);
                }
            }
        }
    } else {
        response.msg = msg;
    }
    let mut msg_out = Message::new();
    msg_out.set_screenshot_response(response);
    if let Err(e) = screenshot
        .tx
        .send((hbb_common::tokio::time::Instant::now(), Arc::new(msg_out)))
    {
        log::error!("Failed to send screenshot, {}", e);
    }
}

#[cfg(test)]
mod tests {
    use super::refresh_allowed;

    #[test]
    fn refresh_waits_for_hw_encoder_warmup() {
        // Deferred on macOS only; everywhere else a refresh is always allowed.
        assert_eq!(
            refresh_allowed(false, false, false),
            !cfg!(target_os = "macos")
        );
        assert!(refresh_allowed(false, true, false));
        assert!(refresh_allowed(false, false, true));
        // Nothing fed yet: no warm-up to lose, and a refresh can restart a stalled capturer.
        assert!(refresh_allowed(true, false, false));
    }
}
