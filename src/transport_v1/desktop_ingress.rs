use super::vp8::{self, MAX_RECORD_BYTES, MAX_RECORD_PICTURES, RECORD_OVERHEAD};
use base::message_proto::Message;
use hbb_common::{
    anyhow::{anyhow, bail, ensure},
    protobuf::{rt::WireType, CodedInputStream, Message as _},
    sodiumoxide::crypto::secretbox::MACBYTES,
    ResultType,
};

pub(crate) const MAX_DESKTOP_PLAINTEXT: usize = 1024 * 1024;
pub(crate) const MAX_DESKTOP_CONTROL: usize = 4 * 1024;
pub(crate) const MAX_CONTROL_PLAINTEXT: usize = MAX_DESKTOP_CONTROL - MACBYTES - 4;
pub(crate) const MAX_DISPLAYS: usize = 2;

const WIDTH: u64 = 1280;
const HEIGHT: u64 = 720;
const MAX_MODIFIERS: usize = 16;
const MAX_RESOLUTIONS: usize = 64;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum DesktopRole {
    Host,
    Viewer,
}

impl DesktopRole {
    pub(super) fn peer(self) -> Self {
        match self {
            Self::Host => Self::Viewer,
            Self::Viewer => Self::Host,
        }
    }

    pub(super) fn from_client(self) -> bool {
        self == Self::Viewer
    }
}

#[derive(Clone, Copy, Eq, PartialEq)]
pub(crate) enum DesktopPhase {
    Login,
    Active,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum DesktopRecord {
    LoginSuccess,
    Application,
    CaptureSet,
    Delay,
    Video(i32),
}

struct Field<'a> {
    tag: u32,
    body: &'a [u8],
}

impl Field<'_> {
    fn uint(&self) -> ResultType<u64> {
        Ok(CodedInputStream::from_bytes(self.body).read_raw_varint64()?)
    }
}

fn field<'a>(bytes: &mut &'a [u8]) -> ResultType<Field<'a>> {
    let input = *bytes;
    let mut reader = CodedInputStream::from_bytes(input);
    let tag = reader
        .read_raw_tag_or_eof()?
        .ok_or_else(|| anyhow!("Missing desktop record field"))?;
    let ty = WireType::new(tag & 7).ok_or_else(|| anyhow!("Invalid desktop record field"))?;
    let (start, end) = if ty == WireType::LengthDelimited {
        let len = usize::try_from(reader.read_raw_varint32()?)?;
        let start = usize::try_from(reader.pos())?;
        (
            start,
            start
                .checked_add(len)
                .ok_or_else(|| anyhow!("Invalid desktop record length"))?,
        )
    } else {
        ensure!(
            matches!(ty, WireType::Varint | WireType::Fixed32 | WireType::Fixed64),
            "Unexpected desktop protobuf group"
        );
        let start = usize::try_from(reader.pos())?;
        reader.skip_field(ty)?;
        (start, usize::try_from(reader.pos())?)
    };
    let body = input
        .get(start..end)
        .ok_or_else(|| anyhow!("Truncated desktop record"))?;
    *bytes = &input[end..];
    Ok(Field { tag, body })
}

fn one(mut bytes: &[u8]) -> ResultType<Field<'_>> {
    let item = field(&mut bytes)?;
    ensure!(bytes.is_empty(), "Multiple desktop record variants");
    Ok(item)
}

fn fields<'a>(
    mut bytes: &'a [u8],
    allowed: &[u32],
    repeated: &[u32],
    mut inspect: impl FnMut(Field<'a>) -> ResultType<()>,
) -> ResultType<()> {
    let mut seen = 0u64;
    while !bytes.is_empty() {
        let item = field(&mut bytes)?;
        if !repeated.contains(&item.tag) {
            ensure!(
                allowed.contains(&item.tag),
                "Unexpected desktop record field"
            );
            let mask = 1u64 << (item.tag >> 3);
            ensure!(seen & mask == 0, "Repeated desktop record field");
            seen |= mask;
        }
        inspect(item)?;
    }
    Ok(())
}

fn simple(bytes: &[u8], allowed: &[u32]) -> ResultType<()> {
    fields(bytes, allowed, &[], |_| Ok(()))
}

fn repeated_int(
    item: &Field<'_>,
    count: &mut usize,
    maximum: usize,
    ceiling: u64,
) -> ResultType<()> {
    let mut reader = CodedInputStream::from_bytes(item.body);
    while !reader.eof()? {
        *count += 1;
        ensure!(
            *count <= maximum && reader.read_raw_varint64()? <= ceiling,
            "Desktop list exceeds its envelope"
        );
    }
    Ok(())
}

