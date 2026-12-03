use base::message_proto::{EncodedVideoFrame, Message, VideoFrame};
use hbb_common::{
    anyhow::Context, bytes::Bytes, protobuf::Message as _,
    sodiumoxide::crypto::secretbox::MACBYTES, thiserror, ResultType,
};
use scrap::{
    codec::{EncoderApi, EncoderCfg},
    vpxcodec::{EncodeFrame, VpxEncoder, VpxNoOutput, VpxVideoCodecId},
    EncodeInput, STRIDE_ALIGN,
};
use std::{
    collections::VecDeque,
    mem::size_of,
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        Arc, Mutex, OnceLock, Weak,
    },
    time::Duration,
};

const WIDTH: u16 = 1280;
const HEIGHT: u16 = 720;
const MAX_FPS: u32 = 30;
pub(crate) const MIN_FRAME_PERIOD: Duration =
    Duration::from_nanos(1_000_000_000u64.div_ceil(MAX_FPS as u64));
const KEYFRAME_INTERVAL: usize = 4;
pub(super) const MAX_RECORD_PICTURES: usize = 4;
pub(super) const MAX_RECORD_BYTES: usize = 256 * 1024;
const MAX_GROUP_RECORDS: usize = 4;
const MAX_GROUP_BYTES: usize = 1024 * 1024;
const WIRE_OVERHEAD: usize = MACBYTES + 4;
// Reserve the message, Arc allocation, packet vector and byte-buffer bookkeeping
// before copying any compressed data. Wire size is checked separately.
pub(super) const RECORD_OVERHEAD: usize = size_of::<Message>()
    + 2 * size_of::<usize>()
    + MAX_RECORD_PICTURES * (size_of::<EncodedVideoFrame>() + 32);

/// Reserve this much per active display at subscription, including an incoming boundary.
/// The encoder workspace, shared legacy output and committed writer item have separate owners.
pub(crate) const DISPLAY_STAGING_BYTES: usize = MAX_GROUP_BYTES + MAX_RECORD_BYTES;

#[derive(Clone, Copy, Debug, Eq, PartialEq, thiserror::Error)]
pub(crate) enum MediaError {
    #[error("Unsupported QUIC VP8 recovery configuration")]
    Unsupported,
    #[error("QUIC VP8 record exceeds the media budget")]
    RecordLimit,
    #[error("Invalid QUIC VP8 picture header")]
    InvalidPicture,
    #[error("QUIC VP8 record belongs to a different display")]
    WrongDisplay,
    #[error("QUIC VP8 output is out of order")]
    OutOfOrder,
    #[error("QUIC VP8 output is missing a dependency")]
    MissingDependency,
    #[error("QUIC VP8 group exceeds the media budget")]
    GroupLimit,
}

#[derive(Default)]
pub(crate) struct SourceWorkspace {
    in_use: AtomicBool,
    sequence: AtomicU64,
}

pub(crate) fn reserve_source(display: i32) -> Result<Arc<SourceWorkspace>, MediaError> {
    const MAX_DISPLAYS: usize = super::desktop_ingress::MAX_DISPLAYS;
    // A fixed-size encoder and conversion workspace is shared by all peers on a monitor.
    static SOURCES: OnceLock<Mutex<[Weak<SourceWorkspace>; MAX_DISPLAYS]>> = OnceLock::new();
    let mut sources = SOURCES
        .get_or_init(|| Mutex::new(std::array::from_fn(|_| Weak::new())))
        .lock()
        .unwrap();
    let source = sources
        .get_mut(usize::try_from(display).map_err(|_| MediaError::WrongDisplay)?)
        .ok_or(MediaError::WrongDisplay)?;
    if let Some(reserved) = source.upgrade() {
        return Ok(reserved);
    }
    let reserved = Arc::new(SourceWorkspace::default());
    *source = Arc::downgrade(&reserved);
    Ok(reserved)
}

pub(crate) struct SourceEncoder(Arc<SourceWorkspace>);

impl SourceEncoder {
    pub(crate) fn claim(display: i32) -> Result<Self, MediaError> {
        let source = reserve_source(display)?;
        source
            .in_use
            .compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
            .map_err(|_| MediaError::Unsupported)?;
        Ok(Self(source))
    }

