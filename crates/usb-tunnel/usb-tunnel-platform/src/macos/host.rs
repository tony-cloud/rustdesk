use super::inventory::Record;
use crate::{blocking, Approval, Captured, DeviceInfo, Lease};
use std::{
    collections::HashMap,
    ffi::c_void,
    io, slice,
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::{
    io::{duplex, split, DuplexStream},
    sync::{mpsc, oneshot},
};
use usb_tunnel_proto::{
    read_command, write_urb, Descriptor, DescriptorSnapshot, Pending, Urb, CMD_SUBMIT, CMD_UNLINK,
    DIR_OUT,
};

#[derive(Clone, Copy)]
#[repr(C)]
struct Packet {
    offset: u32,
    length: u32,
    actual: u32,
    status: i32,
}

extern "C" {
    fn ut_mac_new(sink: *mut c_void) -> *mut c_void;
    fn ut_mac_capture(handle: *mut c_void, id: u64, port: u32) -> i32;
    fn ut_mac_close(handle: *mut c_void);
    fn ut_mac_drop(handle: *mut c_void);
    fn ut_mac_read_descriptor(
        handle: *mut c_void,
        kind: u8,
        index: u8,
        w_index: u16,
        data: *mut u8,
        size: u16,
    ) -> usize;
    fn ut_mac_submit(
        handle: *mut c_void,
        seq: u32,
        endpoint: u8,
        setup: *const u8,
        length: u32,
        data: *const u8,
        packets: *const Packet,
        count: usize,
        flags: u32,
    ) -> i32;
    fn ut_mac_abort(handle: *mut c_void, endpoint: u8) -> bool;
    fn ut_mac_abort_inputs(
        handle: *mut c_void,
        inputs: u16,
        interface: i16,
        bulk_only: bool,
    ) -> bool;
}

struct Host(*mut c_void);

// The handle is retained until the last Arc drops. Capture and descriptor reads
// finish before publication. The Objective-C monitor serializes submit, abort and close.
unsafe impl Send for Host {}
unsafe impl Sync for Host {}

impl Drop for Host {
    fn drop(&mut self) {
        unsafe { ut_mac_drop(self.0) }
    }
}

impl Host {
    fn read(&self, kind: u8, index: u8, w_index: u16, size: u16) -> Option<Descriptor> {
        let mut data = vec![0; usize::from(size)];
        let actual = unsafe {
            ut_mac_read_descriptor(self.0, kind, index, w_index, data.as_mut_ptr(), size)
        };
        if actual == 0 || actual > data.len() {
            return None;
        }
        data.truncate(actual);
        Some(Descriptor {
            kind,
            index,
            w_index,
            data,
        })
    }

    fn snapshot(&self, snapshot: &mut DescriptorSnapshot) -> io::Result<()> {
        let deadline = Instant::now() + Duration::from_millis(1500);
        let changed = || {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "USB descriptors changed during capture",
            )
        };
        let device = self.read(1, 0, 0, 18).ok_or_else(changed)?;
        let original = snapshot.get(1, 0, 0).ok_or_else(changed)?;
        if device.data.len() != 18
            || device.data[..14] != original[..14]
            || device.data[17] != original[17]
        {
            return Err(changed());
        }
        let mut strings = [device.data[14], device.data[15], device.data[16]];
        strings.sort_unstable();
        let count = device.data[17];
        snapshot.descriptors[0] = device;
        for index in 0..count {
            let config = snapshot.get(2, index, 0).ok_or_else(changed)?;
            if Instant::now() >= deadline
                || self
                    .read(2, index, 0, config.len() as u16)
                    .as_ref()
                    .map(|r| r.data.as_slice())
                    != Some(config)
            {
                return Err(changed());
            }
        }
        for interface in snapshot.interfaces()? {
            let number = u16::from(interface.number);
            if interface.class == 3
                && snapshot.get(0x22, 0, number).is_none()
                && Instant::now() < deadline
            {
                if let Some(report) = self.read(0x22, 0, number, u16::MAX) {
                    snapshot.descriptors.push(report);
                }
            }
        }
        if Instant::now() < deadline {
            if let Some(header) = self.read(15, 0, 0, 5).filter(|r| r.data.len() == 5) {
                let size = u16::from_le_bytes([header.data[2], header.data[3]]);
                if size >= 5 {
                    if let Some(bos) = self.read(15, 0, 0, size) {
                        snapshot.descriptors.push(bos);
                    }
                }
            }
        }
        if Instant::now() < deadline {
            if let Some(languages) = self.read(3, 0, 0, 255).filter(|r| r.data.len() >= 4) {
                let lang = u16::from_le_bytes([languages.data[2], languages.data[3]]);
                snapshot.descriptors.push(languages);
                for index in strings {
                    if index != 0
                        && snapshot.get(3, index, lang).is_none()
                        && Instant::now() < deadline
                    {
                        if let Some(string) = self.read(3, index, lang, 255) {
                            snapshot.descriptors.push(string);
                        }
                    }
                }
                crate::prefetch_hid_name(snapshot, strings, lang, |index| {
                    if Instant::now() + Duration::from_millis(250) > deadline {
                        return None;
                    }
                    self.read(3, index, lang, 255)
                });
            }
        }
        snapshot.validate()
    }

    fn submit(&self, command: &Urb) -> i32 {
        let packets: Vec<_> = command
            .iso
            .iter()
            .map(|p| Packet {
                offset: p.offset,
                length: p.length,
                actual: 0,
                status: 0,
            })
            .collect();
        // The codec has checked all lengths and offsets, including the OUT data
        // buffer. IOUSBHost copies these inputs before returning to Rust.
        unsafe {
            ut_mac_submit(
                self.0,
                command.seqnum,
                command.endpoint(),
                command.setup.as_ptr(),
                command.length,
                command.data.as_ptr(),
                packets.as_ptr(),
                packets.len(),
                command.transfer_flags,
            )
        }
    }

    fn abort(&self, endpoint: u8) -> bool {
        unsafe { ut_mac_abort(self.0, endpoint) }
    }
}

