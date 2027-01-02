//! USB export and incoming snapshot safety policy.
#![forbid(unsafe_code)]

use std::time::Duration;

mod hid;
pub use hid::{parse_hid_applications, HidError};

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct DeviceFacts {
    pub vid: u16,
    pub pid: u16,
    pub class: u8,
    pub subclass: u8,
    pub protocol: u8,
    /// None means ancestry could not be established.
    pub virtual_bus: Option<bool>,
    pub interfaces: Vec<InterfaceFacts>,
    pub network: NetworkFacts,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct InterfaceFacts {
    /// bConfigurationValue. Zero means the configuration is unknown.
    pub configuration: u8,
    pub number: u8,
    pub alternate: u8,
    pub class: u8,
    pub subclass: u8,
    pub protocol: u8,
    pub endpoint_attributes: Vec<u8>,
    /// All top-level Application (usage page, usage) pairs. Empty for unreadable HID.
    pub hid_applications: Vec<(u16, u16)>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct NetworkFacts {
    /// Correlation succeeded for every interface, including activity checks for any NIC.
    pub complete: bool,
    pub is_nic: bool,
    pub has_ip: bool,
    pub has_route: bool,
    pub carries_session: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct PolicyConfig {
    pub allow_unrouted_capture_nic: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct PolicyContext {
    pub rtt: Duration,
    pub importer_macos: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PolicyDecision {
    HardBlocked(BlockReason),
    ProtectedInput(InputKind),
    AllowWithWarning(Vec<WarningKind>),
    Allow,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BlockReason {
    Hub,
    VirtualBus,
    UnknownAncestry,
    MissingInterfaces,
    IncompleteNetwork,
    NetworkAdapter,
    ActiveNetwork,
    UnknownHid,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InputKind {
    Pointer,
    Mouse,
    Keyboard,
    Keypad,
    Digitizer,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum WarningKind {
    MassStorage,
    Bluetooth,
    Isochronous,
}

impl DeviceFacts {
    fn classes(&self) -> impl Iterator<Item = (u8, u8, u8)> + '_ {
        std::iter::once((self.class, self.subclass, self.protocol)).chain(
            self.interfaces
                .iter()
                .map(|i| (i.class, i.subclass, i.protocol)),
        )
    }
}

/// Supply every configuration and alternate setting from the local device.
pub fn classify(
    device: &DeviceFacts,
    config: &PolicyConfig,
    context: &PolicyContext,
) -> PolicyDecision {
    use BlockReason::*;
    use PolicyDecision::*;
    if device.classes().any(|(c, _, _)| c == 9) {
        return HardBlocked(Hub);
    }
    match device.virtual_bus {
        Some(true) => return HardBlocked(VirtualBus),
        None => return HardBlocked(UnknownAncestry),
        Some(false) => {}
    }
    if device.interfaces.is_empty() {
        return HardBlocked(MissingInterfaces);
    }
    let net = device.network;
    if net.has_ip || net.has_route || net.carries_session {
        return HardBlocked(ActiveNetwork);
    }
    if !net.complete {
        return HardBlocked(IncompleteNetwork);
    }
    if net.is_nic && !config.allow_unrouted_capture_nic {
        return HardBlocked(NetworkAdapter);
    }
    classify_functions(
        device,
        context,
        net.is_nic && config.allow_unrouted_capture_nic,
    )
}

/// Check each incoming generation before attach, using locally parsed descriptors.
/// Reject network descriptors by default, regardless of the peer's claims.
pub fn classify_incoming(device: &DeviceFacts, context: &PolicyContext) -> PolicyDecision {
    classify_incoming_with_config(device, &PolicyConfig::default(), context)
}

/// An importer cannot verify the remote OS network state. Enable the exception
/// only for an explicitly approved device from an exporter trusted to run `classify`.
pub fn classify_incoming_with_config(
    device: &DeviceFacts,
    config: &PolicyConfig,
    context: &PolicyContext,
) -> PolicyDecision {
    if device.classes().any(|(c, _, _)| c == 9) {
        return PolicyDecision::HardBlocked(BlockReason::Hub);
    }
    if device.interfaces.is_empty() {
        return PolicyDecision::HardBlocked(BlockReason::MissingInterfaces);
    }
    let net = device.network;
    if net.has_ip || net.has_route || net.carries_session {
        return PolicyDecision::HardBlocked(BlockReason::ActiveNetwork);
    }
    if net.is_nic && !config.allow_unrouted_capture_nic {
        return PolicyDecision::HardBlocked(BlockReason::NetworkAdapter);
    }
    classify_functions(device, context, config.allow_unrouted_capture_nic)
}

fn classify_functions(
    device: &DeviceFacts,
    context: &PolicyContext,
    allow_network_descriptors: bool,
) -> PolicyDecision {
    use BlockReason::*;
    use PolicyDecision::*;
    // Linux v6.12 USB network and Realtek wireless driver tables also identify
    // controllers whose network driver has not bound yet.
    let nic = matches!(
        (device.vid, device.pid),
        (
            0x0bda,
            0x8050 | 0x8053 | 0x8152 | 0x8153 | 0x8155..=0x8157 | 0x815a | 0x8176
        ) | (0x0411, 0x003d | 0x006e)
            | (0x04bb, 0x0930)
            | (0x04f1, 0x3008)
            | (0x050d, 0x5055)
            | (0x0557, 0x2009)
            | (0x05ac, 0x1402)
            | (0x077b, 0x2226)
            | (0x0789, 0x0160)
            | (0x07aa, 0x0017)
            | (0x07b8, 0x420a)
            | (0x07d1, 0x3c05)
            | (0x0846, 0x1040)
            | (0x08dd, 0x0114 | 0x90ff)
            | (
                0x0b95,
                0x1720 | 0x172a | 0x1780 | 0x7720 | 0x772a | 0x772b | 0x7e2b
            )
            | (0x0db0, 0xa877)
            | (0x0df6, 0x0056 | 0x061c)
            | (0x1189, 0x0893)
            | (0x13b1, 0x0018)
            | (0x14ea, 0xab11)
            | (0x1557, 0x7720)
            | (0x1631, 0x6200)
            | (0x1737, 0x0039)
            | (0x17ef, 0x7203)
            | (0x2001, 0x1a00 | 0x1a02 | 0x3c05)
            | (0x33f7, 0x0004)
            | (0x6189, 0x182d)
    ) || (matches!((device.vid, device.pid), (0x0b95, 0x1790 | 0x178a))
        && device.classes().any(|triple| triple == (0xff, 0xff, 0)))
        || device
            .interfaces
            .iter()
            .any(|i| match (i.class, i.subclass, i.protocol) {
                (0xff, 0xff, 0) => matches!(
                    (device.vid, device.pid),
                    (0x04b4, 0x3610)
                        | (0x04e8, 0xa100)
                        | (0x050d, 0x0128)
                        | (0x0711, 0x0179)
                        | (0x07c9, 0x000e..=0x0010)
                        | (0x0930, 0x0a13)
                        | (0x0df6, 0x0072)
                        | (0x17ef, 0x304b)
                        | (0x2001, 0x4a00)
                ),
                (0xff, 0xff, 0xff) => matches!(
                    (device.vid, device.pid),
                    (0x0bda, 0x8178 | 0x817f | 0x819a | 0x8754 | 0x817c)
                        | (
                            0x2c7c,
                            0x0122 | 0x0125 | 0x0306 | 0x0512 | 0x0620 | 0x0800 | 0x0801
                        )
                ),
                _ => false,
            })
        || device.classes().any(|triple| {
            matches!(
                triple,
                (0x02, 0x06 | 0x0d | 0x0e, _)
                    | (0x02, 0x0c, 7)
                    | (0x02, 2, 0xff)
                    | (0xe0, 1, 3)
                    | (0xef, 1 | 4, 1)
            )
        });
    if nic && !allow_network_descriptors {
        return HardBlocked(NetworkAdapter);
    }

    if device.class == 3 && !device.interfaces.iter().any(|i| i.class == 3) {
        return HardBlocked(UnknownHid);
    }
    let mut input = match (device.class, device.subclass, device.protocol) {
        (3, 1, 1) => Some(InputKind::Keyboard),
        (3, 1, 2) => Some(InputKind::Mouse),
        _ => None,
    };
    for interface in &device.interfaces {
        let boot = match (interface.class, interface.subclass, interface.protocol) {
            (3, 1, 1) => Some(InputKind::Keyboard),
            (3, 1, 2) => Some(InputKind::Mouse),
            _ => None,
        };
        if interface.class == 3 && interface.hid_applications.is_empty() && boot.is_none() {
            return HardBlocked(UnknownHid);
        }
        input = input.or(boot);
        for &(page, usage) in &interface.hid_applications {
            input = input.or(match (page, usage) {
                (1, 1) => Some(InputKind::Pointer),
                (1, 2) => Some(InputKind::Mouse),
                (1, 6) => Some(InputKind::Keyboard),
                (1, 7) => Some(InputKind::Keypad),
                (0x0d, _) => Some(InputKind::Digitizer),
                (0, _) => return HardBlocked(UnknownHid),
                _ => None,
            });
        }
    }
    if let Some(kind) = input {
        return ProtectedInput(kind);
    }

    let warnings = descriptor_warnings(device, context);
    if warnings.is_empty() {
        Allow
    } else {
        AllowWithWarning(warnings)
    }
}

fn standalone_storage(device: &DeviceFacts) -> bool {
    let mut storage = device.interfaces.iter().filter(|i| i.class == 8).peekable();
    if storage.peek().is_none() {
        return device.class == 8;
    }
    // A companion must be a separate interface in the same configuration.
    // Track one number and whether there are more to keep large snapshots linear.
    let mut companions = [None; 256];
    for i in &device.interfaces {
        if i.configuration != 0 && i.alternate == 0 && matches!(i.class, 2 | 3 | 0xff) {
            let (first, multiple) =
                companions[usize::from(i.configuration)].get_or_insert((i.number, false));
            *multiple |= *first != i.number;
        }
    }
    storage.any(|i| {
        !matches!(companions[usize::from(i.configuration)],
            Some((first, multiple)) if multiple || first != i.number)
    })
}

/// Recompute warnings from an incoming snapshot. Only `classify` checks export safety.
pub fn descriptor_warnings(device: &DeviceFacts, context: &PolicyContext) -> Vec<WarningKind> {
    let mut warnings = Vec::new();
    if standalone_storage(device) {
        warnings.push(WarningKind::MassStorage);
    }
    if device.classes().any(|triple| triple == (0xe0, 1, 1)) {
        warnings.push(WarningKind::Bluetooth);
    }
    if (context.importer_macos || context.rtt > Duration::from_millis(25))
        && device
            .interfaces
            .iter()
            .flat_map(|i| &i.endpoint_attributes)
            .any(|attr| attr & 3 == 1)
    {
        warnings.push(WarningKind::Isochronous);
    }
    warnings
}

#[cfg(test)]
mod tests;