    pub(crate) fn next_sequence(&self) -> Result<u64, MediaError> {
        self.0
            .sequence
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |last| {
                last.checked_add(1)
            })
            .map(|previous| previous + 1)
            .map_err(|_| MediaError::OutOfOrder)
    }
}

impl Drop for SourceEncoder {
    fn drop(&mut self) {
        self.0.in_use.store(false, Ordering::Release);
    }
}

/// One concrete encoder for an opted-in monitor, shared by all its recipients.
pub(crate) struct RecoveryEncoder(pub(crate) VpxEncoder);

pub(crate) struct EncodeOutput {
    pub(crate) shared: Option<Arc<Message>>,
    pub(crate) recovery: Result<MediaRecord, MediaError>,
}

impl RecoveryEncoder {
    /// Called only at ordinary, opted-in encoder setup. The caller must enforce the
    /// capture cadence and subscription limits for the lifetime of this encoder.
    pub(crate) fn new(
        cfg: &mut EncoderCfg,
        monitor_capture: bool,
        i444: bool,
        frame_period: Duration,
    ) -> ResultType<Self> {
        let EncoderCfg::VPX(vpx) = cfg else {
            return Err(MediaError::Unsupported.into());
        };
        if !monitor_capture
            || i444
            || vpx.codec != VpxVideoCodecId::VP8
            || vpx.width != u32::from(WIDTH)
            || vpx.height != u32::from(HEIGHT)
            || frame_period < MIN_FRAME_PERIOD
        {
            return Err(MediaError::Unsupported.into());
        }
        let mut prepared = *vpx;
        prepared.keyframe_interval = Some(KEYFRAME_INTERVAL);
        let encoder = VpxEncoder::new(EncoderCfg::VPX(prepared), false)?;
        *vpx = prepared;
        Ok(Self(encoder))
    }

    /// Per-recipient staging and the source workspace must be reserved before encoding.
    /// `shared_output` means a recorder or legacy recipient independently owns the result.
    /// An envelope rejection consumes an output sequence and only fails recovery delivery.
    pub(crate) fn encode(
        &mut self,
        input: EncodeInput<'_>,
        pts: i64,
        display: i32,
        shared_output: bool,
    ) -> ResultType<EncodeOutput> {
        let mut collector = PacketCollector::new(shared_output);
        collector.collect(
            self.0
                .encode(pts, input.yuv()?, STRIDE_ALIGN)
                .context("Failed to encode")?,
        );
        collector.collect(self.0.flush().context("Failed to flush")?);
        collector.finish(display)
    }
}

fn video_message(mut frame: VideoFrame, display: i32) -> Arc<Message> {
    frame.display = display;
    let mut message = Message::new();
    message.set_video_frame(frame);
    Arc::new(message)
}

struct PacketCollector {
    check: Result<RecordCheck, MediaError>,
    packets: Vec<EncodedVideoFrame>,
    shared: bool,
}

impl PacketCollector {
    fn new(shared: bool) -> Self {
        Self {
            check: Ok(RecordCheck::default()),
            packets: Vec::with_capacity(MAX_RECORD_PICTURES),
            shared,
        }
    }

    fn collect<'a>(&mut self, packets: impl Iterator<Item = EncodeFrame<'a>>) {
        for packet in packets {
            if let Ok(check) = &mut self.check {
                if let Err(error) = check.push(packet) {
                    self.check = Err(error);
                }
            }
            if self.check.is_err() && !self.shared {
                self.packets.clear();
                continue;
            }
            self.packets.push(EncodedVideoFrame {
                data: Bytes::copy_from_slice(packet.data),
                key: packet.key,
                pts: packet.pts,
                ..Default::default()
            });
        }
    }

    fn finish(self, display: i32) -> ResultType<EncodeOutput> {
        if self.packets.is_empty() {
            return match self.check {
                Ok(_) => Err(VpxNoOutput.into()),
                Err(error) => Ok(EncodeOutput {
                    shared: None,
                    recovery: Err(error),
                }),
            };
        }
        let frame = VpxEncoder::create_video_frame(VpxVideoCodecId::VP8, self.packets);
        let message = video_message(frame, display);
        Ok(EncodeOutput {
            recovery: self
                .check
                .and_then(|check| MediaRecord::seal(&message, check)),
            shared: self.shared.then_some(message),
        })
    }
}

