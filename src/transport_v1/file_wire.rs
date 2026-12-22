use super::{file_scope::Phase, viewer_file_io::METADATA_BYTES};
use base::message_proto::{FileDirectory, FileEntry};
use hbb_common::{
    anyhow::{anyhow, bail, ensure},
    protobuf::{rt::WireType, CodedInputStream},
    ResultType,
};

// Includes the wire frame, decoded strings and vector growth before handing the
// directory vector to its consumer. Writer credit is accounted separately.
const PARSED_METADATA_BYTES: usize = 9 * METADATA_BYTES;

struct Field<'a> {
    tag: u32,
    value: &'a [u8],
}

fn field<'a>(input: &mut &'a [u8]) -> ResultType<Field<'a>> {
    let bytes = *input;
    let mut reader = CodedInputStream::from_bytes(bytes);
    let tag = reader
        .read_raw_tag_or_eof()?
        .ok_or_else(|| anyhow!("Missing file record field"))?;
    let ty = WireType::new(tag & 7).ok_or_else(|| anyhow!("Invalid file record field"))?;
    let (start, end) = if ty == WireType::LengthDelimited {
        let len = usize::try_from(reader.read_raw_varint32()?)?;
        let start = usize::try_from(reader.pos())?;
        (
            start,
            start
                .checked_add(len)
                .ok_or_else(|| anyhow!("Invalid file record length"))?,
        )
    } else {
        ensure!(
            matches!(ty, WireType::Varint | WireType::Fixed32 | WireType::Fixed64),
            "Unexpected file record group"
        );
        let start = usize::try_from(reader.pos())?;
        reader.skip_field(ty)?;
        (start, usize::try_from(reader.pos())?)
    };
    let value = bytes
        .get(start..end)
        .ok_or_else(|| anyhow!("Truncated file record"))?;
    *input = &bytes[end..];
    Ok(Field { tag, value })
}

fn single(mut bytes: &[u8]) -> ResultType<Field<'_>> {
    let one = field(&mut bytes)?;
    ensure!(bytes.is_empty(), "Multiple fields in file record envelope");
    Ok(one)
}

fn charge(remaining: &mut usize, bytes: usize) -> ResultType<()> {
    *remaining = remaining
        .checked_sub(bytes)
        .ok_or_else(|| anyhow!("Decoded file listing is too large"))?;
    Ok(())
}

#[derive(Default)]
struct Slots {
    len: usize,
    capacity: usize,
}

impl Slots {
    fn push<T>(&mut self, remaining: &mut usize) -> ResultType<()> {
        if self.len == self.capacity {
            let next = self
                .capacity
                .checked_mul(2)
                .ok_or_else(|| anyhow!("Too many listing entries"))?
                .max(4);
            let size = std::mem::size_of::<T>();
            // The old backing allocation remains live until the elements have moved.
            charge(
                remaining,
                next.checked_mul(size)
                    .ok_or_else(|| anyhow!("Too many listing entries"))?,
            )?;
            *remaining += self.capacity * size;
            self.capacity = next;
        }
        self.len += 1;
        Ok(())
    }
}

fn directory(mut bytes: &[u8], remaining: &mut usize) -> ResultType<()> {
    let mut slots = Slots::default();
    let mut size = 0u64;
    let (mut seen_id, mut seen_path) = (false, false);
    while !bytes.is_empty() {
        let entry = field(&mut bytes)?;
        match entry.tag {
            8 if !seen_id => seen_id = true,
            18 if !seen_path => seen_path = true,
            26 => {
                slots.push::<FileEntry>(remaining)?;
                super::admission::unique_fields(entry.value, &[8, 18, 24, 32, 40])?;
                let mut fields = entry.value;
                while !fields.is_empty() {
                    let item = field(&mut fields)?;
                    if item.tag == 32 {
                        let n = CodedInputStream::from_bytes(item.value).read_raw_varint64()?;
                        size = size
                            .checked_add(n)
                            .ok_or_else(|| anyhow!("File listing size overflow"))?;
                    }
                }
            }
            _ => bail!("Unexpected file directory field"),
        }
    }
    Ok(())
}

