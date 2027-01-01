//! Local USB driver access. Only a trusted local broker may supply approvals.

use std::{io, sync::Arc};
use usb_tunnel_policy::{
    classify, parse_hid_applications, DeviceFacts, InterfaceFacts, PolicyConfig, PolicyContext,
    PolicyDecision, WarningKind,
};
use usb_tunnel_proto::{BoxStream, DescriptorSnapshot};

#[cfg(any(target_os = "linux", target_os = "macos", target_os = "windows", test))]
mod arrival;
mod lease;
pub use lease::Lease;

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "linux")]
pub use linux::LinuxBackend;
#[cfg(target_os = "macos")]
mod macos;
#[cfg(target_os = "macos")]
pub use macos::MacBackend;
#[cfg(target_os = "windows")]
mod windows;
#[cfg(target_os = "windows")]
pub use windows::WindowsBackend;

#[cfg(any(target_os = "linux", target_os = "macos", target_os = "windows"))]
pub fn native_backend() -> Arc<dyn Backend> {
    #[cfg(target_os = "linux")]
    type Native = LinuxBackend;
    #[cfg(target_os = "macos")]
    type Native = MacBackend;
    #[cfg(target_os = "windows")]
    type Native = WindowsBackend;
    Arc::new(Native::default())
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeviceInfo {
    /// Opaque local identity of this enumeration. Never obtained from a remote peer.
    pub id: String,
    /// Physical topology key, stable across bootloader transitions.
    pub port: String,
    pub label: String,
    pub facts: DeviceFacts,
}

#[derive(Debug, Clone, Default)]
pub struct Approval {
    pub config: PolicyConfig,
    pub context: PolicyContext,
    pub warnings: Vec<WarningKind>,
}

impl Approval {
    pub fn check(&self, device: &DeviceInfo) -> io::Result<()> {
        let decision = classify(&device.facts, &self.config, &self.context);
        match &decision {
            PolicyDecision::Allow => Ok(()),
            PolicyDecision::AllowWithWarning(required)
                if required.iter().all(|w| self.warnings.contains(w)) =>
            {
                Ok(())
            }
            _ => Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!("USB capture denied by local policy: {decision:?}"),
            )),
        }
    }

    /// Repeat local inspection immediately before changing a driver binding.
    /// A sticky rebind first selects a *new* device on the approved port.
    pub fn check_fresh(&self, expected: &DeviceInfo, observed: &DeviceInfo) -> io::Result<()> {
        let old = &expected.facts;
        let new = &observed.facts;
        if expected.id.is_empty()
            || expected.port.is_empty()
            || expected.id != observed.id
            || expected.port != observed.port
            || (old.vid, old.pid, old.class, old.subclass, old.protocol)
                != (new.vid, new.pid, new.class, new.subclass, new.protocol)
            || old.interfaces != new.interfaces
        {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                "USB device changed, select it again",
            ));
        }
        self.check(observed)
    }
}

pub struct Captured {
    pub stream: BoxStream,
    pub snapshot: DescriptorSnapshot,
    pub lease: Lease,
}

pub struct Attached {
    pub stream: BoxStream,
    pub lease: Lease,
}

#[async_trait::async_trait]
pub trait Backend: Send + Sync {
    async fn enumerate(&self) -> io::Result<Vec<DeviceInfo>>;
    async fn capture(&self, device: &DeviceInfo, approval: &Approval) -> io::Result<Captured>;
    async fn attach(&self, snapshot: &DescriptorSnapshot) -> io::Result<Attached>;
    /// The Windows UDE relay completes pending Bulk IN reads when the stream closes.
    #[cfg(windows)]
    fn uses_ude_relay(&self) -> bool {
        false
    }
    /// A broker must distinguish simultaneous approvals for identical VID/PID pairs.
    async fn attach_approved(
        &self,
        snapshot: &DescriptorSnapshot,
        _device: &usb_tunnel_proto::Device,
    ) -> io::Result<Attached> {
        self.attach(snapshot).await
    }
    /// Replacements bypass the initial offer event. A restricted importer must
    /// check its local selection before the proxy accepts or issues a data grant.
    fn check_replacement(&self, _device: &usb_tunnel_proto::Device) -> io::Result<()> {
        Ok(())
    }
    /// Include a replacement that appeared while the previous lease was being released.
    async fn wait_for_arrival(&self, port: &str) -> io::Result<DeviceInfo>;
}