fn display_index(value: u64) -> ResultType<i32> {
    ensure!(value < MAX_DISPLAYS as u64, "Unsupported desktop display");
    Ok(value as i32)
}

fn dimensions(width: u64, height: u64) -> ResultType<()> {
    ensure!(
        width == WIDTH && height == HEIGHT,
        "Unsupported desktop dimensions"
    );
    Ok(())
}

fn resolutions(bytes: &[u8]) -> ResultType<()> {
    let mut count = 0;
    fields(bytes, &[], &[10], |item| {
        count += 1;
        ensure!(count <= MAX_RESOLUTIONS, "Too many desktop resolutions");
        simple(item.body, &[8, 16])
    })
}

fn display(bytes: &[u8], switching: bool) -> ResultType<()> {
    let mut size = (0, 0);
    let allowed: &[u32] = if switching {
        &[8, 16, 24, 32, 40, 48, 58, 66]
    } else {
        &[8, 16, 24, 32, 42, 48, 56, 66, 73]
    };
    fields(bytes, allowed, &[], |item| {
        match (switching, item.tag) {
            (true, 8) => {
                display_index(item.uint()?)?;
            }
            (false, 24) | (true, 32) => size.0 = item.uint()?,
            (false, 32) | (true, 40) => size.1 = item.uint()?,
            (true, 58) => resolutions(item.body)?,
            (_, 66) => simple(item.body, &[8, 16])?,
            _ => {}
        }
        Ok(())
    })?;
    dimensions(size.0, size.1)
}

fn switch_request(bytes: &[u8]) -> ResultType<()> {
    let mut size = (0, 0);
    fields(bytes, &[8, 32, 40], &[], |item| {
        match item.tag {
            8 => {
                display_index(item.uint()?)?;
            }
            32 => size.0 = item.uint()?,
            40 => size.1 = item.uint()?,
            _ => {}
        }
        Ok(())
    })?;
    if size == (0, 0) {
        return Ok(());
    }
    dimensions(size.0, size.1)
}

fn encoding(bytes: &[u8]) -> ResultType<()> {
    fields(bytes, &[8, 16, 24, 32, 42], &[], |item| {
        if item.tag == 42 {
            simple(item.body, &[8, 16, 24, 32, 40])?;
        }
        Ok(())
    })
}

fn option(bytes: &[u8]) -> ResultType<()> {
    fields(
        bytes,
        &[
            8, 16, 24, 32, 40, 48, 56, 64, 72, 82, 88, 96, 120, 128, 136, 144, 152,
        ],
        &[],
        |item| {
            if item.tag == 82 {
                fields(item.body, &[8, 16, 24, 32, 40, 48, 58, 64], &[], |item| {
                    if item.tag == 58 {
                        simple(item.body, &[8, 16, 24, 32, 40])?;
                    }
                    Ok(())
                })?;
            } else if item.tag == 88 {
                ensure!(
                    item.uint()? <= 30,
                    "Desktop frame rate exceeds its envelope"
                );
            }
            Ok(())
        },
    )
}

fn peer_info(bytes: &[u8], initial: bool) -> ResultType<()> {
    let (mut count, mut current) = (0, 0);
    fields(
        bytes,
        &[10, 18, 26, 40, 48, 58, 74, 82, 90, 98],
        &[34],
        |item| {
            match item.tag {
                34 => {
                    count += 1;
                    ensure!(count <= MAX_DISPLAYS, "Too many desktop displays");
                    display(item.body, false)?;
                }
                40 => current = display_index(item.uint()?)? as usize,
                74 => simple(item.body, &[8, 16, 24])?,
                82 => encoding(item.body)?,
                90 => resolutions(item.body)?,
                _ => {}
            }
            Ok(())
        },
    )?;
    ensure!(
        (!initial && count == 0) || current < count,
        "Missing desktop display"
    );
    Ok(())
}

fn login_response(bytes: &[u8]) -> ResultType<DesktopRecord> {
    let mut result = None;
    fields(bytes, &[10, 18, 24, 32, 42, 50], &[], |item| {
        match item.tag {
            50 => {
                crate::remembered::Success::parse(item.body)?;
            }
            10 | 18 => {
                ensure!(result.is_none(), "Ambiguous desktop login response");
                result = Some(if item.tag == 18 {
                    peer_info(item.body, true)?;
                    DesktopRecord::LoginSuccess
                } else {
                    DesktopRecord::Application
                });
            }
            _ => {}
        }
        Ok(())
    })?;
    result.ok_or_else(|| anyhow!("Missing desktop login result"))
}