#[derive(Clone, Copy, Default)]
struct RecordCheck {
    pictures: usize,
    payload_bytes: usize,
    first_pts: i64,
    last_pts: i64,
    starts_with_key: bool,
}

impl RecordCheck {
    fn push(&mut self, packet: EncodeFrame<'_>) -> Result<(), MediaError> {
        if self.pictures == MAX_RECORD_PICTURES {
            return Err(MediaError::RecordLimit);
        }
        let payload_bytes = self
            .payload_bytes
            .checked_add(packet.data.len())
            .filter(|&bytes| bytes <= MAX_RECORD_BYTES - RECORD_OVERHEAD)
            .ok_or(MediaError::RecordLimit)?;
        check_picture(packet.data, packet.key)?;
        if packet.pts < 0 || (self.pictures > 0 && packet.pts <= self.last_pts) {
            return Err(MediaError::OutOfOrder);
        }
        if self.pictures == 0 {
            self.first_pts = packet.pts;
            self.starts_with_key = packet.key;
        }
        self.last_pts = packet.pts;
        self.pictures += 1;
        self.payload_bytes = payload_bytes;
        Ok(())
    }
}

// RFC 6386 section 9.1. For this profile each libvpx packet is a complete picture
// (partition output is disabled). The uncompressed header does not prove that
// an arbitrary coefficient partition can be decoded.
pub(super) fn check_picture(data: &[u8], key_flag: bool) -> Result<(), MediaError> {
    let &[a, b, c, ..] = data else {
        return Err(MediaError::InvalidPicture);
    };
    let tag = u32::from_le_bytes([a, b, c, 0]);
    let key = tag & 1 == 0;
    let version = (tag >> 1) & 7;
    let shown = tag & 16 != 0;
    let first_partition = (tag >> 5) as usize;
    let header_len = if key { 10 } else { 3 };
    if key != key_flag
        || version > 3
        || !shown
        || first_partition == 0
        || header_len + first_partition >= data.len()
    {
        return Err(MediaError::InvalidPicture);
    }
    if key {
        let width = u16::from_le_bytes([data[6], data[7]]);
        let height = u16::from_le_bytes([data[8], data[9]]);
        if data[3..6] != [0x9d, 0x01, 0x2a] || width != WIDTH || height != HEIGHT {
            return Err(MediaError::InvalidPicture);
        }
    }
    Ok(())
}

pub(crate) struct MediaRecord {
    message: Arc<Message>,
    check: RecordCheck,
    charged_bytes: usize,
    plaintext_bytes: usize,
}

impl MediaRecord {
    // The concrete VP8 encoder owns the shared output and its backing allocations.
    pub(crate) fn from_shared(message: &Arc<Message>) -> Result<Self, MediaError> {
        let frame = message.video_frame();
        let packets = &frame.vp8s().frames;
        if packets.len() > MAX_RECORD_PICTURES {
            return Err(MediaError::RecordLimit);
        }
        if packets.is_empty() {
            return Err(MediaError::InvalidPicture);
        }
        let mut check = RecordCheck::default();
        for packet in packets.iter() {
            check.push(EncodeFrame {
                data: &packet.data,
                key: packet.key,
                pts: packet.pts,
            })?;
        }
        Self::seal(message, check)
    }

    fn seal(message: &Arc<Message>, check: RecordCheck) -> Result<Self, MediaError> {
        let plaintext_bytes =
            usize::try_from(message.compute_size()).map_err(|_| MediaError::RecordLimit)?;
        let charged_bytes = (check.payload_bytes + RECORD_OVERHEAD).max(
            plaintext_bytes
                .checked_add(WIRE_OVERHEAD)
                .ok_or(MediaError::RecordLimit)?,
        );
        if charged_bytes > MAX_RECORD_BYTES {
            return Err(MediaError::RecordLimit);
        }
        Ok(Self {
            message: Arc::clone(message),
            check,
            charged_bytes,
            plaintext_bytes,
        })
    }

