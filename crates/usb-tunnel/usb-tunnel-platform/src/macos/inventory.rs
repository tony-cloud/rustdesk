use crate::{descriptor_facts, DeviceInfo};
use std::{
    collections::BTreeMap,
    ffi::{c_char, c_void, CStr},
    io, slice, thread,
};
use tokio::sync::watch;
use usb_tunnel_policy::{DeviceFacts, NetworkFacts};
use usb_tunnel_proto::{Descriptor, DescriptorSnapshot};

extern "C" {
    fn ut_mac_inventory(context: *mut c_void, target: u64, port: u32) -> i32;
    fn ut_mac_monitor(context: *mut c_void);
}

pub(super) struct Record {
    pub info: DeviceInfo,
    pub snapshot: DescriptorSnapshot,
    usages: BTreeMap<u8, Vec<(u16, u16)>>,
}

impl Record {
    pub fn refresh(&mut self) -> io::Result<()> {
        let mut facts = descriptor_facts(&self.snapshot)?;
        let interfaces = self.snapshot.interfaces()?;
        for (desc, interface) in interfaces.iter().zip(&mut facts.interfaces) {
            if desc.class == 3 {
                // An unreadable report cannot be cleared by a partial OS usage list.
                if interface.hid_applications.is_empty()
                    && self.snapshot.get(0x22, 0, desc.number.into()).is_some()
                {
                    continue;
                }
                if let Some(pairs) = self.usages.get(&desc.number) {
                    interface.hid_applications.extend_from_slice(pairs);
                }
                interface.hid_applications.sort_unstable();
                interface.hid_applications.dedup();
            }
        }
        facts.virtual_bus = self.info.facts.virtual_bus;
        facts.network = self.info.facts.network;
        self.info.facts = facts;
        Ok(())
    }
}

pub(super) fn records(id: u64, location: u32) -> io::Result<Vec<Record>> {
    let mut records = Vec::<Record>::new();
    // The registry iterator calls the four callbacks synchronously on this thread.
    let error =
        unsafe { ut_mac_inventory((&mut records as *mut Vec<Record>).cast(), id, location) };
    if error != 0 {
        return Err(io::Error::from_raw_os_error(error));
    }
    for record in &mut records {
        if let Err(error) = record.refresh() {
            log::trace!("Cannot inspect USB configuration: {error}");
            record.info.facts.network.complete = false;
        }
    }
    Ok(records)
}

#[no_mangle]
unsafe extern "C" fn ut_mac_device(
    records: *mut Vec<Record>,
    id: u64,
    location: u32,
    address: u32,
    speed: u32,
    header: *const u8,
    label: *const c_char,
) {
    let data = slice::from_raw_parts(header, 18).to_vec();
    let facts = DeviceFacts {
        vid: u16::from_le_bytes([data[8], data[9]]),
        pid: u16::from_le_bytes([data[10], data[11]]),
        class: data[4],
        subclass: data[5],
        protocol: data[6],
        ..Default::default()
    };
    let label = if label.is_null() {
        format!("USB {:04x}:{:04x}", facts.vid, facts.pid)
    } else {
        CStr::from_ptr(label)
            .to_string_lossy()
            .chars()
            .filter(|c| !c.is_control())
            .take(96)
            .collect()
    };
    (*records).push(Record {
        info: DeviceInfo {
            id: id.to_string(),
            port: format!("{location:08x}"),
            facts,
            label,
        },
        snapshot: DescriptorSnapshot {
            devid: ((location >> 24).max(1) << 16) | address,
            speed,
            descriptors: vec![Descriptor {
                kind: 1,
                index: 0,
                w_index: 0,
                data,
            }],
        },
        usages: BTreeMap::new(),
    });
}

#[no_mangle]
unsafe extern "C" fn ut_mac_descriptor(
    records: *mut Vec<Record>,
    kind: u8,
    index: u8,
    w_index: u16,
    bytes: *const u8,
    length: usize,
) {
    let Some(record) = (&mut *records).last_mut() else {
        return;
    };
    let data = slice::from_raw_parts(bytes, length);
    if let Some(old) = record.snapshot.get(kind, index, w_index) {
        if old != data {
            record.usages.entry(w_index as u8).or_default().push((0, 0));
        }
    } else {
        record.snapshot.descriptors.push(Descriptor {
            kind,
            index,
            w_index,
            data: data.to_vec(),
        });
    }
}