struct Done {
    seqnum: u32,
    status: i32,
    length: u32,
    data: Vec<u8>,
    packets: Vec<Packet>,
}

type Sink = mpsc::UnboundedSender<Option<Done>>;

#[no_mangle]
unsafe extern "C" fn ut_mac_free_sink(ptr: *mut Sink) {
    drop(Box::from_raw(ptr));
}

#[no_mangle]
unsafe extern "C" fn ut_mac_disconnected(sink: *const Sink) {
    // If the receiver has gone away, the lease is already shutting down.
    let _ = (*sink).send(None);
}

#[no_mangle]
unsafe extern "C" fn ut_mac_complete(
    sink: *const Sink,
    seqnum: u32,
    status: i32,
    length: u32,
    bytes: *const u8,
    packets: *const Packet,
    count: usize,
) {
    // host.m retains and bounds the buffers until this callback returns.
    let data = if bytes.is_null() {
        Vec::new()
    } else {
        slice::from_raw_parts(bytes, length as usize).to_vec()
    };
    let packets = if count == 0 {
        Vec::new()
    } else {
        slice::from_raw_parts(packets, count).to_vec()
    };
    let _ = (*sink).send(Some(Done {
        seqnum,
        status,
        length,
        data,
        packets,
    }));
}

pub(super) fn capture(
    id: u64,
    mut record: Record,
    expected: &DeviceInfo,
    approval: &Approval,
    liveness: oneshot::Sender<()>,
) -> io::Result<Captured> {
    // There is at most one completion per pending submit. Both count and
    // aggregate bytes are reserved in serve() before calling IOUSBHost.
    let (tx, rx) = mpsc::unbounded_channel();
    let host = Arc::new(Host(unsafe {
        ut_mac_new(Box::into_raw(Box::new(tx)).cast())
    }));
    let (cancel, stop) = oneshot::channel();
    let cleanup = host.clone();
    let lease = Lease::new(move || {
        let _ = cancel.send(());
        unsafe { ut_mac_close(cleanup.0) };
        Ok(())
    });
    let devid = record.snapshot.devid;
    let port = super::location(&record.info.port)?;
    // Inventory can outlive the caller's approval on the blocking worker.
    if liveness.is_closed() {
        return Err(io::Error::new(
            io::ErrorKind::Interrupted,
            "USB capture cancelled",
        ));
    }
    let error = unsafe { ut_mac_capture(host.0, id, port) };
    if error != 0 {
        return Err(io::Error::from_raw_os_error(error));
    }
    if let Err(error) = host
        .snapshot(&mut record.snapshot)
        .and_then(|_| record.refresh())
        .and_then(|_| approval.check_fresh(expected, &record.info))
    {
        // The caller never receives a lease in this case. Restore before
        // returning the error, including when a short-lived probe exits.
        unsafe { ut_mac_close(host.0) };
        return Err(error);
    }

    let (stream, local) = duplex(256 * 1024);
    let vid = record.info.facts.vid;
    tokio::spawn(async move {
        tokio::select! {
            _ = stop => (),
            result = serve(local, host, devid, vid, rx) => {
                if let Err(error) = result {
                    log::trace!("USB host stream closed: {error}");
                }
            }
        }
    });
    Ok(Captured {
        stream: Box::new(stream),
        snapshot: record.snapshot,
        lease,
    })
}

