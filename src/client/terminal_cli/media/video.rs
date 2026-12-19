use base::message_proto::{video_frame::Union, VideoFrame};
use hbb_common::{
    anyhow::Context,
    bail,
    tokio::{
        sync::{mpsc, oneshot},
        time::{timeout, Duration},
    },
    ResultType,
};
use scrap::CodecFormat;
use std::io::{self, Write};

pub(super) struct Output {
    tx: mpsc::Sender<(VideoFrame, oneshot::Sender<ResultType<()>>)>,
    started: bool,
}

impl Output {
    pub(super) fn new(width: u16, height: u16) -> io::Result<Self> {
        // A stalled pipe must not hold the KVM lease or block Tokio shutdown.
        let (tx, mut rx) = mpsc::channel::<(VideoFrame, oneshot::Sender<ResultType<()>>)>(1);
        std::thread::Builder::new().spawn(move || {
            let mut out = io::stdout().lock();
            let mut codec = None;
            while let Some((frame, done)) = rx.blocking_recv() {
                let result = write(&mut out, width, height, &mut codec, frame);
                if done.send(result).is_err() {
                    break;
                }
            }
        })?;
        Ok(Self { tx, started: false })
    }

    pub(super) fn started(&self) -> bool {
        self.started
    }

    pub(super) async fn write(&mut self, frame: VideoFrame) -> ResultType<()> {
        let (done, ack) = oneshot::channel();
        self.tx
            .send((frame, done))
            .await
            .context("Video output stopped")?;
        timeout(Duration::from_secs(5), ack)
            .await
            .context("Video output stalled")?
            .context("Video output stopped")??;
        self.started = true;
        Ok(())
    }
}

fn write(
    out: &mut impl Write,
    width: u16,
    height: u16,
    stream: &mut Option<CodecFormat>,
    frame: VideoFrame,
) -> ResultType<()> {
    let codec = CodecFormat::from(&frame);
    let (frames, ivf) = match frame.union {
        Some(Union::Vp8s(frames)) => (frames, Some(b"VP80")),
        Some(Union::Vp9s(frames)) => (frames, Some(b"VP90")),
        Some(Union::H264s(frames) | Union::H265s(frames)) => (frames, None),
        _ => bail!("Unsupported video codec"),
    };
    let first = frames.frames.first().context("Empty video packet")?;
    if let Some(previous) = *stream {
        if previous != codec {
            bail!("Video codec changed. Reconnect to start a new stream");
        }
    } else {
        if !first.key || !key_header(codec, &first.data) {
            bail!("Expected a video keyframe with codec headers");
        }
        eprintln!(
            "{codec:?} {width}x{height}, {}",
            if ivf.is_some() { "IVF" } else { "Annex B" }
        );
        if let Some(fourcc) = ivf {
            // IVF uses the host's millisecond timestamps. A live stream has no frame count.
            out.write_all(b"DKIF\0\0\x20\0")?;
            out.write_all(fourcc)?;
            out.write_all(&width.to_le_bytes())?;
            out.write_all(&height.to_le_bytes())?;
            out.write_all(&1000u32.to_le_bytes())?;
            out.write_all(&1u32.to_le_bytes())?;
            out.write_all(&[0; 8])?;
        }
        *stream = Some(codec);
    }
    for frame in frames.frames {
        if frame.data.is_empty() {
            bail!("Empty encoded frame");
        }
        if ivf.is_some() {
            out.write_all(&u32::try_from(frame.data.len())?.to_le_bytes())?;
            out.write_all(&u64::try_from(frame.pts)?.to_le_bytes())?;
        } else if !frame.data.starts_with(&[0, 0, 0, 1]) && !frame.data.starts_with(&[0, 0, 1]) {
            bail!("Expected an Annex B access unit");
        }
        out.write_all(&frame.data)?;
    }
    out.flush()?;
    Ok(())
}

fn key_header(codec: CodecFormat, data: &[u8]) -> bool {
    match codec {
        CodecFormat::VP8 => data.len() >= 10 && data[0] & 1 == 0 && data[3..6] == [0x9d, 1, 0x2a],
        CodecFormat::VP9 => {
            data.len() >= 9 && data[0] & 0xcc == 0x80 && data[1..4] == [0x49, 0x83, 0x42]
        }
        CodecFormat::H264 | CodecFormat::H265 => {
            let mut sps = false;
            let mut pps = false;
            let mut vps = codec == CodecFormat::H264;
            for nal in data.windows(4).filter(|w| w[..3] == [0, 0, 1]) {
                let kind = if codec == CodecFormat::H264 {
                    nal[3] & 31
                } else {
                    (nal[3] >> 1) & 63
                };
                match (codec, kind) {
                    (CodecFormat::H264, 7) | (CodecFormat::H265, 33) => sps = true,
                    (CodecFormat::H264, 8) | (CodecFormat::H265, 34) => pps = true,
                    (CodecFormat::H265, 32) => vps = true,
                    (CodecFormat::H264, 5) | (CodecFormat::H265, 16..=21) => {
                        return sps && pps && vps
                    }
                    _ => {}
                }
            }
            false
        }
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use base::message_proto::{EncodedVideoFrame, EncodedVideoFrames};

    fn frames(data: &[u8]) -> EncodedVideoFrames {
        EncodedVideoFrames {
            frames: vec![EncodedVideoFrame {
                key: true,
                data: data.to_vec().into(),
                pts: 42,
                ..Default::default()
            }],
            ..Default::default()
        }
    }

    #[test]
    fn ivf_has_one_header_and_millisecond_frame_timestamps() {
        let mut out = Vec::new();
        let mut codec = None;
        for _ in 0..2 {
            let mut frame = VideoFrame::new();
            frame.set_vp9s(frames(&[0x82, 0x49, 0x83, 0x42, 0, 0, 0, 0, 0]));
            write(&mut out, 640, 480, &mut codec, frame).unwrap();
        }
        assert_eq!(&out[..16], b"DKIF\0\0\x20\0VP90\x80\x02\xe0\x01");
        assert_eq!(&out[16..20], &1000u32.to_le_bytes());
        assert_eq!(out.len(), 32 + 2 * (12 + 9));
        assert_eq!(&out[36..44], &42u64.to_le_bytes());
    }

    #[test]
    fn annex_b_requires_keyframe_headers_and_passes_through_unchanged() {
        let mut out = Vec::new();
        let mut codec = None;
        let mut frame = VideoFrame::new();
        frame.set_h264s(frames(&[0, 0, 1, 0x65]));
        assert!(write(&mut out, 640, 480, &mut codec, frame).is_err());
        let data = [0, 0, 0, 1, 0x67, 1, 0, 0, 1, 0x68, 2, 0, 0, 1, 0x65, 3];
        let mut frame = VideoFrame::new();
        frame.set_h264s(frames(&data));
        write(&mut out, 640, 480, &mut codec, frame).unwrap();
        assert_eq!(out, data);
    }
}