#[no_mangle]
unsafe extern "C" fn ut_mac_usage(records: *mut Vec<Record>, number: u8, page: u16, usage: u16) {
    if let Some(record) = (&mut *records).last_mut() {
        record.usages.entry(number).or_default().push((page, usage));
    }
}

#[no_mangle]
unsafe extern "C" fn ut_mac_evidence(
    records: *mut Vec<Record>,
    ancestry: i32,
    complete: bool,
    is_nic: bool,
    has_ip: bool,
    has_route: bool,
) {
    if let Some(record) = (&mut *records).last_mut() {
        record.info.facts.virtual_bus = (ancestry >= 0).then_some(ancestry == 1);
        record.info.facts.network = NetworkFacts {
            complete,
            is_nic,
            has_ip,
            has_route,
            carries_session: false,
        };
    }
}

pub(super) fn monitor() -> watch::Receiver<bool> {
    let (mut tx, rx) = watch::channel(false);
    if let Err(error) = thread::Builder::new()
        .name("usb-arrivals".into())
        .spawn(move || {
            // The run loop is destroyed before returning and owns no other references to tx.
            unsafe { ut_mac_monitor((&mut tx as *mut watch::Sender<bool>).cast()) }
        })
    {
        log::trace!("Cannot start USB arrival monitor: {error}");
    }
    rx
}

#[no_mangle]
unsafe extern "C" fn ut_mac_running(tx: *const watch::Sender<bool>) -> bool {
    !(*tx).is_closed()
}

#[no_mangle]
unsafe extern "C" fn ut_mac_arrived(tx: *const watch::Sender<bool>) {
    (*tx).send_replace(true);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::macos::host;
    use usb_tunnel_policy::{classify, InputKind, PolicyDecision};

    #[test]
    fn cancellation_during_inventory_interrupts_capture() {
        let (liveness, active) = tokio::sync::oneshot::channel();
        let mut records = Vec::new();
        unsafe { ut_mac_device(&mut records, 0, 2, 1, 3, [0; 18].as_ptr(), std::ptr::null()) };
        drop(active);
        let record = records.pop().unwrap();
        let expected = record.info.clone();
        let result = host::capture(0, record, &expected, &Default::default(), liveness);
        assert_eq!(result.err().unwrap().kind(), io::ErrorKind::Interrupted);
    }

    #[test]
    fn hid_usage_pairs_include_every_application_on_the_interface() {
        let header = [18, 1, 0, 2, 0, 0, 0, 64, 1, 2, 3, 4, 0, 1, 0, 0, 0, 1];
        let config = [
            9, 2, 34, 0, 1, 1, 0, 128, 50, 9, 4, 2, 0, 1, 3, 0, 0, 0, 9, 0x21, 0x11, 1, 0, 1, 0x22,
            8, 0, 7, 5, 0x81, 3, 64, 0, 1,
        ];
        let mut records = Vec::new();
        unsafe {
            ut_mac_device(&mut records, 1, 2, 1, 3, header.as_ptr(), std::ptr::null());
            ut_mac_descriptor(&mut records, 2, 0, 0, config.as_ptr(), config.len());
            ut_mac_evidence(&mut records, 0, true, false, false, false);
            ut_mac_usage(&mut records, 2, 0xff00, 1);
        }
        let decision = |record: &mut Record| {
            record.refresh().unwrap();
            classify(&record.info.facts, &Default::default(), &Default::default())
        };
        assert_eq!(decision(&mut records[0]), PolicyDecision::Allow);
        unsafe { ut_mac_usage(&mut records, 2, 1, 6) };
        assert_eq!(
            decision(&mut records[0]),
            PolicyDecision::ProtectedInput(InputKind::Keyboard)
        );
    }
}
