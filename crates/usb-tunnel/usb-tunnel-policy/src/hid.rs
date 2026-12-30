use std::fmt;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HidError {
    Truncated,
    UnsupportedItem,
    InvalidItem,
    MissingApplication,
    InvalidUsage,
    Unbalanced,
    LimitExceeded,
}

impl fmt::Display for HidError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "USB HID report descriptor error: {self:?}")
    }
}

impl std::error::Error for HidError {}

/// Extract top-level applications without expanding report counts or usage ranges.
/// Reject ambiguous collections so a later input application cannot be hidden.
pub fn parse_hid_applications(mut bytes: &[u8]) -> Result<Vec<(u16, u16)>, HidError> {
    use HidError::*;
    if bytes.len() > u16::MAX as usize {
        return Err(LimitExceeded);
    }
    let mut page = 0u16;
    let mut stack = Vec::new();
    let mut depth = 0usize;
    let mut usages = Vec::new();
    let mut short_usage = false;
    let mut minimum = None;
    let mut range = false;
    let mut applications = Vec::new();
    while let Some((&prefix, rest)) = bytes.split_first() {
        let size = [0, 1, 2, 4][(prefix & 3) as usize];
        let mut data = [0u8; 4];
        data[..size].copy_from_slice(rest.get(..size).ok_or(Truncated)?);
        bytes = &rest[size..];
        let value = u32::from_le_bytes(data);
        let tag = prefix & 0xfc;
        let previous_page = page;
        match tag {
            0x04 if size != 0 => page = u16::try_from(value).map_err(|_| InvalidUsage)?,
            0xa4 if size == 0 => {
                if stack.len() == 64 {
                    return Err(LimitExceeded);
                }
                stack.push(page);
            }
            0xb4 if size == 0 => page = stack.pop().ok_or(Unbalanced)?,
            0x08 | 0x18 | 0x28 if size != 0 => {
                let usage = (
                    if size == 4 {
                        (value >> 16) as u16
                    } else {
                        page
                    },
                    value as u16,
                );
                match tag {
                    0x08 => {
                        short_usage |= size != 4;
                        usages.push(usage);
                    }
                    0x18 if minimum.is_none() => minimum = Some(usage),
                    0x28 => {
                        let (p, low) = minimum.take().ok_or(InvalidUsage)?;
                        if p != usage.0 || low > usage.1 {
                            return Err(InvalidUsage);
                        }
                        range = true;
                    }
                    _ => return Err(InvalidUsage),
                }
            }
            0x80 | 0x90 | 0xa0 | 0xb0 | 0xc0 => {
                if minimum.is_some() {
                    return Err(InvalidUsage);
                }
                match tag {
                    0xa0 if size == 1 => {
                        if depth == 0 {
                            if value != 1 || usages.is_empty() || range {
                                return Err(MissingApplication);
                            }
                            if usages.iter().any(|&(p, _)| p == 0) {
                                return Err(InvalidUsage);
                            }
                            applications.append(&mut usages);
                        }
                        depth += 1;
                    }
                    0xc0 if size == 0 => depth = depth.checked_sub(1).ok_or(Unbalanced)?,
                    0x80 | 0x90 | 0xb0 if depth != 0 && size != 0 => {}
                    _ => return Err(InvalidItem),
                }
                // Local items expire at every Main item, including nested collections.
                usages.clear();
                short_usage = false;
                range = false;
            }
            0x84 if size != 1 || value == 0 => return Err(InvalidItem),
            // Other globals and designator/string locals do not affect usage resolution.
            0x14 | 0x24 | 0x34 | 0x44 | 0x54 | 0x64 | 0x74 | 0x84 | 0x94 | 0x38 | 0x48 | 0x58
            | 0x78 | 0x88 | 0x98
                if size != 0 => {}
            _ => return Err(UnsupportedItem),
        }
        // Linux may resolve short usages against the page at Collection time.
        if depth == 0 && short_usage && page != previous_page {
            return Err(InvalidUsage);
        }
    }
    if depth != 0 || !stack.is_empty() || minimum.is_some() || range || !usages.is_empty() {
        return Err(Unbalanced);
    }
    if applications.is_empty() {
        return Err(MissingApplication);
    }
    Ok(applications)
}
