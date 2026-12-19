use super::{
    capture::Capturer,
    encoder,
    input::Geometry,
    owner::{CaptureTicket, Target},
};
use base::message_proto::{
    video_frame, LoginRequest, Message, SupportedDecoding, SupportedEncoding,
};
use hbb_common::{
    anyhow::{ensure, Context},
    bail, throttled_log, ResultType,
};
use std::{
    io,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex, Weak,
    },
    thread,
    time::{Duration, Instant},
};
use tokio::sync::broadcast::{self, error::RecvError};

// One V4L2 stream and encoder per target, shared even when the input lease is busy.
struct Feed {
    generation: usize,
    frames: broadcast::Sender<Arc<Message>>,
    refresh: AtomicBool,
}

pub(super) struct Subscription {
    feed: Arc<Feed>,
    frames: broadcast::Receiver<Arc<Message>>,
    needs_keyframe: bool,
    vp9: bool,
    h264: bool,
    h265: bool,
}

pub(super) fn subscribe(generation: usize, login: &LoginRequest) -> ResultType<Subscription> {
    static ACTIVE: Mutex<Weak<Feed>> = Mutex::new(Weak::new());
    let decoding = &login.option.supported_decoding;
    let vp9 = decoding.is_none() || decoding.ability_vp9 > 0;
    let h264 = decoding.ability_h264 > 0;
    let h265 = decoding.ability_h265 > 0;
    ensure!(vp9 || h264 || h265, "No compatible hardware KVM decoder");
    let mut active = ACTIVE.lock().unwrap();
    let (feed, frames) = match active.upgrade() {
        Some(feed) => {
            ensure!(
                feed.generation == generation,
                "Previous KVM capture is still closing"
            );
            let frames = feed.frames.subscribe();
            feed.refresh.store(true, Ordering::Relaxed);
            (feed, frames)
        }
        None => {
            let ticket =
                CaptureTicket::current(generation).context("Hardware KVM target changed")?;
            let (tx, frames) = broadcast::channel(2);
            let feed = Arc::new(Feed {
                generation,
                frames: tx,
                refresh: AtomicBool::new(true),
            });
            let worker = feed.clone();
            thread::Builder::new()
                .name("kvm-video".into())
                .spawn(move || {
                    let result = worker.run(&ticket, h264, h265);
                    ticket.lost();
                    if let Err(error) = result {
                        throttled_log!(
                            Duration::from_secs(10),
                            warn,
                            "KVM capture stopped: {error:#}"
                        );
                    }
                })?;
            *active = Arc::downgrade(&feed);
            (feed, frames)
        }
    };
    Ok(Subscription {
        feed,
        frames,
        needs_keyframe: true,
        vp9,
        h264,
        h265,
    })
}

impl Feed {
    fn run(&self, ticket: &CaptureTicket, h264: bool, h265: bool) -> ResultType<()> {
        let mut capture = Capturer::open(&ticket.profile)?;
        let width = capture.width();
        let height = capture.height();
        let geometry = Geometry::new(width, height, ticket.profile.active_rect)?;
        let fps = ticket
            .profile
            .video_mode
            .as_ref()
            .map_or(30, |mode| mode.fps.min(30));
        let mut encoder = encoder::Encoder::new(width, height, fps, h264, h265)?;
        let target = Target {
            profile: ticket.profile.clone(),
        };
        let start = Instant::now();
        let mut next_frame = start;
        let period = Duration::from_micros(1_000_000 / u64::from(fps));
        let mut first = true;
        while CaptureTicket::current(self.generation).is_some() {
            let rgba = match capture.frame_rgba(Duration::from_millis(250)) {
                Ok(rgba) => rgba,
                Err(err) if err.kind() == io::ErrorKind::WouldBlock => continue,
                Err(err) => return Err(err.into()),
            };
            let now = Instant::now();
            if now < next_frame {
                continue;
            }
            next_frame = (next_frame + period).max(now);
            let frame = encoder.encode(
                rgba,
                start.elapsed().as_millis() as i64,
                self.refresh.swap(false, Ordering::Relaxed),
            )?;
            if first {
                ensure!(
                    Target::load()?.is_some_and(|current| target.same_profile(&current)),
                    "Hardware KVM target changed while opening the capture device"
                );
                first = false;
            }
            if !ticket.frame(geometry) {
                break;
            }
            let mut msg = Message::new();
            msg.set_video_frame(frame);
            if self.frames.send(Arc::new(msg)).is_err() {
                break;
            }
        }
        Ok(())
    }
}

impl Subscription {
    pub fn update_decoding(
        &mut self,
        decoding: &SupportedDecoding,
        active: &SupportedEncoding,
    ) -> bool {
        self.vp9 = decoding.ability_vp9 > 0;
        self.h264 = decoding.ability_h264 > 0;
        self.h265 = decoding.ability_h265 > 0;
        if active.h264 {
            self.h264
        } else if active.h265 {
            self.h265
        } else {
            self.vp9
        }
    }

    pub fn refresh(&self) {
        self.feed.refresh.store(true, Ordering::Relaxed);
    }

    pub async fn next(&mut self) -> ResultType<Arc<Message>> {
        loop {
            let msg = match self.frames.recv().await {
                Ok(frame) => frame,
                Err(RecvError::Lagged(_)) => {
                    self.needs_keyframe = true;
                    self.refresh();
                    continue;
                }
                Err(RecvError::Closed) => bail!("Hardware KVM capture stopped"),
            };
            let frames = match &msg.video_frame().union {
                Some(video_frame::Union::Vp9s(frames)) if self.vp9 => frames,
                Some(video_frame::Union::H264s(frames)) if self.h264 => frames,
                Some(video_frame::Union::H265s(frames)) if self.h265 => frames,
                _ => bail!("Viewer does not support the active hardware KVM codec"),
            };
            if self.needs_keyframe && !frames.frames.first().is_some_and(|frame| frame.key) {
                continue;
            }
            self.needs_keyframe = false;
            return Ok(msg);
        }
    }
}