    pub(crate) fn charged_bytes(&self) -> usize {
        self.charged_bytes
    }

    pub(crate) fn plaintext_bytes(&self) -> usize {
        self.plaintext_bytes
    }

    pub(crate) fn into_message(self) -> Arc<Message> {
        self.message
    }
}

struct GroupTail {
    sequence: u64,
    pts: i64,
    records: usize,
    bytes: usize,
}

/// One mailbox for one subscriber and display epoch. The owner fences epochs,
/// assigns consecutive sequences to every actual display output (including rejected
/// output), and orders admitted media against reliable messages and other displays.
pub(crate) struct DisplayStaging {
    display: i32,
    tail: Option<GroupTail>,
    pending: VecDeque<(u64, MediaRecord)>,
}

impl DisplayStaging {
    pub(crate) fn new(display: i32) -> Self {
        Self {
            display,
            tail: None,
            pending: VecDeque::with_capacity(MAX_GROUP_RECORDS),
        }
    }

    /// Retain the source record only after admitting it to this display's staging.
    /// Rejection leaves the pending suffix intact. The owner retires the affected
    /// profile when an output cannot be retained within its admitted envelope.
    pub(crate) fn offer(&mut self, sequence: u64, record: &MediaRecord) -> Result<(), MediaError> {
        if record.message.video_frame().display != self.display {
            return Err(MediaError::WrongDisplay);
        }
        if let Some(tail) = &self.tail {
            // A normal encoder restart may reset PTS at an independent picture.
            if sequence <= tail.sequence
                || (!record.check.starts_with_key && record.check.first_pts <= tail.pts)
            {
                return Err(MediaError::OutOfOrder);
            }
        }
        let mut next = GroupTail {
            sequence,
            pts: record.check.last_pts,
            records: 1,
            bytes: record.charged_bytes,
        };
        if record.check.starts_with_key {
            self.pending.clear();
        } else {
            let tail = self.tail.as_ref().ok_or(MediaError::MissingDependency)?;
            if tail.sequence.checked_add(1) != Some(sequence) {
                return Err(MediaError::MissingDependency);
            }
            next.records += tail.records;
            next.bytes += tail.bytes;
            if next.records > MAX_GROUP_RECORDS || next.bytes > MAX_GROUP_BYTES {
                return Err(MediaError::GroupLimit);
            }
        }
        self.pending.push_back((
            sequence,
            MediaRecord {
                message: Arc::clone(&record.message),
                ..*record
            },
        ));
        self.tail = Some(next);
        Ok(())
    }

    pub(crate) fn front(&self) -> Option<&(u64, MediaRecord)> {
        self.pending.front()
    }