// Both capture paths have already validated the configuration boundaries.
// Allow one extra control transfer for probes identified by their HID name.
#[cfg(any(target_os = "linux", target_os = "macos", test))]
fn prefetch_hid_name(
    snapshot: &mut DescriptorSnapshot,
    device_strings: [u8; 3],
    lang: u16,
    read: impl FnOnce(u8) -> Option<usb_tunnel_proto::Descriptor>,
) {
    for config in snapshot.descriptors.iter().filter(|d| d.kind == 2) {
        let mut bytes = config.data.as_slice();
        while !bytes.is_empty() {
            let (descriptor, rest) = bytes.split_at(usize::from(bytes[0]));
            bytes = rest;
            if descriptor[1] != 4 || descriptor[5] != 3 {
                continue;
            }
            let index = descriptor[8];
            if matches!(index, 0 | 0xee)
                || device_strings.contains(&index)
                || snapshot.get(3, index, lang).is_some()
            {
                continue;
            }
            if let Some(name) = read(index) {
                snapshot.descriptors.push(name);
                if snapshot.validate().is_err() {
                    snapshot.descriptors.pop();
                }
            }
            return;
        }
    }
}

// interfaces() has already checked the descriptor boundaries. A short report
// can end at a complete vendor collection and omit a later keyboard collection.
fn validate_hid_reports(snapshot: &DescriptorSnapshot) -> io::Result<()> {
    let invalid = || {
        io::Error::new(
            io::ErrorKind::InvalidData,
            "invalid USB HID report declaration",
        )
    };
    let mut lengths = [None; 256];
    for config in snapshot.descriptors.iter().filter(|d| d.kind == 2) {
        let mut bytes = config.data.as_slice();
        let mut hid = None;
        while !bytes.is_empty() {
            let (descriptor, rest) = bytes.split_at(usize::from(bytes[0]));
            bytes = rest;
            if descriptor[1] == 4 {
                hid = (descriptor[5] == 3).then_some(usize::from(descriptor[2]));
                // wIndex alone cannot distinguish configurations or alternates.
                if let Some(number) = hid {
                    if lengths[number].replace(0).is_some() {
                        return Err(invalid());
                    }
                }
            } else if let (0x21, Some(number)) = (descriptor[1], hid) {
                if lengths[number] != Some(0)
                    || descriptor.len() < 9
                    || descriptor.len() != 6 + 3 * usize::from(descriptor[5])
                {
                    return Err(invalid());
                }
                for (index, item) in descriptor[6..].chunks_exact(3).enumerate() {
                    let kind = if index == 0 { 0x22 } else { 0x23 };
                    let length = u16::from_le_bytes([item[1], item[2]]);
                    if length == 0 || item[0] != kind {
                        return Err(invalid());
                    }
                    if index == 0 {
                        lengths[number] = Some(length);
                    }
                }
            }
        }
    }
    if lengths.contains(&Some(0)) {
        return Err(invalid());
    }
    for report in snapshot.descriptors.iter().filter(|d| d.kind == 0x22) {
        if report.index != 0
            || lengths[usize::from(report.w_index)].map(usize::from) != Some(report.data.len())
        {
            return Err(invalid());
        }
    }
    Ok(())
}

