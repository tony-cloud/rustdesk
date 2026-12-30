use super::{devices::cm, invalid, wide, win32};
use std::{
    ffi::CStr,
    io,
    mem::size_of,
    ptr::{null, null_mut},
};
use usb_tunnel_policy::NetworkFacts;
use windows_sys::Win32::{
    Devices::DeviceAndDriverInstallation::{
        CM_Open_DevNode_Key, RegDisposition_OpenExisting, CM_REGISTRY_SOFTWARE,
    },
    Foundation::{ERROR_BUFFER_OVERFLOW, ERROR_INSUFFICIENT_BUFFER},
    NetworkManagement::{
        IpHelper::*,
        Ndis::{IfOperStatusDown, MediaConnectStateDisconnected, IF_OPER_STATUS},
    },
    Networking::WinSock::{AF_INET, AF_INET6, AF_UNSPEC},
    System::{Registry::*, Services::*},
};

fn adapter_name(node: u32) -> io::Result<String> {
    let mut key = null_mut();
    let mut value = [0u16; 64];
    let mut bytes = (value.len() * 2) as u32;
    unsafe {
        cm(CM_Open_DevNode_Key(
            node,
            KEY_READ,
            0,
            RegDisposition_OpenExisting,
            &mut key,
            CM_REGISTRY_SOFTWARE,
        ))?;
        let status = RegGetValueW(
            key,
            null(),
            wide("NetCfgInstanceId").as_ptr(),
            RRF_RT_REG_SZ,
            null_mut(),
            value.as_mut_ptr().cast(),
            &mut bytes,
        );
        win32(RegCloseKey(key))?;
        win32(status)?;
    }
    Ok(String::from_utf16_lossy(
        &value[..(bytes as usize / 2).saturating_sub(1)],
    ))
}

fn record_link(facts: &mut NetworkFacts, status: IF_OPER_STATUS, link: &MIB_IF_ROW2) {
    // A bridge or vSwitch can own the IP and route while the USB member
    // carries the session. Only a confirmed disconnected link rules that out.
    facts.carries_session |= status != IfOperStatusDown
        || link.OperStatus != IfOperStatusDown
        || link.MediaConnectState != MediaConnectStateDisconnected;
}

pub(super) fn activity(node: u32, facts: &mut NetworkFacts) -> io::Result<()> {
    facts.is_nic = true;
    let name = adapter_name(node)?;
    let mut size = 15 * 1024;
    let mut storage;
    let mut adapter;
    loop {
        if size > 16 * 1024 * 1024 {
            return Err(invalid("adapter list too large"));
        }
        storage = vec![0u64; (size as usize).div_ceil(8)];
        adapter = storage.as_mut_ptr().cast::<IP_ADAPTER_ADDRESSES_LH>();
        let status = unsafe {
            GetAdaptersAddresses(
                AF_UNSPEC.into(),
                GAA_FLAG_INCLUDE_ALL_INTERFACES,
                null(),
                adapter,
                &mut size,
            )
        };
        if status != ERROR_BUFFER_OVERFLOW {
            win32(status)?;
            break;
        }
    }
    // AdapterName, Next and the unicast list point into storage for this call.
    unsafe {
        while !adapter.is_null() {
            let item = &*adapter;
            if !item.AdapterName.is_null()
                && CStr::from_ptr(item.AdapterName.cast())
                    .to_bytes()
                    .eq_ignore_ascii_case(name.as_bytes())
            {
                facts.has_ip |= !item.FirstUnicastAddress.is_null();
                let mut routes = null_mut();
                win32(GetIpForwardTable2(AF_UNSPEC, &mut routes))?;
                if routes.is_null() {
                    return Err(invalid("missing Windows route table"));
                }
                let rows = std::slice::from_raw_parts(
                    (*routes).Table.as_ptr(),
                    (*routes).NumEntries as usize,
                );
                facts.has_route |= rows
                    .iter()
                    .any(|r| r.InterfaceLuid.Value == item.Luid.Value);
                FreeMibTable(routes.cast());
                let mut link = MIB_IF_ROW2 {
                    InterfaceLuid: item.Luid,
                    ..Default::default()
                };
                win32(GetIfEntry2(&mut link))?;
                record_link(facts, item.OperStatus, &link);
                return Ok(());
            }
            adapter = item.Next;
        }
    }
    Err(invalid(
        "network device missing from the Windows adapter table",
    ))
}

fn service_pid() -> io::Result<u32> {
    let mut status = SERVICE_STATUS_PROCESS::default();
    let mut bytes = 0;
    unsafe {
        let manager = OpenSCManagerW(null(), null(), SC_MANAGER_CONNECT);
        if manager.is_null() {
            return Err(io::Error::last_os_error());
        }
        let service = OpenServiceW(manager, wide("usbipd").as_ptr(), SERVICE_QUERY_STATUS);
        let err = io::Error::last_os_error();
        CloseServiceHandle(manager);
        if service.is_null() {
            return Err(err);
        }
        let ok = QueryServiceStatusEx(
            service,
            SC_STATUS_PROCESS_INFO,
            (&mut status as *mut SERVICE_STATUS_PROCESS).cast(),
            size_of::<SERVICE_STATUS_PROCESS>() as u32,
            &mut bytes,
        );
        let err = io::Error::last_os_error();
        CloseServiceHandle(service);
        if ok == 0 {
            return Err(err);
        }
    }
    if status.dwCurrentState != SERVICE_RUNNING || status.dwProcessId == 0 {
        return Err(io::Error::new(
            io::ErrorKind::NotConnected,
            "loopback usbipd service is stopped",
        ));
    }
    Ok(status.dwProcessId)
}

