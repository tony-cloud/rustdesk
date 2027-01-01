use super::denied;
use std::{
    io,
    mem::size_of,
    os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle},
    ptr::{addr_of_mut, null_mut},
    sync::Arc,
    time::Duration,
};
use usb_tunnel_platform::{Approval, Attached, Backend, Captured, DeviceInfo, WindowsBackend};
use usb_tunnel_policy::{classify, BlockReason, PolicyDecision};
use usb_tunnel_proto::DescriptorSnapshot;
use usb_tunnel_proxy::session::Export;
use windows_sys::Win32::{
    Security::{GetTokenInformation, TokenElevation, TOKEN_ELEVATION, TOKEN_QUERY},
    System::Threading::{GetCurrentProcess, OpenProcessToken},
};

fn require_elevation() -> io::Result<()> {
    let mut raw = null_mut();
    if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut raw) } == 0 {
        return Err(io::Error::last_os_error());
    }
    let token = unsafe { OwnedHandle::from_raw_handle(raw) };
    let mut elevation = TOKEN_ELEVATION::default();
    let mut size = 0;
    if unsafe {
        GetTokenInformation(
            token.as_raw_handle(),
            TokenElevation,
            addr_of_mut!(elevation).cast(),
            size_of::<TOKEN_ELEVATION>() as u32,
            &mut size,
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    if elevation.TokenIsElevated == 0 {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "Run USB sharing from an elevated administrator console",
        ));
    }
    Ok(())
}

struct Exporter {
    instance: String,
    port: String,
    target: (u16, u16),
    reconnect: bool,
}

pub(super) fn exporter(
    instance: String,
    port: String,
    vid: u16,
    pid: u16,
    reconnect: bool,
) -> io::Result<Arc<dyn Backend>> {
    require_elevation()?;
    if instance.trim().is_empty() || port.trim().is_empty() {
        return Err(denied());
    }
    Ok(Arc::new(Exporter {
        instance,
        port,
        target: (vid, pid),
        reconnect,
    }))
}

pub(super) async fn offer(backend: &dyn Backend, rtt: Duration) -> io::Result<Export> {
    let mut devices = tokio::time::timeout(Duration::from_secs(5), backend.enumerate()).await??;
    let device = devices.pop().ok_or_else(denied)?;
    let mut approval = Approval::default();
    approval.context.rtt = rtt;
    let decision = classify(&device.facts, &approval.config, &approval.context);
    if decision != PolicyDecision::Allow {
        let reason = match decision {
            PolicyDecision::HardBlocked(BlockReason::IncompleteNetwork) => {
                "USB policy blocked sharing because network checks were incomplete"
            }
            _ => "USB policy requires a different device or interactive approval",
        };
        return Err(io::Error::new(io::ErrorKind::PermissionDenied, reason));
    }
    Ok(Export {
        device_id: 1,
        device,
        approval,
        options: Default::default(),
    })
}

impl Exporter {
    fn select(&self, devices: Vec<DeviceInfo>) -> io::Result<DeviceInfo> {
        let mut candidates = devices
            .into_iter()
            .filter(|d| (d.facts.vid, d.facts.pid) == self.target);
        let device = candidates.next().ok_or_else(|| {
            io::Error::new(io::ErrorKind::NotFound, "Selected USB device unavailable")
        })?;
        if candidates.next().is_some()
            || !device.id.eq_ignore_ascii_case(&self.instance)
            || device.port != self.port
        {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "USB selection is ambiguous or the instance or location changed",
            ));
        }
        Ok(device)
    }
}

#[async_trait::async_trait]
impl Backend for Exporter {
    async fn enumerate(&self) -> io::Result<Vec<DeviceInfo>> {
        Ok(vec![self.select(WindowsBackend.enumerate().await?)?])
    }

    async fn capture(&self, device: &DeviceInfo, approval: &Approval) -> io::Result<Captured> {
        require_elevation()?;
        let observed = self.enumerate().await?.pop().ok_or_else(denied)?;
        approval.check_fresh(device, &observed)?;
        WindowsBackend.capture(device, approval).await
    }

    async fn attach(&self, _: &DescriptorSnapshot) -> io::Result<Attached> {
        Err(denied())
    }

    async fn wait_for_arrival(&self, port: &str) -> io::Result<DeviceInfo> {
        if !self.reconnect || port != self.port {
            return Err(denied());
        }
        // The native wait inspects only this port. Capture repeats the full
        // enumeration to reject another device with the same VID/PID.
        self.select(vec![WindowsBackend.wait_for_arrival(port).await?])
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn reconnect_requires_the_original_port_and_instance() {
        let mut selector = Exporter {
            instance: r"USB\VID_1234&PID_ABCD\ABC".into(),
            port: "PCIROOT(0)#USB(1)".into(),
            target: (0x1234, 0xabcd),
            reconnect: false,
        };
        assert!(selector.wait_for_arrival(&selector.port).await.is_err());
        selector.reconnect = true;
        assert!(selector
            .wait_for_arrival("PCIROOT(0)#USB(2)")
            .await
            .is_err());
        let device = DeviceInfo {
            id: r"USB\VID_1234&PID_ABCD\abc".into(),
            port: selector.port.clone(),
            label: String::new(),
            facts: usb_tunnel_policy::DeviceFacts {
                vid: 0x1234,
                pid: 0xabcd,
                ..Default::default()
            },
        };
        assert_eq!(selector.select(vec![device.clone()]).unwrap(), device);
        let mut replacement = device.clone();
        replacement.facts.pid += 1;
        assert!(selector.select(vec![replacement]).is_err());
        let mut other = device.clone();
        other.id.push('1');
        assert!(selector.select(vec![other.clone()]).is_err());
        assert!(selector.select(vec![device.clone(), other]).is_err());
        selector.port.make_ascii_lowercase();
        assert!(selector.select(vec![device]).is_err());
    }
}