/// OS ancestry and network activity remain unknown until a backend supplies them.
pub fn descriptor_facts(snapshot: &DescriptorSnapshot) -> io::Result<DeviceFacts> {
    let interfaces = snapshot.interfaces()?;
    validate_hid_reports(snapshot)?;
    let (vid, pid) = snapshot.vid_pid()?;
    let device = snapshot
        .get(1, 0, 0)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "missing device descriptor"))?;
    let mut facts = DeviceFacts {
        vid,
        pid,
        class: device[4],
        subclass: device[5],
        protocol: device[6],
        ..DeviceFacts::default()
    };
    for interface in interfaces {
        let mut entry = InterfaceFacts {
            configuration: interface.configuration,
            number: interface.number,
            alternate: interface.alternate,
            class: interface.class,
            subclass: interface.subclass,
            protocol: interface.protocol,
            endpoint_attributes: interface.endpoints.iter().map(|ep| ep.attributes).collect(),
            ..InterfaceFacts::default()
        };
        if interface.class == 3 {
            if let Some(report) = snapshot.get(0x22, 0, u16::from(interface.number)) {
                // An unreadable report is unknown evidence and fails policy.
                entry.hid_applications = parse_hid_applications(report).unwrap_or_default();
            }
        }
        facts.interfaces.push(entry);
    }
    Ok(facts)
}

