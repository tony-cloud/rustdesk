use super::{device_path, invalid, network, number};
use crate::{descriptor_facts, DeviceInfo};
use std::{
    fs::{self, File},
    io::{self, Read},
    num::NonZeroU32,
    os::{fd::AsRawFd, unix::fs::MetadataExt},
    path::Path,
};
use usb_tunnel_proto::{Descriptor, DescriptorSnapshot};

fn read_descriptors(data: &[u8]) -> io::Result<Vec<Descriptor>> {
    let device = data
        .get(..18)
        .ok_or_else(|| invalid("short USB device descriptor"))?;
    let mut descriptors = vec![Descriptor {
        kind: 1,
        index: 0,
        w_index: 0,
        data: device.to_vec(),
    }];
    let mut rest = &data[18..];
    for index in 0..device[17] {
        if rest.len() < 9 {
            return Err(invalid("missing USB configuration"));
        }
        let len = usize::from(u16::from_le_bytes([rest[2], rest[3]]));
        if !(9..=rest.len()).contains(&len) {
            return Err(invalid("truncated USB configuration"));
        }
        descriptors.push(Descriptor {
            kind: 2,
            index,
            w_index: 0,
            data: rest[..len].to_vec(),
        });
        rest = &rest[len..];
    }
    if !rest.is_empty() {
        return Err(invalid("unexpected trailing USB descriptors"));
    }
    Ok(descriptors)
}

fn speed(path: &Path) -> io::Result<u32> {
    match fs::read_to_string(path.join("speed"))?.trim() {
        "1.5" => Ok(1),
        "12" => Ok(2),
        "480" => Ok(3),
        "5000" => Ok(5),
        "10000" | "20000" => Ok(6),
        _ => Err(invalid("unsupported USB speed")),
    }
}

pub(super) fn identity(path: &Path) -> io::Result<(String, u32)> {
    let inode = path.metadata()?.ino();
    let bus = number(&path.join("busnum"))?;
    let dev = number(&path.join("devnum"))?;
    if !(1..=65535).contains(&bus) || !(1..=127).contains(&dev) {
        return Err(invalid("invalid USB bus or device number"));
    }
    let devid = (bus << 16) | dev;
    Ok((format!("{inode:x}-{devid:08x}"), devid))
}

fn report(interface: &Path) -> io::Result<Option<Descriptor>> {
    let mut result = None;
    for item in fs::read_dir(interface)? {
        let item = item?;
        if !item.file_type()?.is_dir() || !item.file_name().as_encoded_bytes().starts_with(b"0003:")
        {
            continue;
        }
        if result.is_some() {
            return Ok(None); // ambiguous HID evidence
        }
        let data = fs::read(item.path().join("report_descriptor"))?;
        let n = fs::read_to_string(interface.join("bInterfaceNumber"))?;
        let n = u8::from_str_radix(n.trim(), 16).map_err(|_| invalid("invalid HID interface"))?;
        result = Some(Descriptor {
            kind: 0x22,
            index: 0,
            w_index: n.into(),
            data,
        });
    }
    Ok(result)
}

pub(super) fn inspect(
    port: &str,
    session: Option<NonZeroU32>,
) -> io::Result<(DeviceInfo, DescriptorSnapshot)> {
    let path = device_path(port)?.canonicalize()?;
    let (id, devid) = identity(&path)?;
    let mut bytes = Vec::new();
    File::open(path.join("descriptors"))?
        .take((1 << 20) + 1)
        .read_to_end(&mut bytes)?;
    let mut snapshot = DescriptorSnapshot {
        devid,
        speed: speed(&path)?,
        descriptors: read_descriptors(&bytes)?,
    };
    let mut interfaces = Vec::new();
    let prefix = format!("{port}:");
    for item in fs::read_dir(&path)? {
        let item = item?;
        if item.file_type()?.is_dir()
            && item
                .file_name()
                .as_encoded_bytes()
                .starts_with(prefix.as_bytes())
        {
            let interface = item.path();
            match report(&interface) {
                Ok(Some(d)) => snapshot.descriptors.push(d),
                Ok(None) => {}
                Err(e) => log::trace!("HID report unavailable for {port}: {e}"),
            }
            interfaces.push(interface);
        }
    }
    snapshot
        .descriptors
        .sort_by_key(|d| (d.kind, d.index, d.w_index));
    let mut facts = descriptor_facts(&snapshot)?;
    facts.virtual_bus = Some(path.iter().any(|s| {
        let name = s.as_encoded_bytes();
        name == b"vhci_hcd" || name.starts_with(b"vhci_hcd.")
    }));
    let config = fs::read_to_string(path.join("bConfigurationValue"))?;
    let active = config.trim().parse::<u8>().ok();
    if !snapshot.descriptors.iter().any(|d| {
        d.kind == 2 && Some(d.data[5]) == active && usize::from(d.data[4]) == interfaces.len()
    }) {
        return Err(io::Error::new(
            io::ErrorKind::WouldBlock,
            "USB configuration is not ready",
        ));
    }
    match network::inspect(&path, &interfaces, session) {
        Ok(n) => facts.network = n,
        Err(e) => log::trace!("Incomplete USB network evidence for {port}: {e}"),
    }
    let mut label = format!("{:04x}:{:04x}", facts.vid, facts.pid);
    if let Ok(product) = fs::read_to_string(path.join("product")) {
        let product: String = product
            .trim()
            .chars()
            .filter(|c| !c.is_control())
            .take(100)
            .collect();
        if !product.is_empty() {
            label = format!("{product} ({label})");
        }
    }
    if identity(&path)?.0 != id {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            "USB device changed during inspection",
        ));
    }
    Ok((
        DeviceInfo {
            port: port.into(),
            id,
            facts,
            label,
        },
        snapshot,
    ))
}

