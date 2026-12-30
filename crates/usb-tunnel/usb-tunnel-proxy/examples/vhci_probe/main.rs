//! One-shot control-transfer probe for a dedicated CDC-ACM adapter.
//! Close all consoles first. Capture and release can reset the device.

use std::io;
#[cfg(any(target_os = "macos", target_os = "linux", windows, test))]
use {
    usb_tunnel_platform::descriptor_facts,
    usb_tunnel_policy::{classify_incoming, DeviceFacts, PolicyContext, PolicyDecision},
    usb_tunnel_proto::DescriptorSnapshot,
};

#[cfg(any(target_os = "macos", test))]
mod gate;
#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "macos")]
mod macos;
#[cfg(any(windows, test))]
mod windows;

#[cfg(any(target_os = "macos", target_os = "linux", windows, test))]
const DEVICE_ID: u64 = 1;
#[cfg(any(target_os = "macos", target_os = "linux", windows, test))]
const GENERATION: u32 = 1;
#[cfg(any(target_os = "macos", target_os = "linux", windows, test))]
const VID: u16 = 0x1a86;
#[cfg(any(target_os = "macos", target_os = "linux", windows, test))]
const PID: u16 = 0x55d3;

#[cfg(any(target_os = "macos", target_os = "linux", windows, test))]
fn invalid(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

#[cfg(any(target_os = "macos", target_os = "linux", windows, test))]
fn check_device(facts: &DeviceFacts) -> io::Result<()> {
    if (facts.vid, facts.pid) != (VID, PID)
        || facts.interfaces.len() != 2
        || !facts
            .interfaces
            .iter()
            .any(|i| i.class == 2 && i.subclass == 2)
        || !facts.interfaces.iter().any(|i| i.class == 0x0a)
    {
        return Err(invalid(
            "expected one CDC-ACM control and one data interface",
        ));
    }
    Ok(())
}

#[cfg(any(target_os = "macos", target_os = "linux", windows, test))]
fn validate_snapshot(snapshot: &DescriptorSnapshot) -> io::Result<u8> {
    let facts = descriptor_facts(snapshot)?;
    check_device(&facts)?;
    let context = PolicyContext {
        rtt: std::time::Duration::from_millis(160),
        importer_macos: false,
    };
    if classify_incoming(&facts, &context) != PolicyDecision::Allow {
        return Err(invalid("incoming USB policy denied this device"));
    }
    let configuration = snapshot
        .get(2, 0, 0)
        .filter(|_| snapshot.get(2, 1, 0).is_none())
        .map(|desc| desc[5])
        .filter(|&value| value != 0)
        .ok_or_else(|| invalid("expected one nonzero configuration"))?;
    let interfaces = snapshot.interfaces()?;
    if interfaces.iter().any(|i| i.alternate != 0) {
        return Err(invalid("unexpected CDC alternate setting"));
    }
    let mut bulk_in = interfaces
        .iter()
        .filter(|i| i.class == 0x0a && i.alternate == 0)
        .flat_map(|i| &i.endpoints)
        .filter(|ep| ep.address & 0x80 != 0 && ep.attributes & 3 == 2);
    if !bulk_in
        .next()
        .is_some_and(|ep| (1..=1024).contains(&ep.max_packet_size))
        || bulk_in.next().is_some()
    {
        return Err(invalid("expected one CDC Bulk IN endpoint"));
    }
    Ok(configuration)
}

#[cfg(any(target_os = "macos", target_os = "linux", windows))]
#[tokio::main(flavor = "current_thread")]
async fn main() -> io::Result<()> {
    #[cfg(target_os = "linux")]
    use linux as platform;
    #[cfg(target_os = "macos")]
    use macos as platform;
    #[cfg(windows)]
    use windows as platform;

    let args: Vec<_> = std::env::args().skip(1).collect();
    platform::run(&args).await
}

#[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
fn main() -> io::Result<()> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "vhci_probe requires macOS, Linux or Windows",
    ))
}

#[cfg(any(target_os = "macos", test))]
fn synthetic() -> DescriptorSnapshot {
    use usb_tunnel_proto::Descriptor;

    let device = vec![
        18, 1, 0, 2, 2, 0, 0, 64, 0x86, 0x1a, 0xd3, 0x55, 0, 1, 0, 0, 0, 1,
    ];
    #[rustfmt::skip]
    let configuration = vec![
        9, 2, 67, 0, 2, 1, 0, 0x80, 50,
        9, 4, 0, 0, 1, 2, 2, 1, 0,
        5, 0x24, 0, 0x10, 1,
        5, 0x24, 1, 0, 1,
        4, 0x24, 2, 2,
        5, 0x24, 6, 0, 1,
        7, 5, 0x81, 3, 16, 0, 16,
        9, 4, 1, 0, 2, 0x0a, 0, 0, 0,
        7, 5, 0x82, 2, 64, 0, 0,
        7, 5, 0x02, 2, 64, 0, 0,
    ];
    DescriptorSnapshot {
        devid: 0x0042_0001,
        speed: 2,
        descriptors: [device, configuration]
            .into_iter()
            .map(|data| Descriptor {
                kind: data[1],
                index: 0,
                w_index: 0,
                data,
            })
            .collect(),
    }
}