/// Skip work cancelled while still in Tokio's blocking queue. Once a mutation
/// begins the worker must own the lease, including while returning a late result.
pub(crate) async fn blocking<T: Send + 'static>(
    op: impl FnOnce() -> io::Result<T> + Send + 'static,
) -> io::Result<T> {
    let (tx, rx) = tokio::sync::oneshot::channel::<()>();
    let result = tokio::task::spawn_blocking(move || {
        if tx.is_closed() {
            return Err(io::Error::new(
                io::ErrorKind::Interrupted,
                "USB work cancelled",
            ));
        }
        op()
    })
    .await
    .map_err(io::Error::other)?;
    drop(rx);
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use usb_tunnel_proto::Descriptor;

    pub(super) fn snapshot(config: Vec<u8>) -> DescriptorSnapshot {
        DescriptorSnapshot {
            devid: 0x10002,
            speed: 3,
            descriptors: vec![
                Descriptor {
                    kind: 1,
                    index: 0,
                    w_index: 0,
                    data: vec![18, 1, 0, 2, 0, 0, 0, 64, 1, 2, 3, 4, 0, 1, 0, 0, 0, 1],
                },
                Descriptor {
                    kind: 2,
                    index: 0,
                    w_index: 0,
                    data: config,
                },
            ],
        }
    }

    #[test]
    fn daplink_hid_name_is_available_after_the_storage_interface() {
        let mut probe = snapshot(vec![
            9, 2, 36, 0, 2, 1, 0, 128, 1, 9, 4, 0, 0, 0, 8, 6, 80, 5, 9, 4, 1, 0, 0, 3, 0, 0, 6, 9,
            0x21, 0x11, 1, 0, 1, 0x22, 8, 0,
        ]);
        let mut name = vec![20, 3];
        name.extend("CMSIS-DAP".encode_utf16().flat_map(u16::to_le_bytes));
        prefetch_hid_name(&mut probe, [1, 2, 3], 0x0409, |index| {
            Some(Descriptor {
                kind: 3,
                index,
                w_index: 0x0409,
                data: name.clone(),
            })
        });
        assert_eq!(probe.get(3, 6, 0x0409), Some(name.as_slice()));
    }

    #[test]
    fn malformed_hid_name_leaves_a_valid_snapshot() {
        let mut probe = snapshot(vec![
            9, 2, 27, 0, 1, 1, 0, 128, 1, 9, 4, 0, 0, 0, 3, 0, 0, 6, 9, 0x21, 0x11, 1, 0, 1, 0x22,
            8, 0,
        ]);
        prefetch_hid_name(&mut probe, [1, 2, 3], 0x0409, |index| {
            Some(Descriptor {
                kind: 3,
                index,
                w_index: 0x0409,
                data: vec![20, 3, 67, 0],
            })
        });
        assert!(probe.get(3, 6, 0x0409).is_none());
        probe.validate().unwrap();
    }

    fn observed(snapshot: &DescriptorSnapshot) -> DeviceInfo {
        let mut facts = descriptor_facts(snapshot).unwrap();
        facts.virtual_bus = Some(false);
        facts.network.complete = true;
        DeviceInfo {
            id: "bus-1/device-2".into(),
            port: "1-3.2".into(),
            label: "USB".into(),
            facts,
        }
    }

    #[test]
    fn storage_needs_a_distinct_companion_in_its_own_configuration() {
        let mut disk = snapshot(vec![
            9, 2, 18, 0, 1, 1, 0, 128, 1, 9, 4, 0, 0, 0, 8, 6, 80, 0,
        ]);
        disk.descriptors[0].data[17] = 2;
        disk.descriptors.push(Descriptor {
            kind: 2,
            index: 1,
            w_index: 0,
            data: vec![9, 2, 18, 0, 1, 2, 0, 128, 1, 9, 4, 1, 0, 0, 0xff, 0, 0, 0],
        });
        let check = |s: &DescriptorSnapshot| Approval::default().check(&observed(s));
        assert_eq!(
            check(&disk).unwrap_err().kind(),
            io::ErrorKind::PermissionDenied
        );
        disk.descriptors[0].data[17] = 1;
        disk.descriptors.pop();
        disk.descriptors[1].data[2] = 27;
        disk.descriptors[1]
            .data
            .extend([9, 4, 0, 1, 0, 0xff, 0, 0, 0]);
        assert_eq!(
            check(&disk).unwrap_err().kind(),
            io::ErrorKind::PermissionDenied
        );
        disk.descriptors[1].data[4] = 2;
        disk.descriptors[1].data[20..22].copy_from_slice(&[1, 0]);
        check(&disk).unwrap();
    }

    #[test]
    fn capture_requires_current_warnings_and_fresh_os_evidence() {
        let device = observed(&snapshot(vec![
            9, 2, 25, 0, 1, 1, 0, 128, 50, 9, 4, 0, 0, 1, 0xe0, 1, 1, 0, 7, 5, 0x81, 1, 64, 0, 1,
        ]));
        let mut approval = Approval {
            warnings: vec![WarningKind::Bluetooth],
            ..Approval::default()
        };
        approval.context.importer_macos = true;
        assert!(approval.check_fresh(&device, &device).is_err());
        approval.warnings.push(WarningKind::Isochronous);
        approval.check_fresh(&device, &device).unwrap();
        let mut changed = device.clone();
        changed.facts.network.has_route = true;
        assert_eq!(
            approval.check_fresh(&device, &changed).unwrap_err().kind(),
            io::ErrorKind::PermissionDenied
        );
        let mut moved = device.clone();
        moved.port = "1-3.20".into();
        assert_eq!(
            approval.check_fresh(&device, &moved).unwrap_err().kind(),
            io::ErrorKind::NotFound
        );
    }

    #[test]
    fn hid_report_must_belong_to_the_classified_interface() {
        let mut hid = snapshot(vec![
            9, 2, 34, 0, 1, 1, 0, 128, 50, 9, 4, 0, 0, 1, 3, 0, 0, 0, 9, 0x21, 0x11, 1, 0, 1, 0x22,
            8, 0, 7, 5, 0x81, 3, 64, 0, 1,
        ]);
        let approval = Approval::default();
        assert!(approval.check(&observed(&hid)).is_err());
        hid.descriptors.push(Descriptor {
            kind: 0x22,
            index: 0,
            w_index: 0,
            data: vec![6, 0, 0xff, 9, 1, 0xa1, 1, 0xc0],
        });
        approval.check(&observed(&hid)).unwrap();
        // A syntactically complete prefix must not authorize a truncated report.
        for (offset, invalid) in [(25, 16), (19, 0x24), (23, 2), (24, 0x23)] {
            let mut malformed = hid.clone();
            malformed.descriptors[1].data[offset] = invalid;
            assert_eq!(
                descriptor_facts(&malformed).unwrap_err().kind(),
                io::ErrorKind::InvalidData
            );
        }
        hid.descriptors[2].data = vec![6, 1, 0, 9, 6, 0xa1, 1, 0xc0];
        assert!(approval.check(&observed(&hid)).is_err());
    }
}
