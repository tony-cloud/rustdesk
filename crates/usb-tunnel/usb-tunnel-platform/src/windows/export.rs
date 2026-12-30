use super::{devices, invalid, network, wide, win32};
use crate::{blocking, descriptor_facts, Approval, Captured, DeviceInfo, Lease};
use std::{
    io,
    net::{Ipv4Addr, Shutdown},
    ptr::{null, null_mut},
    time::{Duration, Instant},
};
use tokio::{io::AsyncReadExt, net::TcpStream};
use usb_tunnel_proto::{
    read_operation, read_reply, write_operation, write_urb, Descriptor, DescriptorSnapshot,
    Operation, Pending, Urb, CMD_SUBMIT, DIR_IN,
};
use windows_sys::Win32::{Foundation::ERROR_FILE_NOT_FOUND, System::Registry::*};

fn binding_path(challenge: &[u8; 36]) -> io::Result<Vec<u16>> {
    let guid = std::str::from_utf8(challenge).map_err(|_| invalid("invalid usbipd challenge"))?;
    for (n, c) in challenge.iter().enumerate() {
        if !match n {
            8 | 13 | 18 | 23 => *c == b'-',
            _ => c.is_ascii_hexdigit(),
        } {
            return Err(invalid("invalid usbipd challenge"));
        }
    }
    Ok(wide(&format!(r"SOFTWARE\usbipd-win\Devices\{{{guid}}}")))
}

fn unbind(path: &[u16]) -> io::Result<()> {
    // The service removes the key after releasing VBoxUSB and restarting the
    // native driver. Give it a bounded chance to acknowledge socket closure.
    let deadline = Instant::now() + Duration::from_millis(1700);
    while Instant::now() < deadline {
        let mut key = null_mut();
        match unsafe { RegOpenKeyExW(HKEY_LOCAL_MACHINE, path.as_ptr(), 0, KEY_READ, &mut key) } {
            ERROR_FILE_NOT_FOUND => return Ok(()),
            0 => win32(unsafe { RegCloseKey(key) })?,
            _ => break,
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    match unsafe { RegDeleteTreeW(HKEY_LOCAL_MACHINE, path.as_ptr()) } {
        ERROR_FILE_NOT_FOUND => Ok(()),
        0 => Err(io::Error::new(
            io::ErrorKind::TimedOut,
            "removed temporary USB binding without driver restoration acknowledgement",
        )),
        code => win32(code),
    }
}

fn bind(device: &DeviceInfo, path: Vec<u16>, socket: std::net::TcpStream) -> io::Result<Lease> {
    let mut key = null_mut();
    let mut disposition = 0;
    win32(unsafe {
        RegCreateKeyExW(
            HKEY_LOCAL_MACHINE,
            path.as_ptr(),
            0,
            null(),
            REG_OPTION_VOLATILE,
            KEY_SET_VALUE,
            null(),
            &mut key,
            &mut disposition,
        )
    })?;
    if disposition != REG_CREATED_NEW_KEY {
        win32(unsafe { RegCloseKey(key) })?;
        return Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            "USB binding already exists",
        ));
    }
    // Install cleanup before publishing either value. Only this connection's
    // freshly created key can authorize the patched service to seize a device.
    let lease = Lease::new(move || {
        let shutdown = socket.shutdown(Shutdown::Both);
        unbind(&path)?;
        match shutdown {
            Err(e) if e.kind() == io::ErrorKind::NotConnected => Ok(()),
            other => other,
        }
    });
    let mut result = Ok(());
    for (name, data) in [("InstanceId", &device.id), ("Description", &device.label)] {
        let data = wide(data);
        result = win32(unsafe {
            RegSetValueExW(
                key,
                wide(name).as_ptr(),
                0,
                REG_SZ,
                data.as_ptr().cast(),
                (data.len() * 2) as u32,
            )
        });
        if result.is_err() {
            break;
        }
    }
    win32(unsafe { RegCloseKey(key) })?;
    result?;
    Ok(lease)
}

pub(super) async fn connect() -> io::Result<(TcpStream, Vec<u16>)> {
    blocking(network::verify_service).await?;
    let mut stream = TcpStream::connect((Ipv4Addr::LOCALHOST, network::PORT)).await?;
    stream.set_nodelay(true)?;
    let mut challenge = [0; 36];
    stream.read_exact(&mut challenge).await?;
    Ok((stream, binding_path(&challenge)?))
}

