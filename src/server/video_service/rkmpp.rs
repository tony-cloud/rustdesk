use super::{CodecFormat, GenericService, HashSet, ResultType, Service};
use scrap::hwcodec::RkmppEncodeError;

#[derive(Default)]
pub(super) struct EncoderFailures {
    h264: HashSet<i32>,
    hevc: HashSet<i32>,
}

impl EncoderFailures {
    pub(super) fn selected_codec(
        &self,
        service: &GenericService,
        codec: CodecFormat,
    ) -> CodecFormat {
        let subscribers = match codec {
            CodecFormat::H264 => &self.h264,
            CodecFormat::H265 => &self.hevc,
            _ => return codec,
        };
        if subscribers.iter().any(|id| service.is_subed(*id)) {
            CodecFormat::VP9
        } else {
            codec
        }
    }

    pub(super) fn record_error<T>(
        &mut self,
        service: &GenericService,
        result: ResultType<T>,
    ) -> ResultType<T> {
        if let Err(err) = &result {
            if let Some(RkmppEncodeError::Failed(codec) | RkmppEncodeError::Pending(codec)) =
                err.downcast_ref::<RkmppEncodeError>()
            {
                self.record(service, *codec);
            }
        }
        result
    }

    pub(super) fn record(&mut self, service: &GenericService, codec: CodecFormat) {
        match codec {
            CodecFormat::H264 => self.h264 = service.subscriber_ids(),
            CodecFormat::H265 => self.hevc = service.subscriber_ids(),
            _ => {}
        }
    }
}