struct Transfer {
    request: Pending,
    unlink: Option<Pending>,
    endpoint: u8,
}

fn invalid() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, "invalid USB host transfer")
}

// Match the proxy's read barriers. Ordinary unlinks cannot cancel one read
// on a shared pipe, but a barrier retires every read in its scope.
fn input_barrier(
    command: &Urb,
    vid: u16,
    pending: impl Iterator<Item = u8>,
) -> Option<(u16, Option<u8>)> {
    if command.command != CMD_SUBMIT || command.ep != 0 {
        return None;
    }
    let (mask, interface) = match command.setup {
        [0x23, 3, 4, 0, ..] => (u16::MAX, None),
        _ if command.direction != DIR_OUT => return None,
        [0, 9, _, 0, 0, 0, 0, 0] => (u16::MAX, None),
        [1, 11, _, 0, interface, 0, 0, 0] => (u16::MAX, Some(interface)),
        [2, 1, 0, 0, ep @ 0x81..=0x8f, 0, 0, 0] => (1 << (ep & 15), None),
        [0x40, 0, 0 | 1, 0, port, 0, 0, 0] if vid == 0x0403 => {
            (u16::MAX, Some(port.saturating_sub(1)))
        }
        _ => return None,
    };
    let inputs = pending
        .filter(|ep| (0x81..=0x8f).contains(ep))
        .fold(0u16, |bits, ep| bits | (1 << (ep & 15)));
    (inputs & mask != 0).then_some((inputs & mask, interface))
}