pub(super) async fn capture(device: &DeviceInfo, approval: &Approval) -> io::Result<Captured> {
    let (stream, path) = connect().await?;
    let socket = stream.into_std()?;
    let mut stream = TcpStream::from_std(socket.try_clone()?)?;
    let selected = device.clone();
    let approved = approval.clone();
    let (mut physical, lease) = blocking(move || {
        let physical = devices::inspect(&selected.id)?;
        approved.check_fresh(&selected, &physical.info)?;
        network::verify_service()?;
        let lease = bind(&physical.info, path, socket)?;
        Ok((physical, lease))
    })
    .await?;
    let result = async {
        write_operation(&mut stream, &Operation::Import(physical.busid.clone())).await?;
        let Operation::Imported(reply) = read_operation(&mut stream).await? else {
            return Err(io::Error::other("usbipd could not claim the device"));
        };
        let snapshot = &mut physical.snapshot;
        if reply.busid != physical.busid
            || !reply.path.eq_ignore_ascii_case(&device.id)
            || (reply.busnum << 16 | reply.devnum) != snapshot.devid
            || (reply.vid, reply.pid) != snapshot.vid_pid()?
        {
            return Err(invalid("captured a different USB device"));
        }
        snapshot.speed = reply.speed;
        prefetch(&mut stream, snapshot).await?;
        let mut facts = descriptor_facts(snapshot)?;
        facts.virtual_bus = physical.info.facts.virtual_bus;
        facts.network = physical.info.facts.network;
        for (after, before) in facts
            .interfaces
            .iter_mut()
            .zip(&physical.info.facts.interfaces)
        {
            after.hid_applications.sort_unstable();
            if after.class == 3 && after.hid_applications.is_empty() {
                return Err(invalid("captured HID report unavailable or malformed"));
            }
            if after.hid_applications != before.hid_applications {
                return Err(invalid("HID applications changed during capture"));
            }
        }
        physical.info.facts = facts;
        approval.check_fresh(device, &physical.info)
    }
    .await;
    if let Err(error) = result {
        lease.release().await?;
        return Err(error);
    }
    Ok(Captured {
        stream: Box::new(stream),
        snapshot: physical.snapshot,
        lease,
    })
}

struct Reader<'a> {
    stream: &'a mut TcpStream,
    devid: u32,
    seqnum: u32,
}

impl Reader<'_> {
    async fn get(
        &mut self,
        kind: u8,
        index: u8,
        w_index: u16,
        size: u16,
    ) -> io::Result<Option<Descriptor>> {
        self.seqnum += 1;
        let [lo, hi] = w_index.to_le_bytes();
        let [ls, hs] = size.to_le_bytes();
        let recipient = if kind == 0x22 { 0x81 } else { 0x80 };
        let command = Urb {
            command: CMD_SUBMIT,
            seqnum: self.seqnum,
            devid: self.devid,
            direction: DIR_IN,
            length: size.into(),
            setup: [recipient, 6, index, kind, lo, hi, ls, hs],
            ..Default::default()
        };
        write_urb(self.stream, &command).await?;
        let reply = read_reply(self.stream, |seq| {
            (seq == command.seqnum).then(|| Pending::from(&command))
        })
        .await?;
        Ok(
            (reply.status == 0 && !reply.data.is_empty()).then_some(Descriptor {
                kind,
                index,
                w_index,
                data: reply.data,
            }),
        )
    }
}