fn login_request(bytes: &[u8]) -> ResultType<()> {
    fields(
        bytes,
        &[
            10, 18, 34, 42, 50, 72, 80, 90, 98, 106, 114, 138, 146, 152, 162,
        ],
        &[],
        |item| match item.tag {
            50 => option(item.body),
            98 => simple(item.body, &[10, 18]),
            162 => crate::remembered::Request::parse(item.body).map(|_| ()),
            _ => Ok(()),
        },
    )
}

fn input(tag: u32, bytes: &[u8]) -> ResultType<()> {
    let mut modifiers = 0;
    match tag {
        82 => fields(bytes, &[8, 16, 24], &[32, 34], |item| {
            check_modifiers(item, 32, 34, &mut modifiers)
        }),
        122 => {
            let mut key = false;
            fields(bytes, &[8, 16, 24, 32, 40, 50, 56, 72], &[64, 66], |item| {
                if matches!(item.tag, 24 | 32 | 40 | 50 | 56) {
                    ensure!(!key, "Ambiguous desktop key");
                    key = true;
                }
                check_modifiers(item, 64, 66, &mut modifiers)
            })
        }
        210 => fields(bytes, &[10], &[16, 18], |item| {
            if item.tag == 10 {
                let touch = one(item.body)?;
                return match touch.tag {
                    10 => simple(touch.body, &[8]),
                    18 | 26 | 34 => simple(touch.body, &[8, 16]),
                    _ => bail!("Unknown desktop touch event"),
                };
            }
            check_modifiers(item, 16, 18, &mut modifiers)
        }),
        _ => bail!("Unsupported desktop input"),
    }
}

fn check_modifiers(
    item: Field<'_>,
    unpacked: u32,
    packed: u32,
    count: &mut usize,
) -> ResultType<()> {
    if item.tag == unpacked || item.tag == packed {
        repeated_int(&item, count, MAX_MODIFIERS, 101)?;
    }
    Ok(())
}

fn cursor(bytes: &[u8]) -> ResultType<()> {
    let (mut x, mut y, mut width, mut height) = (0, 0, 0, 0);
    let mut colors = &[][..];
    fields(bytes, &[8, 16, 24, 32, 40, 50], &[], |item| {
        match item.tag {
            16 => x = item.uint()?,
            24 => y = item.uint()?,
            32 => width = item.uint()?,
            40 => height = item.uint()?,
            50 => colors = item.body,
            _ => {}
        }
        Ok(())
    })?;
    ensure!(
        (1..=512).contains(&width)
            && (1..=512).contains(&height)
            && x & 1 == 0
            && y & 1 == 0
            && x / 2 < width
            && y / 2 < height,
        "Desktop cursor exceeds its decoded envelope"
    );
    let decoded = width * height * 4;
    ensure!(
        colors.len() <= zstd::zstd_safe::compress_bound(decoded as usize)
            && zstd::zstd_safe::get_frame_content_size(colors)
                .ok()
                .flatten()
                == Some(decoded)
            && zstd::zstd_safe::find_frame_compressed_size(colors).ok() == Some(colors.len()),
        "Desktop cursor has an invalid compressed size"
    );
    Ok(())
}

fn capture_displays(bytes: &[u8]) -> ResultType<()> {
    let mut counts = [0; 3];
    fields(bytes, &[], &[8, 10, 16, 18, 24, 26], |item| {
        let index = ((item.tag >> 3) - 1) as usize;
        repeated_int(
            &item,
            &mut counts[index],
            MAX_DISPLAYS,
            MAX_DISPLAYS as u64 - 1,
        )
    })
}

fn capture_set(bytes: &[u8]) -> ResultType<()> {
    if bytes.is_empty() {
        return Ok(());
    }
    let packed = one(bytes)?;
    ensure!(
        packed.tag == 26
            && (1..=MAX_DISPLAYS).contains(&packed.body.len())
            && bytes.len() == packed.body.len() + 2
            && packed
                .body
                .iter()
                .all(|&index| usize::from(index) < MAX_DISPLAYS)
            && packed.body.windows(2).all(|pair| pair[0] < pair[1]),
        "Invalid desktop capture set"
    );
    Ok(())
}

fn back_notification(bytes: &[u8]) -> ResultType<()> {
    let mut state = false;
    fields(bytes, &[8, 16, 26, 34], &[], |item| {
        if matches!(item.tag, 8 | 16) {
            ensure!(!state, "Ambiguous desktop state notification");
            state = true;
        }
        Ok(())
    })
}