async fn serve(
    stream: DuplexStream,
    host: Arc<Host>,
    devid: u32,
    vid: u16,
    mut rx: mpsc::UnboundedReceiver<Option<Done>>,
) -> io::Result<()> {
    let (mut reader, mut writer) = split(stream);
    let mut pending = HashMap::<u32, Transfer>::new();
    let mut reserved = 0;
    loop {
        let command = read_command(&mut reader);
        tokio::pin!(command);
        let command = loop {
            tokio::select! {
                result = &mut command => break result?,
                event = rx.recv() => {
                    let Some(Some(done)) = event else { return Ok(()) };
                    let transfer = pending.remove(&done.seqnum).ok_or_else(invalid)?;
                    reserved -= transfer.request.length;
                    for response in transfer.finish(done)? {
                        write_urb(&mut writer, &response).await?;
                    }
                }
            }
        };
        if command.devid != devid
            || pending.contains_key(&command.seqnum)
            || pending.values().any(|p| {
                p.unlink
                    .as_ref()
                    .is_some_and(|u| u.seqnum == command.seqnum)
            })
        {
            return Err(invalid());
        }
        let request = Pending::from(&command);
        if let Some((inputs, interface)) =
            input_barrier(&command, vid, pending.values().map(|p| p.endpoint))
        {
            let host = host.clone();
            let bulk_only = command.setup[0] == 0x40;
            let interface = interface.map_or(-1, i16::from);
            // A failed abort leaves stale reads able to consume new data.
            // End the stream before accepting any more submissions.
            blocking(move || {
                if unsafe { ut_mac_abort_inputs(host.0, inputs, interface, bulk_only) } {
                    Ok(())
                } else {
                    Err(io::Error::other("USB input pipe abort failed"))
                }
            })
            .await?;
        }
        if command.command == CMD_UNLINK {
            let target = command.unlink_seqnum;
            let endpoint = pending
                .get(&target)
                .filter(|p| p.unlink.is_none())
                .map(|p| p.endpoint);
            // IOUSBHost aborts a whole pipe. If it is shared, leave the
            // hardware requests running and account for their real completions.
            if let Some(ep) =
                endpoint.filter(|&ep| pending.values().filter(|p| p.endpoint == ep).count() == 1)
            {
                let host = host.clone();
                if blocking(move || Ok(host.abort(ep))).await? {
                    pending.get_mut(&target).ok_or_else(invalid)?.unlink = Some(request);
                    continue;
                }
            }
            write_urb(&mut writer, &request.completion(0, vec![])).await?;
        } else if pending.len() >= 128 || reserved + request.length > 16 * 1024 * 1024 {
            write_urb(&mut writer, &request.completion(-12, vec![])).await?;
        } else {
            let endpoint = if command.ep == 0 {
                0
            } else {
                command.endpoint()
            };
            let host = host.clone();
            let result = blocking(move || Ok(host.submit(&command))).await?;
            if result == 0 {
                reserved += request.length;
                pending.insert(
                    request.seqnum,
                    Transfer {
                        request,
                        endpoint,
                        unlink: None,
                    },
                );
            } else {
                write_urb(&mut writer, &request.completion(result, vec![])).await?;
            }
        }
    }
}

