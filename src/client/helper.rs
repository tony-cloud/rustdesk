use base::message_proto::{Message, VoiceCallRequest, VoiceCallResponse};
use hbb_common::get_time;
use scrap::CodecFormat;
use std::collections::HashMap;

#[derive(Debug, Default)]
pub struct QualityStatus {
    pub speed: Option<String>,
    pub fps: HashMap<usize, i32>,
    pub delay: Option<i32>,
    pub target_bitrate: Option<i32>,
    pub codec_format: Option<CodecFormat>,
    pub chroma: Option<String>,
    pub codec_hw_decode: Option<bool>,
    pub codec_hw_encode: Option<bool>,
}

#[inline]
pub fn decode_hw_encode(hw_encode: u32) -> Option<bool> {
    match hw_encode {
        1 => Some(false),
        2 => Some(true),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::decode_hw_encode;

    #[test]
    fn decode_hw_encode_distinguishes_unknown_software_and_hardware() {
        assert_eq!(decode_hw_encode(0), None);
        assert_eq!(decode_hw_encode(1), Some(false));
        assert_eq!(decode_hw_encode(2), Some(true));
        assert_eq!(decode_hw_encode(3), None);
    }
}

#[inline]
pub fn new_voice_call_request(is_connect: bool) -> Message {
    let mut req = VoiceCallRequest::new();
    req.is_connect = is_connect;
    req.req_timestamp = get_time();
    let mut msg = Message::new();
    msg.set_voice_call_request(req);
    msg
}

#[inline]
pub fn new_voice_call_response(request_timestamp: i64, accepted: bool) -> Message {
    let mut resp = VoiceCallResponse::new();
    resp.accepted = accepted;
    resp.req_timestamp = request_timestamp;
    resp.ack_timestamp = get_time();
    let mut msg = Message::new();
    msg.set_voice_call_response(resp);
    msg
}