fn misc(role: DesktopRole, phase: DesktopPhase, bytes: &[u8]) -> ResultType<DesktopRecord> {
    use DesktopRole::{Host, Viewer};
    let item = one(bytes)?;
    if phase == DesktopPhase::Login {
        match (role, item.tag) {
            (_, 74) => Ok(()), // CloseReason
            (Host, 58) => option(item.body),
            (Viewer, 50) => simple(item.body, &[8, 16]),
            (Viewer, 106) => back_notification(item.body),
            _ => bail!("Unexpected desktop login control"),
        }?;
        return Ok(DesktopRecord::Application);
    }
    match (role, item.tag) {
        (_, 34) => simple(item.body, &[10]), // ChatMessage
        (_, 74) => Ok(()),                   // CloseReason
        (Host, 42) => switch_request(item.body),
        (Host, 58) => option(item.body),
        (Host, 80 | 96 | 224 | 312) => Ok(()), // Refresh, fetched, FPS, cursor request
        (Host, 242) => capture_displays(item.body),
        (Host, 248) => {
            display_index(item.uint()?)?;
            Ok(())
        }
        (Host, 298) => fields(item.body, &[8], &[], |item| {
            display_index(item.uint()?)?;
            Ok(())
        }),
        (Viewer, 42) => display(item.body, true),
        (Viewer, 50) => simple(item.body, &[8, 16]),
        (Viewer, 120 | 128 | 160) => Ok(()), // UAC, elevated window, portable service
        (Viewer, 106) => back_notification(item.body),
        (Viewer, 242) => {
            ensure!(
                bytes.len() == item.body.len() + 3,
                "Invalid desktop capture set envelope"
            );
            capture_set(item.body)?;
            return Ok(DesktopRecord::CaptureSet);
        }
        (Viewer, 274) => encoding(item.body),
        (Viewer, 304) => {
            display_index(item.uint()?)?;
            Ok(())
        }
        _ => bail!("Unsupported desktop control or direction"),
    }?;
    Ok(DesktopRecord::Application)
}

fn vp8_record(bytes: &[u8]) -> ResultType<i32> {
    let mut display = 0;
    let mut pictures = 0;
    let mut last = None;
    let mut payload_bytes = 0;
    fields(bytes, &[98, 112], &[], |item| {
        if item.tag == 112 {
            display = display_index(item.uint()?)?;
            return Ok(());
        }
        fields(item.body, &[], &[10], |item| {
            pictures += 1;
            ensure!(
                pictures <= MAX_RECORD_PICTURES,
                "Too many desktop video packets"
            );
            let (mut data, mut key, mut pts) = (&[][..], false, 0);
            fields(item.body, &[10, 16, 24], &[], |item| {
                match item.tag {
                    10 => data = item.body,
                    16 => {
                        let value = item.uint()?;
                        ensure!(value <= 1, "Invalid VP8 key flag");
                        key = value != 0;
                    }
                    24 => pts = i64::try_from(item.uint()?)?,
                    _ => {}
                }
                Ok(())
            })?;
            payload_bytes += data.len();
            ensure!(
                payload_bytes <= MAX_RECORD_BYTES - RECORD_OVERHEAD,
                "Desktop VP8 payload exceeds its envelope"
            );
            ensure!(
                last.map_or(true, |last| pts > last),
                "Unordered VP8 packets"
            );
            last = Some(pts);
            vp8::check_picture(data, key)?;
            Ok(())
        })
    })?;
    ensure!(pictures > 0, "Missing VP8 pictures");
    Ok(display)
}

