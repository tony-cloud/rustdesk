use base::message_proto::{EncodedVideoFrame, EncodedVideoFrames, VideoFrame};
use hbb_common::{anyhow::ensure, throttled_log, ResultType};
use std::{
    ffi::{c_char, c_int, c_void, CStr},
    ptr,
    time::Duration,
};

unsafe extern "C" {
    fn kvm_encoder_open(
        out: *mut *mut c_void,
        name: *const c_char,
        width: c_int,
        height: c_int,
        fps: c_int,
    ) -> c_int;
    fn kvm_encoder_encode(
        encoder: *mut c_void,
        rgba: *const u8,
        len: usize,
        pts: i64,
        refresh: c_int,
        data: *mut *const u8,
        key: *mut c_int,
    ) -> c_int;
    fn kvm_encoder_free(encoder: *mut c_void);
}

const VP9: &CStr = c"libvpx-vp9";

struct Codec(*mut c_void, &'static CStr);

impl Drop for Codec {
    fn drop(&mut self) {
        unsafe { kvm_encoder_free(self.0) };
    }
}

pub(super) struct Encoder {
    width: u32,
    height: u32,
    fps: u32,
    hardware: Vec<&'static CStr>,
    active: Option<Codec>,
}

impl Encoder {
    pub(super) fn new(
        width: u32,
        height: u32,
        fps: u32,
        allow_h264: bool,
        allow_h265: bool,
    ) -> ResultType<Self> {
        ensure!(
            (2..=8192).contains(&width)
                && (2..=8192).contains(&height)
                && width % 2 == 0
                && height % 2 == 0
                && width * height * 4 <= 64 * 1024 * 1024
                && (1..=60).contains(&fps),
            "Invalid KVM video dimensions or frame rate"
        );
        // Try Rockchip MPP before generic V4L2. A registered codec may lack a
        // usable device, so commit to a backend only after its first keyframe.
        let mut hardware = Vec::new();
        if allow_h264 {
            hardware.push(c"h264_v4l2m2m");
        }
        if allow_h265 {
            hardware.push(c"hevc_rkmpp");
        }
        if allow_h264 {
            hardware.push(c"h264_rkmpp");
        }
        Ok(Self {
            width,
            height,
            fps,
            hardware,
            active: None,
        })
    }

    pub(super) fn encode(
        &mut self,
        rgba: &[u8],
        pts: i64,
        refresh: bool,
    ) -> ResultType<VideoFrame> {
        ensure!(
            rgba.len() == (self.width * self.height * 4) as usize,
            "Invalid KVM RGBA frame size"
        );
        loop {
            let first = self.active.is_none();
            let name = match &self.active {
                Some(codec) => codec.1,
                None => self.hardware.pop().unwrap_or(VP9),
            };
            match self.packet(name, rgba, pts, first || refresh) {
                Ok(frame) => {
                    if first {
                        self.hardware.clear();
                        throttled_log!(Duration::from_secs(10), info, "KVM encoder {name:?}");
                    }
                    return Ok(frame);
                }
                Err(error) if name != VP9 => {
                    self.active = None;
                    throttled_log!(
                        Duration::from_secs(10),
                        warn,
                        "KVM encoder {name:?} unavailable, trying next codec: {error}"
                    );
                }
                Err(error) => return Err(error),
            }
        }
    }

    fn packet(
        &mut self,
        name: &'static CStr,
        rgba: &[u8],
        pts: i64,
        refresh: bool,
    ) -> ResultType<VideoFrame> {
        let codec = match &self.active {
            Some(codec) => codec.0,
            None => {
                let mut codec = ptr::null_mut();
                let result = unsafe {
                    kvm_encoder_open(
                        &mut codec,
                        name.as_ptr(),
                        self.width as c_int,
                        self.height as c_int,
                        self.fps as c_int,
                    )
                };
                ensure!(result == 0, "Failed to open {name:?} ({result})");
                self.active = Some(Codec(codec, name));
                codec
            }
        };
        let mut data = ptr::null();
        let mut key = 0;
        // Input is packed RGBA of the exact dimensions passed to kvm_encoder_open.
        // Copy the borrowed packet before the next call can release it.
        let size = unsafe {
            kvm_encoder_encode(
                codec,
                rgba.as_ptr(),
                rgba.len(),
                pts,
                refresh.into(),
                &mut data,
                &mut key,
            )
        };
        ensure!(
            size > 0 && !data.is_null(),
            "No packet from {name:?} ({size})"
        );
        ensure!(!refresh || key != 0, "No keyframe from {name:?}");
        let data = unsafe { std::slice::from_raw_parts(data, size as usize) };
        let hevc = name == c"hevc_rkmpp";
        if name != VP9 && key != 0 {
            ensure!(has_idr_headers(data, hevc), "Incomplete KVM keyframe");
        }
        let mut packets = EncodedVideoFrames::new();
        packets.frames.push(EncodedVideoFrame {
            data: data.to_vec().into(),
            key: key != 0,
            pts,
            ..Default::default()
        });
        let mut frame = VideoFrame::new();
        if name == VP9 {
            frame.set_vp9s(packets);
        } else if hevc {
            frame.set_h265s(packets);
        } else {
            frame.set_h264s(packets);
        }
        Ok(frame)
    }
}

// Some drivers emit only the stream headers in the first packet. A viewer
// joining mid-stream needs the parameter sets and picture together in Annex B.
fn has_idr_headers(data: &[u8], hevc: bool) -> bool {
    let mut units = 0u64;
    for bytes in data.windows(4) {
        if bytes[..3] == [0, 0, 1] {
            let kind = if hevc {
                (bytes[3] >> 1) & 63
            } else {
                bytes[3] & 31
            };
            units |= 1 << kind;
            let has = |n: u8| units & (1u64 << n) != 0;
            if hevc {
                if has(32) && has(33) && has(34) && (has(19) || has(20) || has(21)) {
                    return true;
                }
            } else if has(7) && has(8) && has(5) {
                return true;
            }
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vp9_viewer_gets_a_keyframe_on_start_and_refresh() {
        let mut encoder = Encoder::new(64, 48, 30, false, false).unwrap();
        let rgba = [0x80; 64 * 48 * 4];
        for (pts, refresh) in [(17, false), (50, false), (84, true)] {
            let video = encoder.encode(&rgba, pts, refresh).unwrap();
            assert_eq!(video.display, 0);
            let packet = &video.vp9s().frames[0];
            assert_eq!(packet.pts, pts);
            assert!(!packet.data.is_empty());
            if pts == 17 || refresh {
                assert!(packet.key);
                assert_eq!(&packet.data[1..4], &[0x49, 0x83, 0x42]);
            }
        }
    }

    #[test]
    fn invalid_dimensions_and_short_capture_are_rejected() {
        assert!(Encoder::new(u32::MAX, 48, 30, false, false).is_err());
        let mut encoder = Encoder::new(64, 48, 30, true, true).unwrap();
        assert!(encoder.encode(&[0; 4], 0, false).is_err());
    }
}