async fn prefetch(stream: &mut TcpStream, snapshot: &mut DescriptorSnapshot) -> io::Result<()> {
    let mut reader = Reader {
        stream,
        devid: snapshot.devid,
        seqnum: 0,
    };
    let mut reports = Vec::new();
    let mut remaining = 1usize << 20;
    for record in &mut snapshot.descriptors {
        remaining = remaining.saturating_sub(8 + record.data.len());
        // usbipd-win 5.3.0 AttachedEndpoint masks USB_CONFIG_REMOTE_WAKEUP
        // on all configuration reads. Keep the cached view identical.
        if record.kind == 2 {
            record.data[7] &= !0x20;
        }
        let current = reader
            .get(record.kind, record.index, 0, record.data.len() as u16)
            .await?;
        if current.as_ref() != Some(record) {
            return Err(invalid("USB descriptors changed during capture"));
        }
        if record.kind == 2 {
            // descriptor_facts validated all nested lengths and HID declarations.
            let mut data = record.data.as_slice();
            let mut hid = None;
            while !data.is_empty() {
                let (field, rest) = data.split_at(data[0] as usize);
                data = rest;
                if field[1] == 4 {
                    hid = (field[5] == 3).then_some(field[2]);
                } else if let (0x21, Some(number)) = (field[1], hid) {
                    reports.push((number, u16::from_le_bytes([field[7], field[8]])));
                }
            }
        }
    }
    for (number, size) in reports {
        remaining = remaining
            .checked_sub(size as usize + 8)
            .ok_or_else(|| invalid("oversize HID report set"))?;
        if let Some(report) = reader.get(0x22, 0, number.into(), size).await? {
            snapshot.descriptors.push(report);
        }
    }
    let device = snapshot
        .get(1, 0, 0)
        .ok_or_else(|| invalid("missing device"))?;
    let mut strings = device[14..17].to_vec();
    strings.sort_unstable();
    strings.dedup();
    if u16::from_le_bytes([device[2], device[3]]) >= 0x0201 {
        if let Some(header) = reader.get(15, 0, 0, 5).await? {
            if let [5, 15, lo, hi, _] = header.data[..] {
                let length = u16::from_le_bytes([lo, hi]);
                if let Some(bos) = reader.get(15, 0, 0, length).await? {
                    snapshot.descriptors.push(bos);
                }
            }
        }
    }
    if let Some(languages) = reader.get(3, 0, 0, 255).await? {
        if languages.data.len() >= 4 {
            let lang = u16::from_le_bytes([languages.data[2], languages.data[3]]);
            snapshot.descriptors.push(languages);
            for index in strings.into_iter().filter(|&i| i != 0) {
                if let Some(text) = reader.get(3, index, lang, 255).await? {
                    snapshot.descriptors.push(text);
                }
            }
        }
    }
    snapshot.validate()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn cache_matches_usbipd_when_remote_wakeup_is_masked() {
        let mut snapshot = DescriptorSnapshot {
            devid: 0x10001,
            speed: 3,
            descriptors: vec![
                Descriptor {
                    kind: 1,
                    index: 0,
                    w_index: 0,
                    data: vec![18, 1, 0, 2, 0, 0, 0, 64, 1, 0, 2, 0, 0, 1, 0, 0, 0, 1],
                },
                Descriptor {
                    kind: 2,
                    index: 0,
                    w_index: 0,
                    data: vec![9, 2, 18, 0, 1, 1, 0, 0xa0, 50, 9, 4, 0, 0, 0, 0xff, 0, 0, 0],
                },
            ],
        };
        let listener = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let mut stream = TcpStream::connect(listener.local_addr().unwrap())
            .await
            .unwrap();
        let (mut service, _) = listener.accept().await.unwrap();
        let mut replies = snapshot.descriptors.clone();
        replies[1].data[7] = 0x80;
        let peer = async {
            for record in replies {
                let request = usb_tunnel_proto::read_command(&mut service).await.unwrap();
                write_urb(&mut service, &request.completion(0, record.data))
                    .await
                    .unwrap();
            }
            let strings = usb_tunnel_proto::read_command(&mut service).await.unwrap();
            write_urb(&mut service, &strings.completion(-32, Vec::new()))
                .await
                .unwrap();
        };
        let (result, ()) = tokio::time::timeout(Duration::from_secs(2), async {
            tokio::join!(prefetch(&mut stream, &mut snapshot), peer)
        })
        .await
        .unwrap();
        result.unwrap();
        assert_eq!(snapshot.get(2, 0, 0).unwrap()[7], 0x80);
    }

    #[test]
    fn binding_is_scoped_to_one_guid_under_devices() {
        let challenge = b"c73e7662-55b3-4853-b9e5-c66fdff557df";
        assert_eq!(
            binding_path(challenge).unwrap(),
            wide(r"SOFTWARE\usbipd-win\Devices\{c73e7662-55b3-4853-b9e5-c66fdff557df}")
        );
        let mut bad = *challenge;
        bad[8] = b'\\';
        assert!(binding_path(&bad).is_err());
    }
}