fn tcp(family: u16) -> io::Result<Vec<u32>> {
    let mut bytes = 0;
    let mut table = Vec::<u32>::new();
    for _ in 0..4 {
        let buffer = if table.is_empty() {
            null_mut()
        } else {
            table.as_mut_ptr()
        };
        let status = unsafe {
            GetExtendedTcpTable(
                buffer.cast(),
                &mut bytes,
                0,
                family.into(),
                TCP_TABLE_OWNER_PID_LISTENER,
                0,
            )
        };
        if status != ERROR_INSUFFICIENT_BUFFER {
            win32(status)?;
            return Ok(table);
        }
        if bytes > 16 * 1024 * 1024 {
            return Err(invalid("TCP listener table too large"));
        }
        table.resize((bytes as usize).div_ceil(4), 0u32);
    }
    Err(invalid("TCP listener table changed during inspection"))
}

pub(super) const PORT: u16 = 3240;

fn isolated(pid: u32, v4: &[MIB_TCPROW_OWNER_PID], v6: &[MIB_TCP6ROW_OWNER_PID]) -> bool {
    let on_port = |port: u32| u16::from_be(port as u16) == PORT;
    let mut listeners = v4.iter().filter(|r| on_port(r.dwLocalPort));
    listeners
        .next()
        .is_some_and(|r| r.dwOwningPid == pid && r.dwLocalAddr.to_ne_bytes() == [127, 0, 0, 1])
        && listeners.next().is_none()
        && !v6.iter().any(|r| on_port(r.dwLocalPort))
}

pub(super) fn verify_service() -> io::Result<()> {
    let pid = service_pid()?;
    let ipv4 = tcp(AF_INET)?;
    let ipv6 = tcp(AF_INET6)?;
    // These two MIB tables have a DWORD count followed by DWORD-aligned rows.
    let (n4, v4) = ipv4
        .split_first()
        .ok_or_else(|| invalid("missing TCP table"))?;
    let (n6, v6) = ipv6
        .split_first()
        .ok_or_else(|| invalid("missing TCP6 table"))?;
    if *n4 as usize > v4.len() * 4 / size_of::<MIB_TCPROW_OWNER_PID>()
        || *n6 as usize > v6.len() * 4 / size_of::<MIB_TCP6ROW_OWNER_PID>()
    {
        return Err(invalid("truncated TCP listener table"));
    }
    let safe = unsafe {
        isolated(
            pid,
            std::slice::from_raw_parts(v4.as_ptr().cast(), *n4 as usize),
            std::slice::from_raw_parts(v6.as_ptr().cast(), *n6 as usize),
        )
    };
    if !safe {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "USB export requires the loopback-only usbipd service on 127.0.0.1:3240",
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use usb_tunnel_policy::{classify, DeviceFacts, InterfaceFacts, PolicyConfig, PolicyDecision};
    use windows_sys::Win32::NetworkManagement::Ndis::{
        IfOperStatusUp, MediaConnectStateConnected, MediaConnectStateUnknown,
    };

    #[test]
    fn expert_mode_requires_a_confirmed_disconnected_usb_link() {
        let config = PolicyConfig {
            allow_unrouted_capture_nic: true,
        };
        let decide = |status, media| {
            let mut device = DeviceFacts {
                virtual_bus: Some(false),
                interfaces: vec![InterfaceFacts {
                    class: 0xff,
                    ..Default::default()
                }],
                network: NetworkFacts {
                    is_nic: true,
                    complete: true,
                    ..Default::default()
                },
                ..Default::default()
            };
            let link = MIB_IF_ROW2 {
                OperStatus: status,
                MediaConnectState: media,
                ..Default::default()
            };
            record_link(&mut device.network, status, &link);
            classify(&device, &config, &Default::default())
        };
        for (status, media) in [
            (IfOperStatusUp, MediaConnectStateConnected),
            (IfOperStatusDown, MediaConnectStateConnected),
            (IfOperStatusDown, MediaConnectStateUnknown),
        ] {
            assert!(matches!(
                decide(status, media),
                PolicyDecision::HardBlocked(_)
            ));
        }
        assert_eq!(
            decide(IfOperStatusDown, MediaConnectStateDisconnected),
            PolicyDecision::Allow
        );
    }

    #[test]
    fn only_the_expected_ipv4_loopback_service_may_listen() {
        let mut row = MIB_TCPROW_OWNER_PID {
            dwOwningPid: 12,
            dwLocalAddr: u32::from_ne_bytes([127, 0, 0, 1]),
            dwLocalPort: PORT.to_be().into(),
            ..Default::default()
        };
        assert!(isolated(12, &[row], &[]));
        assert!(!isolated(15, &[row], &[]));
        let ipv6 = MIB_TCP6ROW_OWNER_PID {
            dwLocalPort: row.dwLocalPort,
            ..Default::default()
        };
        assert!(!isolated(12, &[row], &[ipv6]));
        row.dwLocalAddr = 0;
        assert!(!isolated(12, &[row], &[]));
    }
}