    /// Remove the front only at irreversible writer handoff with credit and the
    /// current fence, under the same ownership as the front inspection.
    pub(crate) fn take_front(&mut self) -> Option<(u64, MediaRecord)> {
        self.pending.pop_front()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn picture(key: bool) -> Vec<u8> {
        let mut bytes = vec![48 | u8::from(!key), 0, 0];
        if key {
            bytes.extend([0x9d, 0x01, 0x2a]);
            bytes.extend(WIDTH.to_le_bytes());
            bytes.extend(HEIGHT.to_le_bytes());
        }
        bytes.extend([0, 0]);
        bytes
    }

    fn collect(packets: &[(bool, i64)], display: i32) -> MediaRecord {
        let mut collector = PacketCollector::new(false);
        for &(key, pts) in packets {
            collector.collect(std::iter::once(EncodeFrame {
                data: &picture(key),
                key,
                pts,
            }));
        }
        collector.finish(display).unwrap().recovery.unwrap()
    }

    #[test]
    fn shared_key_boundary_replaces_only_unsent_video() {
        let mut staging = DisplayStaging::new(0);
        staging.offer(1, &collect(&[(true, 1)], 0)).unwrap();
        let (_, committed) = staging.take_front().unwrap();
        staging.offer(2, &collect(&[(false, 2)], 0)).unwrap();
        staging
            .offer(3, &collect(&[(false, 3), (true, 4)], 0))
            .unwrap();
        assert_eq!(staging.front().map(|item| item.0), Some(2));

        let replacement = collect(&[(true, 5), (false, 6)], 0);
        let mut second = DisplayStaging::new(0);
        let mut wrong_display = DisplayStaging::new(1);
        staging.offer(4, &replacement).unwrap();
        second.offer(4, &replacement).unwrap();
        assert_eq!(
            wrong_display.offer(4, &replacement),
            Err(MediaError::WrongDisplay)
        );
        let source = replacement.into_message();
        let backing = Arc::downgrade(&source);

        let (sequence, record) = staging.take_front().unwrap();
        assert_eq!(sequence, 4);
        let message = record.into_message();
        assert!(Arc::ptr_eq(&message, &source));
        assert!(Arc::ptr_eq(
            &message,
            &second.take_front().unwrap().1.into_message()
        ));
        let pictures = &message.video_frame().vp8s().frames;
        assert_eq!(
            pictures
                .iter()
                .map(|picture| picture.pts)
                .collect::<Vec<_>>(),
            [5, 6]
        );
        assert_eq!(
            committed.into_message().video_frame().vp8s().frames[0].pts,
            1
        );
        assert!(staging.front().is_none());
        drop(message);
        drop(source);
        assert!(backing.upgrade().is_none());
        assert!(wrong_display.front().is_none());
    }

    #[test]
    fn rejected_candidate_preserves_pending_video() {
        let mut staging = DisplayStaging::new(0);
        staging.offer(1, &collect(&[(true, 1)], 0)).unwrap();

        let key = picture(true);
        let mut oversized = picture(false);
        oversized.resize(MAX_RECORD_BYTES - RECORD_OVERHEAD, 0);
        for (bytes, error) in [
            (&[48, 0, 0][..], MediaError::InvalidPicture),
            (&key[..], MediaError::InvalidPicture),
            (&oversized[..], MediaError::RecordLimit),
        ] {
            let mut collector = PacketCollector::new(false);
            collector.collect(std::iter::once(EncodeFrame {
                data: &key,
                key: true,
                pts: 2,
            }));
            collector.collect(std::iter::once(EncodeFrame {
                data: bytes,
                key: false,
                pts: 3,
            }));
            assert_eq!(collector.finish(0).unwrap().recovery.err(), Some(error));
            assert_eq!(staging.front().map(|item| item.0), Some(1));
        }
        // Without the preceding key picture, the packet fits exactly before this byte.
        oversized.push(0);
        let mut shared = PacketCollector::new(true);
        shared.collect(std::iter::once(EncodeFrame {
            data: &oversized,
            key: false,
            pts: 5,
        }));
        let shared = shared.finish(0).unwrap();
        assert_eq!(shared.recovery.err(), Some(MediaError::RecordLimit));
        assert_eq!(
            shared.shared.unwrap().video_frame().vp8s().frames[0]
                .data
                .as_ref(),
            oversized.as_slice(),
        );
        assert_eq!(
            staging.offer(3, &collect(&[(false, 4)], 0)),
            Err(MediaError::MissingDependency)
        );
        assert_eq!(staging.front().map(|item| item.0), Some(1));
    }

    #[test]
    fn dependent_output_requires_order_and_a_bounded_group_after_handoff() {
        let mut staging = DisplayStaging::new(2);
        assert_eq!(
            staging.offer(1, &collect(&[(false, 1)], 2)),
            Err(MediaError::MissingDependency)
        );
        staging.offer(1, &collect(&[(true, 1)], 2)).unwrap();
        assert_eq!(staging.take_front().unwrap().0, 1);
        assert_eq!(
            staging.offer(2, &collect(&[(false, 1)], 2)),
            Err(MediaError::OutOfOrder)
        );
        for sequence in 2..=4 {
            staging
                .offer(sequence, &collect(&[(false, sequence as i64)], 2))
                .unwrap();
            assert_eq!(staging.take_front().unwrap().0, sequence);
        }
        assert_eq!(
            staging.offer(5, &collect(&[(false, 5)], 2)),
            Err(MediaError::GroupLimit)
        );
        staging.offer(6, &collect(&[(true, 0)], 2)).unwrap();
        assert_eq!(staging.front().map(|item| item.0), Some(6));
    }

    #[test]
    fn real_vp8_suffix_decodes_final_pixels_for_parked_and_live_viewers() {
        use scrap::{
            codec::BR_BALANCED,
            vpxcodec::{VpxDecoder, VpxDecoderConfig, VpxEncoderConfig},
            GoogleImage,
        };

        fn decode(decoder: &mut VpxDecoder, record: MediaRecord) -> [u8; 2] {
            let message = record.into_message();
            let mut pixels = None;
            for picture in &message.video_frame().vp8s().frames {
                for image in decoder.decode(&picture.data).unwrap() {
                    assert_eq!(
                        (image.width(), image.height()),
                        (usize::from(WIDTH), usize::from(HEIGHT))
                    );
                    let row = image.height() / 2 * image.stride()[0] as usize;
                    let y = image.planes()[0];
                    pixels = Some(unsafe {
                        [
                            *y.add(row + image.width() / 4),
                            *y.add(row + image.width() * 3 / 4),
                        ]
                    });
                }
            }
            pixels.unwrap()
        }

        let mut cfg = EncoderCfg::VPX(VpxEncoderConfig {
            width: WIDTH.into(),
            height: HEIGHT.into(),
            quality: BR_BALANCED,
            codec: VpxVideoCodecId::VP8,
            keyframe_interval: None,
        });
        let mut encoder =
            RecoveryEncoder::new(&mut cfg, true, false, Duration::from_millis(100)).unwrap();
        let format = encoder.0.yuvfmt();
        let mut yuv = vec![128; format.v + format.stride[2] * usize::from(HEIGHT) / 2];
        let decoder_config = VpxDecoderConfig {
            codec: VpxVideoCodecId::VP8,
        };
        let mut live_decoder = VpxDecoder::new(decoder_config).unwrap();
        let mut parked_decoder = VpxDecoder::new(decoder_config).unwrap();
        let mut live = DisplayStaging::new(0);
        let mut parked = DisplayStaging::new(0);
        let mut committed = None;
        let mut live_pixels = [0; 2];
        let mut sequence = 0;
        for frame in 0..16 {
            for y in 0..usize::from(HEIGHT) {
                let x = y * format.stride[0];
                let mid = x + usize::from(WIDTH) / 2;
                let end = x + usize::from(WIDTH);
                let (left, right) = if frame < 3 { (48, 192) } else { (192, 48) };
                yuv[x..mid].fill(left);
                yuv[mid..end].fill(right);
            }
            let output = match encoder.encode(EncodeInput::YUV(&yuv), frame * 100, 0, false) {
                Ok(output) => output,
                Err(error) if error.is::<VpxNoOutput>() => continue,
                Err(error) => panic!("{error}"),
            };
            sequence += 1;
            let record = output.recovery.unwrap();
            live.offer(sequence, &record).unwrap();
            live_pixels = decode(&mut live_decoder, live.take_front().unwrap().1);
            parked.offer(sequence, &record).unwrap();
            if sequence == 1 {
                committed = parked.take_front();
            }
        }
        let old = decode(&mut parked_decoder, committed.unwrap().1);
        assert!(old[0].abs_diff(48) < 12 && old[1].abs_diff(192) < 12);
        let (boundary, record) = parked.take_front().unwrap();
        assert!(boundary > 2);
        assert!(record.check.starts_with_key);
        let mut parked_pixels = decode(&mut parked_decoder, record);
        while let Some((_, record)) = parked.take_front() {
            parked_pixels = decode(&mut parked_decoder, record);
        }
        assert!(live_pixels[0].abs_diff(192) < 12 && live_pixels[1].abs_diff(48) < 12);
        assert!(parked_pixels[0].abs_diff(192) < 12 && parked_pixels[1].abs_diff(48) < 12);
    }
}