/// Return false for compatibility broadcasts without constructing desktop protobuf objects.
pub(crate) fn needs_dispatch(phase: Phase, bytes: &[u8]) -> ResultType<bool> {
    ensure!(
        bytes.len() <= METADATA_BYTES,
        "File record exceeds its limit"
    );
    let outer = single(bytes)?;
    match outer.tag {
        130 | 226 => return Ok(false), // Clipboard and MultiClipboards
        154 => {
            // Misc
            let misc = single(outer.value)?;
            match misc.tag {
                80 | 248 => return Ok(false), // RefreshVideo and RefreshVideoDisplay
                58 => {
                    ensure!(
                        single(misc.value)?.tag == 82,
                        "Unexpected file session option"
                    );
                    return Ok(false);
                }
                50 => super::admission::unique_fields(misc.value, &[8, 16])?,
                74 => {}
                _ => bail!("Unexpected control on a file session"),
            }
        }
        42 => super::admission::unique_fields(outer.value, &[8, 16, 24, 32])?,
        74 if phase == Phase::Login => super::admission::unique_fields(outer.value, &[10, 18])?,
        66 if phase == Phase::Login => {
            super::admission::unique_fields(outer.value, &[10, 18, 24, 32, 42, 50])?;
            let mut bytes = outer.value;
            let mut login_variants = 0;
            while !bytes.is_empty() {
                let item = field(&mut bytes)?;
                if item.tag == 50 {
                    crate::remembered::Success::parse(item.value)?;
                }
                login_variants += usize::from(matches!(item.tag, 10 | 18));
            }
            ensure!(login_variants == 1, "Ambiguous file login response");
        }
        138 if phase == Phase::Authorized => {
            let action = single(outer.value)?;
            ensure!(action.tag == 74, "Unexpected action on a file session");
            super::admission::unique_fields(action.value, &[8, 16, 24, 32])?;
            let mut bytes = action.value;
            let mut decisions = 0;
            while !bytes.is_empty() {
                decisions += usize::from(matches!(field(&mut bytes)?.tag, 24 | 32));
            }
            ensure!(decisions == 1, "Ambiguous file confirmation");
        }
        146 if phase == Phase::Authorized => {
            let result = single(outer.value)?;
            let mut remaining = PARSED_METADATA_BYTES;
            charge(&mut remaining, bytes.len() * 2)?;
            match result.tag {
                10 => directory(result.value, &mut remaining)?,
                18 => super::admission::unique_fields(result.value, &[8, 16, 26, 32, 40])?,
                26 => super::admission::unique_fields(result.value, &[8, 18, 24])?,
                34 => super::admission::unique_fields(result.value, &[8, 16])?,
                42 => {
                    super::admission::unique_fields(result.value, &[8, 16, 24, 32, 40, 48, 56, 64])?
                }
                50 => {
                    let mut slots = Slots::default();
                    let mut fields = result.value;
                    let mut seen_path = false;
                    while !fields.is_empty() {
                        let item = field(&mut fields)?;
                        match item.tag {
                            10 if !seen_path => seen_path = true,
                            18 => {
                                directory(item.value, &mut remaining)?;
                                slots.push::<FileDirectory>(&mut remaining)?;
                            }
                            _ => bail!("Unexpected empty directory field"),
                        }
                    }
                }
                56 => return Ok(false), // WindowedReadSupported
                _ => bail!("Unexpected file response"),
            }
        }
        _ => bail!("Unexpected message on a file session"),
    }
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use base::message_proto::{FileResponse, Message};
    use hbb_common::protobuf::Message as _;

    #[test]
    fn listing_is_checked_before_decoding_retained_entries() {
        let mut dir = FileDirectory::new();
        dir.entries.push(FileEntry {
            name: "a".into(),
            ..Default::default()
        });
        let mut response = FileResponse::new();
        response.set_dir(dir.clone());
        let mut message = Message::new();
        message.set_file_response(response);
        let bytes = message.write_to_bytes().unwrap();
        assert!(needs_dispatch(Phase::Authorized, &bytes).unwrap());
        assert!(needs_dispatch(Phase::Login, &bytes).is_err());
        let duplicate = [bytes.as_slice(), bytes.as_slice()].concat();
        assert!(needs_dispatch(Phase::Authorized, &duplicate).is_err());

        dir.entries =
            vec![FileEntry::new(); PARSED_METADATA_BYTES / std::mem::size_of::<FileEntry>() + 1];
        let mut response = FileResponse::new();
        response.set_dir(dir);
        message.set_file_response(response);
        let bytes = message.write_to_bytes().unwrap();
        assert!(bytes.len() < METADATA_BYTES);
        assert!(needs_dispatch(Phase::Authorized, &bytes).is_err());
    }
}
