use super::{anyhow, log, video_frame, ResultType, VideoHandler, MAX_DECODE_FAIL_COUNTER};

impl VideoHandler {
    pub(super) fn waiting_for_rkmpp_keyframe(&self, frame: &video_frame::Union) -> bool {
        if !self.first_frame || !self.decoder.rkmpp_failed() {
            return false;
        }
        !starts_with_keyframe(frame)
    }

    pub(super) fn recover_rkmpp(
        &mut self,
        frame: &video_frame::Union,
        result: &ResultType<bool>,
    ) -> Option<ResultType<bool>> {
        if !self.decoder.uses_rkmpp() || matches!(result, Ok(true)) {
            return None;
        }
        let pending = self.fail_counter.saturating_add(1);
        if matches!(result, Ok(false)) && pending < MAX_DECODE_FAIL_COUNTER {
            if self.record && self.rgb.w > 0 && self.rgb.h > 0 {
                if let Some(recorder) = self.recorder.lock().unwrap().as_mut() {
                    if let Err(err) = recorder.write_frame(frame, self.rgb.w, self.rgb.h) {
                        log::trace!("Failed to record pending RKMPP packet ({err:#})");
                    }
                }
            }
            self.fail_counter = pending;
            if self.first_frame || starts_with_keyframe(frame) {
                return Some(Err(anyhow!("RKMPP decoder is waiting for a frame")));
            }
            return Some(Ok(false));
        }
        if let Err(err) = self.decoder.fallback_rkmpp() {
            log::warn!("Failed to open software decoder ({err:#})");
            return None;
        }
        self.fail_counter = 0;
        self.first_frame = true;
        Some(Err(anyhow!(
            "RKMPP decoder switched to software ({result:?})"
        )))
    }
}

fn starts_with_keyframe(frame: &video_frame::Union) -> bool {
    match frame {
        video_frame::Union::H264s(frames)
        | video_frame::Union::H265s(frames)
        | video_frame::Union::Vp8s(frames)
        | video_frame::Union::Vp9s(frames)
        | video_frame::Union::Av1s(frames) => {
            frames.frames.first().is_some_and(|packet| packet.key)
        }
        _ => false,
    }
}