// linux/usbdevice_fs.h, USBDEVFS_CONTROL = _IOWR('U', 0, struct usbdevfs_ctrltransfer).
#[repr(C)]
struct Control {
    request_type: u8,
    request: u8,
    value: u16,
    index: u16,
    length: u16,
    timeout_ms: u32,
    data: *mut u8,
}

fn get(usb: &File, kind: u8, index: u8, w_index: u16, length: u16) -> io::Result<Descriptor> {
    let mut data = vec![0; usize::from(length)];
    let mut control = Control {
        request_type: 0x80,
        request: 6,
        value: u16::from_be_bytes([kind, index]),
        index: w_index,
        length,
        timeout_ms: 150,
        data: data.as_mut_ptr(),
    };
    let code = 0xc000_5500u32 | ((std::mem::size_of::<Control>() as u32) << 16);
    // SAFETY: this synchronous ioctl receives the C layout and a writable
    // length-byte buffer, both of which live until it returns.
    let n = unsafe { libc::ioctl(usb.as_raw_fd(), code as _, &mut control) };
    if n < 0 {
        return Err(io::Error::last_os_error());
    }
    data.truncate(n as usize);
    if data.len() < 2
        || data[1] != kind
        || (kind == 3 && (data.len() % 2 != 0 || data[0] as usize != data.len()))
    {
        return Err(invalid("malformed USB descriptor response"));
    }
    Ok(Descriptor {
        kind,
        index,
        w_index,
        data,
    })
}

pub(super) fn prefetch(usb: &File, snapshot: &mut DescriptorSnapshot) {
    let device = &snapshot.descriptors[0].data;
    let version = u16::from_le_bytes([device[2], device[3]]);
    let indices = [device[14], device[15], device[16]];
    if version >= 0x0201 {
        if let Ok(header) = get(usb, 15, 0, 0, 5) {
            if header.data.len() == 5 {
                let len = u16::from_le_bytes([header.data[2], header.data[3]]);
                if (5..=4096).contains(&len) {
                    if let Ok(bos) = get(usb, 15, 0, 0, len) {
                        snapshot.descriptors.push(bos);
                        if snapshot.validate().is_err() {
                            snapshot.descriptors.pop();
                        }
                    }
                }
            }
        }
    }
    // Optional descriptors which stall or are absent remain cache misses.
    let Ok(langs) = get(usb, 3, 0, 0, 255) else {
        return;
    };
    if langs.data.len() < 4 {
        return;
    }
    let lang = u16::from_le_bytes([langs.data[2], langs.data[3]]);
    snapshot.descriptors.push(langs);
    for index in indices {
        if index != 0 && snapshot.get(3, index, lang).is_none() {
            if let Ok(s) = get(usb, 3, index, lang, 255) {
                snapshot.descriptors.push(s);
            }
        }
    }
    crate::prefetch_hid_name(snapshot, indices, lang, |index| {
        get(usb, 3, index, lang, 255).ok()
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn linux_sysfs_blob_includes_every_configuration_in_policy() {
        let mut bytes = vec![18, 1, 0, 2, 0, 0, 0, 64, 1, 2, 3, 4, 0, 1, 0, 0, 0, 2];
        for (value, class, subclass) in [(1, 0xff, 0), (2, 2, 6)] {
            bytes.extend([
                9, 2, 18, 0, 1, value, 0, 128, 1, 9, 4, 0, 0, 0, class, subclass, 0, 0,
            ]);
        }
        let snapshot = DescriptorSnapshot {
            devid: 1,
            speed: 3,
            descriptors: read_descriptors(&bytes).unwrap(),
        };
        let mut facts = descriptor_facts(&snapshot).unwrap();
        facts.virtual_bus = Some(false);
        facts.network.complete = true;
        use usb_tunnel_policy::{classify, PolicyDecision};
        assert!(matches!(
            classify(&facts, &Default::default(), &Default::default()),
            PolicyDecision::HardBlocked(_)
        ));
        bytes.pop();
        assert!(read_descriptors(&bytes).is_err());
    }
}