impl Transfer {
    fn finish(self, done: Done) -> io::Result<Vec<Urb>> {
        let mut responses = Vec::new();
        if self.unlink.is_none() || done.status != -104 || done.length != 0 {
            // An aborted IN may already have read a valid prefix. Deliver it
            // as a short read so the next consumer does not see a stale abort.
            let status = if self.unlink.is_some()
                && done.status == -104
                && !done.data.is_empty()
                && done.packets.is_empty()
            {
                0
            } else {
                done.status
            };
            let mut reply = self.request.completion(status, done.data);
            if reply.iso.len() != done.packets.len() {
                return Err(invalid());
            }
            reply.length = done.length;
            reply.error_count = 0;
            for (packet, result) in reply.iso.iter_mut().zip(done.packets) {
                packet.status = result.status;
                packet.actual_length = result.actual;
                reply.error_count += i32::from(result.status != 0);
            }
            reply.validate_reply(&self.request)?;
            responses.push(reply);
        }
        if let Some(unlink) = self.unlink {
            let status = if responses.is_empty() { -104 } else { 0 };
            responses.push(unlink.completion(status, Vec::new()));
        }
        Ok(responses)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use usb_tunnel_proto::{DIR_IN, RET_SUBMIT, RET_UNLINK};

    #[test]
    fn only_flagged_full_bulk_writes_need_a_terminator() {
        extern "C" {
            fn ut_mac_needs_zlp(
                flags: u32,
                endpoint: u8,
                length: u32,
                attributes: u8,
                packet_size: u16,
            ) -> bool;
        }
        let needs_zlp =
            |flags, ep, len, kind, size| unsafe { ut_mac_needs_zlp(flags, ep, len, kind, size) };
        assert!(needs_zlp(0x40, 1, 64, 2, 64));
        assert!(needs_zlp(0x41, 1, 1024, 2, 512));
        assert!(!needs_zlp(0x01, 1, 64, 2, 64));
        assert!(!needs_zlp(0x40, 0x81, 64, 2, 64));
        assert!(!needs_zlp(0x40, 1, 64, 3, 64));
        assert!(!needs_zlp(0x40, 1, 0, 2, 64));
        assert!(!needs_zlp(0x40, 1, 65, 2, 64));
        assert!(!needs_zlp(0x40, 1, 64, 2, 0));
    }

    #[test]
    fn controls_cancel_only_their_pending_input_pipes() {
        let scope = |vid, setup| {
            let command = Urb {
                command: CMD_SUBMIT,
                setup,
                ..Default::default()
            };
            input_barrier(&command, vid, [0, 2, 0x81, 0x81, 0x83].into_iter())
        };
        let purge = [0x40, 0, 1, 0, 2, 0, 0, 0];
        assert_eq!(scope(0x0403, purge), Some((0b1010, Some(1))));
        assert_eq!(
            scope(0x0403, [0x40, 0, 0, 0, 0, 0, 0, 0]),
            Some((0b1010, Some(0)))
        );
        assert_eq!(scope(0x0403, [0x40, 0, 2, 0, 2, 0, 0, 0]), None);
        assert_eq!(scope(0x1234, purge), None);
        assert_eq!(scope(0, [1, 11, 1, 0, 2, 0, 0, 0]), Some((0b1010, Some(2))));
        assert_eq!(scope(0, [2, 1, 0, 0, 0x81, 0, 0, 0]), Some((2, None)));
        assert_eq!(scope(0, [2, 1, 0, 0, 1, 0, 0, 0]), None);
        assert_eq!(scope(0, [0, 9, 1, 0, 0, 0, 0, 0]), Some((0b1010, None)));
        assert_eq!(scope(0, [0x23, 3, 4, 0, 1, 0, 0, 0]), Some((0b1010, None)));
    }

    #[test]
    fn native_abort_never_discards_a_completed_read() {
        let request = Urb {
            command: CMD_SUBMIT,
            seqnum: 7,
            devid: 42,
            ep: 2,
            direction: DIR_IN,
            length: 64,
            ..Default::default()
        };
        let unlink = Urb {
            command: CMD_UNLINK,
            seqnum: 8,
            unlink_seqnum: 7,
            devid: 42,
            ..Default::default()
        };
        let finish = |status, data: Vec<u8>| {
            Transfer {
                request: Pending::from(&request),
                endpoint: 0x82,
                unlink: Some(Pending::from(&unlink)),
            }
            .finish(Done {
                seqnum: 7,
                status,
                length: data.len() as u32,
                data,
                packets: vec![],
            })
            .unwrap()
        };
        let aborted = finish(-104, vec![]);
        assert_eq!(aborted.len(), 1);
        assert_eq!(
            (aborted[0].command, aborted[0].seqnum, aborted[0].status),
            (RET_UNLINK, 8, -104)
        );

        let completed = finish(0, b"late".to_vec());
        assert_eq!(finish(-104, b"late".to_vec()), completed);
        assert_eq!(completed.len(), 2);
        assert_eq!((completed[0].command, completed[0].seqnum), (RET_SUBMIT, 7));
        assert_eq!(completed[0].data, b"late");
        assert_eq!(
            (
                completed[1].command,
                completed[1].seqnum,
                completed[1].status
            ),
            (RET_UNLINK, 8, 0)
        );
    }
}
