use base::message_proto::{EncodedVideoFrame, Message, VideoFrame};
use hbb_common::{
    bytes::Bytes, protobuf::Message as _, sodiumoxide::crypto::secretbox::MACBYTES, thiserror,
    ResultType,
};
use scrap::{
    codec::{EncoderApi, EncoderCfg},
    vpxcodec::{EncodeFrame, VpxEncoder, VpxNoOutput, VpxVideoCodecId},
    EncodeInput, STRIDE_ALIGN,
};
use std::{collections::VecDeque, mem::size_of, sync::Arc, time::Duration};

const WIDTH: u16 = 1280;
const HEIGHT: u16 = 720;
const MAX_FPS: u32 = 30;
const KEYFRAME_INTERVAL: usize = 4;
const MAX_RECORD_PICTURES: usize = 4;
const MAX_RECORD_BYTES: usize = 256 * 1024;
const MAX_GROUP_RECORDS: usize = 4;
const MAX_GROUP_BYTES: usize = 1024 * 1024;
const WIRE_OVERHEAD: usize = MACBYTES + 4;
// Reserve the message, Arc allocation, packet vector and byte-buffer bookkeeping
// before copying any compressed data. Wire size is checked separately.
const RECORD_OVERHEAD: usize = size_of::<Message>()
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

/// One concrete encoder for an opted-in monitor, shared by all its recipients.
pub(crate) struct RecoveryEncoder(VpxEncoder);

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
            || frame_period < Duration::from_secs(1) / MAX_FPS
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
        if shared_output {
            let shared = video_message(self.0.encode_to_message(input, pts)?, display);
            let recovery = MediaRecord::from_shared(&shared);
            return Ok(EncodeOutput {
                shared: Some(shared),
                recovery,
            });
        }

        let mut collector = PacketCollector::new();
        collector.collect(self.0.encode(pts, input.yuv()?, STRIDE_ALIGN)?);
        collector.collect(self.0.flush()?);
        Ok(EncodeOutput {
            shared: None,
            recovery: collector.finish(display)?,
        })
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
}

impl PacketCollector {
    fn new() -> Self {
        Self {
            check: Ok(RecordCheck::default()),
            packets: Vec::with_capacity(MAX_RECORD_PICTURES),
        }
    }

    fn collect<'a>(&mut self, packets: impl Iterator<Item = EncodeFrame<'a>>) {
        for packet in packets {
            let Ok(check) = &mut self.check else {
                continue;
            };
            if let Err(error) = check.push(packet) {
                self.packets.clear();
                self.check = Err(error);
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

    fn finish(self, display: i32) -> ResultType<Result<MediaRecord, MediaError>> {
        let check = match self.check {
            Ok(check) if check.pictures == 0 => return Err(VpxNoOutput.into()),
            Ok(check) => check,
            Err(error) => return Ok(Err(error)),
        };
        let frame = VpxEncoder::create_video_frame(VpxVideoCodecId::VP8, self.packets);
        let message = video_message(frame, display);
        Ok(MediaRecord::seal(&message, check))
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
fn check_picture(data: &[u8], key_flag: bool) -> Result<(), MediaError> {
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
    fn from_shared(message: &Arc<Message>) -> Result<Self, MediaError> {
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
            if sequence <= tail.sequence || record.check.first_pts <= tail.pts {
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
        let mut collector = PacketCollector::new();
        for &(key, pts) in packets {
            collector.collect(std::iter::once(EncodeFrame {
                data: &picture(key),
                key,
                pts,
            }));
        }
        collector.finish(display).unwrap().ok().unwrap()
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
            let mut collector = PacketCollector::new();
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
            assert_eq!(collector.finish(0).unwrap().err(), Some(error));
            assert_eq!(staging.front().map(|item| item.0), Some(1));
        }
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
        staging.offer(6, &collect(&[(true, 6)], 2)).unwrap();
        assert_eq!(staging.front().map(|item| item.0), Some(6));
    }
}