/// The recipient is the endpoint that will interpret the record.
pub(crate) fn preflight(
    recipient: DesktopRole,
    phase: DesktopPhase,
    bytes: &[u8],
) -> ResultType<DesktopRecord> {
    use DesktopRole::{Host, Viewer};
    ensure!(
        bytes.len() <= MAX_DESKTOP_PLAINTEXT,
        "Desktop plaintext exceeds its envelope"
    );
    let outer = one(bytes)?;
    if !matches!(outer.tag, 50 | 98) {
        ensure!(
            bytes.len() <= MAX_CONTROL_PLAINTEXT,
            "Desktop control exceeds its envelope"
        );
    }
    if outer.tag == 42 {
        simple(outer.body, &[8, 16, 24, 32])?;
        return Ok(DesktopRecord::Delay);
    }
    if outer.tag == 154 {
        let kind = misc(recipient, phase, outer.body)?;
        if kind == DesktopRecord::CaptureSet {
            ensure!(
                bytes.len() == outer.body.len() + 3,
                "Invalid desktop capture set envelope"
            );
        }
        return Ok(kind);
    }
    match (recipient, phase, outer.tag) {
        (Host, DesktopPhase::Login, 58) => login_request(outer.body)?,
        (Host, DesktopPhase::Login, 218) => simple(outer.body, &[10, 18, 24])?,
        (Viewer, DesktopPhase::Login, 66) => return login_response(outer.body),
        (Viewer, DesktopPhase::Login, 74) => simple(outer.body, &[10, 18])?,
        (Viewer, _, 170) => simple(outer.body, &[10, 18, 26, 34])?,
        (Host, DesktopPhase::Active, 82 | 122 | 210) => input(outer.tag, outer.body)?,
        (Viewer, DesktopPhase::Active, 50) => {
            ensure!(
                bytes.len() <= MAX_RECORD_BYTES - MACBYTES - 4,
                "Desktop VP8 record exceeds its envelope"
            );
            return Ok(DesktopRecord::Video(vp8_record(outer.body)?));
        }
        (Viewer, DesktopPhase::Active, 98) => cursor(outer.body)?,
        (Viewer, DesktopPhase::Active, 106) => simple(outer.body, &[8, 16])?,
        (Viewer, DesktopPhase::Active, 112) => {}
        (Viewer, DesktopPhase::Active, 202) => peer_info(outer.body, false)?,
        _ => bail!("Unsupported desktop record or direction"),
    }
    Ok(DesktopRecord::Application)
}

pub(crate) fn decode(
    recipient: DesktopRole,
    phase: DesktopPhase,
    bytes: &[u8],
) -> ResultType<(DesktopRecord, Message)> {
    let kind = preflight(recipient, phase, bytes)?;
    Ok((kind, Message::parse_from_bytes(bytes)?))
}

#[cfg(test)]
mod tests {
    use super::*;
    use base::message_proto::{EncodedVideoFrame, EncodedVideoFrames, VideoFrame};

    #[test]
    fn capture_confirmation_accepts_only_the_active_canonical_set() {
        let envelope = |body: &[u8]| {
            let mut message = vec![0x9a, 1, body.len() as u8 + 3, 0xf2, 1, body.len() as u8];
            message.extend_from_slice(body);
            message
        };
        for body in [&[][..], &[26, 2, 0, 1]] {
            let bytes = envelope(body);
            assert_eq!(
                preflight(DesktopRole::Viewer, DesktopPhase::Active, &bytes).unwrap(),
                DesktopRecord::CaptureSet
            );
            assert!(preflight(DesktopRole::Viewer, DesktopPhase::Login, &bytes).is_err());
            assert_eq!(
                preflight(DesktopRole::Host, DesktopPhase::Active, &bytes).unwrap(),
                DesktopRecord::Application
            );
        }
        for body in [
            &[10, 1, 0][..],
            &[18, 1, 0],
            &[24, 0],
            &[26, 0],
            &[26, 1, 0, 26, 1, 1],
            &[26, 2, 0, 0],
            &[26, 2, 1, 0],
            &[26, 1, 2],
            &[26, 2, 0x80, 0],
        ] {
            let bytes = envelope(body);
            assert!(preflight(DesktopRole::Viewer, DesktopPhase::Active, &bytes).is_err());
        }
    }

    #[test]
    fn vp8_is_checked_before_dispatch_and_only_reaches_a_viewer() {
        let mut video = VideoFrame::new();
        video.set_vp8s(EncodedVideoFrames {
            frames: vec![EncodedVideoFrame {
                data: vec![48, 0, 0, 0x9d, 0x01, 0x2a, 0, 5, 208, 2, 0, 0].into(),
                key: true,
                ..Default::default()
            }],
            ..Default::default()
        });
        let mut message = Message::new();
        message.set_video_frame(video.clone());
        let bytes = message.write_to_bytes().unwrap();
        assert_eq!(
            preflight(DesktopRole::Viewer, DesktopPhase::Active, &bytes).unwrap(),
            DesktopRecord::Video(0)
        );
        assert!(preflight(DesktopRole::Host, DesktopPhase::Active, &bytes).is_err());

        let packets = &mut video.mut_vp8s().frames;
        let packet = packets[0].clone();
        for pts in 1..=MAX_RECORD_PICTURES {
            packets.push(EncodedVideoFrame {
                pts: pts as i64,
                ..packet.clone()
            });
        }
        message.set_video_frame(video);
        let bytes = message.write_to_bytes().unwrap();
        assert!(preflight(DesktopRole::Viewer, DesktopPhase::Active, &bytes).is_err());
    }
}
