use super::{invalid, network, wide};
use crate::{descriptor_facts, DeviceInfo};
use std::{
    collections::BTreeMap,
    ffi::c_void,
    fs::{File, OpenOptions},
    io,
    mem::size_of,
    os::windows::{fs::OpenOptionsExt, io::AsRawHandle},
    ptr::{null, null_mut},
};
use tokio::sync::Notify;
use usb_tunnel_policy::NetworkFacts;
use usb_tunnel_proto::{Descriptor, DescriptorSnapshot};
use windows_sys::{
    core::GUID,
    Win32::{
        Devices::{DeviceAndDriverInstallation::*, HumanInterfaceDevice::*, Usb::*},
        Foundation::GENERIC_WRITE,
        Storage::FileSystem::{FILE_SHARE_READ, FILE_SHARE_WRITE},
        System::IO::DeviceIoControl,
    },
};

pub(super) fn cm(code: CONFIGRET) -> io::Result<()> {
    match code {
        CR_SUCCESS => Ok(()),
        CR_NO_SUCH_DEVNODE => Err(io::Error::new(io::ErrorKind::NotFound, "device removed")),
        _ => Err(io::Error::other(format!("CfgMgr32 returned {code:#x}"))),
    }
}

fn strings(raw: &[u16]) -> impl Iterator<Item = String> + '_ {
    raw.split(|&n| n == 0)
        .take_while(|s| !s.is_empty())
        .map(String::from_utf16_lossy)
}

fn property(node: u32, key: u32) -> io::Result<String> {
    let mut data = [0u16; 2048];
    let mut size = (data.len() * 2) as u32;
    cm(unsafe {
        CM_Get_DevNode_Registry_PropertyW(
            node,
            key,
            null_mut(),
            data.as_mut_ptr().cast(),
            &mut size,
            0,
        )
    })?;
    let mut values = strings(&data);
    values
        .next()
        .ok_or_else(|| invalid("empty USB device property"))
}

fn locate(id: &str) -> io::Result<u32> {
    let mut node = 0;
    cm(unsafe { CM_Locate_DevNodeW(&mut node, wide(id).as_ptr(), 0) })?;
    Ok(node)
}

fn instance(node: u32) -> io::Result<String> {
    let mut id = [0; MAX_DEVICE_ID_LEN as usize];
    cm(unsafe { CM_Get_Device_IDW(node, id.as_mut_ptr(), MAX_DEVICE_ID_LEN, 0) })?;
    let mut values = strings(&id);
    values
        .next()
        .ok_or_else(|| invalid("empty USB instance ID"))
}

fn parent(node: u32) -> io::Result<u32> {
    let mut hub = 0;
    cm(unsafe { CM_Get_Parent(&mut hub, node, 0) })?;
    Ok(hub)
}

fn virtual_ancestor(mut node: u32) -> io::Result<bool> {
    for _ in 0..32 {
        let id = instance(node)?.to_ascii_uppercase();
        if id.contains("USBIP")
            || property(node, CM_DRP_SERVICE).is_ok_and(|s| s.eq_ignore_ascii_case("usbip2_ude"))
            || property(node, CM_DRP_HARDWAREID)
                .is_ok_and(|s| s.eq_ignore_ascii_case(r"ROOT\USBIP_WIN2\UDE"))
        {
            return Ok(true);
        }
        if id.starts_with("PCI\\") || id.starts_with("ACPI\\") {
            return Ok(false);
        }
        node = parent(node)?;
    }
    Err(invalid("unresolved USB controller ancestry"))
}

fn paths(id: &str, class: &GUID) -> io::Result<Vec<String>> {
    let id = wide(id);
    let mut size = 0;
    cm(unsafe { CM_Get_Device_Interface_List_SizeW(&mut size, class, id.as_ptr(), 0) })?;
    if size > 1 << 20 {
        return Err(invalid("oversize interface list"));
    }
    let mut buffer = vec![0u16; size as usize];
    cm(unsafe { CM_Get_Device_Interface_ListW(class, id.as_ptr(), buffer.as_mut_ptr(), size, 0) })?;
    Ok(strings(&buffer).collect())
}

fn open(path: &str, access: u32) -> io::Result<File> {
    OpenOptions::new()
        .access_mode(access)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
        .open(path)
}

fn usage(path: &str) -> io::Result<(u16, u16)> {
    let file = open(path, 0)?;
    let mut data = 0;
    let mut caps = HIDP_CAPS::default();
    unsafe {
        if !HidD_GetPreparsedData(file.as_raw_handle(), &mut data) {
            return Err(io::Error::last_os_error());
        }
        let status = HidP_GetCaps(data, &mut caps);
        if !HidD_FreePreparsedData(data) || status != HIDP_STATUS_SUCCESS {
            return Err(invalid("cannot inspect HID application"));
        }
    }
    Ok((caps.UsagePage, caps.Usage))
}

#[derive(Default)]
struct Evidence {
    network: NetworkFacts,
    usages: BTreeMap<Option<u8>, Vec<(u16, u16)>>,
}

impl Evidence {
    fn inspect(&mut self, root: u32, hid: bool) -> io::Result<()> {
        let mut guid = GUID::default();
        unsafe { HidD_GetHidGuid(&mut guid) };
        let mut queue = vec![(root, None)];
        for _ in 0..1024 {
            let Some((node, inherited)) = queue.pop() else {
                return Ok(());
            };
            let id = instance(node)?.to_ascii_uppercase();
            let interface = id
                .split_once("&MI_")
                .and_then(|(_, rest)| rest.get(..2))
                .and_then(|s| u8::from_str_radix(s, 16).ok())
                .or(inherited);
            // GUID_DEVCLASS_NET covers vendor-specific NICs and composite children.
            if property(node, CM_DRP_CLASSGUID)?
                .eq_ignore_ascii_case("{4d36e972-e325-11ce-bfc1-08002be10318}")
            {
                network::activity(node, &mut self.network)?;
            }
            if hid {
                for path in paths(&id, &guid)? {
                    self.usages
                        .entry(interface)
                        .or_default()
                        .push(usage(&path)?);
                }
            }
            let mut child = 0;
            let mut code = unsafe { CM_Get_Child(&mut child, node, 0) };
            while code != CR_NO_SUCH_DEVNODE {
                cm(code)?;
                if queue.len() >= 1024 {
                    return Err(invalid("USB device tree too large"));
                }
                queue.push((child, interface));
                let previous = child;
                code = unsafe { CM_Get_Sibling(&mut child, previous, 0) };
            }
        }
        Err(invalid("USB device tree too large"))
    }
}

fn ioctl(hub: &File, code: u32, buf: &mut [u8]) -> io::Result<usize> {
    let mut count = 0;
    let size = buf.len() as u32;
    let ptr = buf.as_mut_ptr().cast();
    if unsafe {
        DeviceIoControl(
            hub.as_raw_handle(),
            code,
            ptr,
            size,
            ptr,
            size,
            &mut count,
            null_mut(),
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    if count > size {
        return Err(invalid("invalid USB hub reply"));
    }
    Ok(count as usize)
}

fn config(hub: &File, port: u32, index: u8) -> io::Result<Vec<u8>> {
    // USB_DESCRIPTOR_REQUEST ends with a variable-length byte array at offset 12.
    let mut buf = vec![0; 12 + 9];
    buf[..4].copy_from_slice(&port.to_le_bytes());
    buf[4..8].copy_from_slice(&[0x80, 6, index, 2]);
    buf[10..12].copy_from_slice(&9u16.to_le_bytes());
    let code = IOCTL_USB_GET_DESCRIPTOR_FROM_NODE_CONNECTION;
    if ioctl(hub, code, &mut buf)? < 21 {
        return Err(invalid("short USB configuration header"));
    }
    let size = u16::from_le_bytes([buf[14], buf[15]]);
    if size < 9 {
        return Err(invalid("invalid USB configuration size"));
    }
    buf[10..12].copy_from_slice(&size.to_le_bytes());
    buf.resize(12 + size as usize, 0);
    if ioctl(hub, code, &mut buf)? != buf.len() {
        return Err(invalid("short USB configuration"));
    }
    Ok(buf.split_off(12))
}

pub(super) struct Physical {
    pub info: DeviceInfo,
    pub snapshot: DescriptorSnapshot,
    pub busid: String,
}

fn location(text: &str) -> io::Result<(u16, u16)> {
    let (port, bus) = text
        .strip_prefix("Port_#")
        .and_then(|s| s.split_once(".Hub_#"))
        .ok_or_else(|| invalid("unsupported USB hub location"))?;
    let number = |s: &str| {
        s.parse::<u16>()
            .ok()
            .filter(|&n| n != 0)
            .ok_or_else(|| invalid("invalid USB hub location"))
    };
    Ok((number(bus)?, number(port)?))
}

pub(super) fn inspect(id: &str) -> io::Result<Physical> {
    let node = locate(id)?;
    let port = property(node, CM_DRP_LOCATION_PATHS)?;
    let (bus, number) = location(&property(node, CM_DRP_LOCATION_INFORMATION)?)?;
    let hub_node = parent(node)?;
    let hub_paths = paths(&instance(hub_node)?, &GUID_DEVINTERFACE_USB_HUB)?;
    let hub = open(
        hub_paths.first().ok_or_else(|| invalid("no parent hub"))?,
        GENERIC_WRITE,
    )?;
    let mut buf = [0u8; 1024];
    buf[..4].copy_from_slice(&u32::from(number).to_le_bytes());
    let len = ioctl(&hub, IOCTL_USB_GET_NODE_CONNECTION_INFORMATION_EX, &mut buf)?;
    if len < size_of::<USB_NODE_CONNECTION_INFORMATION_EX>() - size_of::<USB_PIPE_INFO>() {
        return Err(invalid("short hub connection record"));
    }
    if i32::from_le_bytes([buf[31], buf[32], buf[33], buf[34]]) != DeviceConnected {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            "USB port disconnected",
        ));
    }
    let mut snapshot = DescriptorSnapshot {
        devid: u32::from(bus) << 16 | u32::from(number),
        speed: match buf[23] {
            0 => 1,
            1 => 2,
            2 => 3,
            _ => 5,
        },
        descriptors: vec![Descriptor {
            kind: 1,
            index: 0,
            w_index: 0,
            data: buf[4..22].to_vec(),
        }],
    };
    let mut total = 0;
    for index in 0..buf[21] {
        let data = config(&hub, number.into(), index)?;
        total += data.len();
        if total > 1 << 20 {
            return Err(invalid("oversize USB configurations"));
        }
        snapshot.descriptors.push(Descriptor {
            kind: 2,
            index,
            w_index: 0,
            data,
        });
    }
    let mut facts = descriptor_facts(&snapshot)?;
    facts.virtual_bus = virtual_ancestor(hub_node).ok();
    if facts.class != 9 {
        let mut evidence = Evidence::default();
        let interfaces = snapshot.interfaces()?;
        let count = interfaces.iter().filter(|i| i.class == 3).count();
        match evidence.inspect(node, count != 0) {
            Ok(()) => evidence.network.complete = true,
            Err(e) => log::trace!("Incomplete Windows USB evidence: {e}"),
        }
        facts.network = evidence.network;
        for (desc, fact) in interfaces.iter().zip(&mut facts.interfaces) {
            if desc.class == 3 && desc.alternate == 0 {
                let mut apps = evidence
                    .usages
                    .remove(&Some(desc.number))
                    .unwrap_or_default();
                if count == 1 {
                    apps.extend(evidence.usages.remove(&None).unwrap_or_default());
                }
                apps.sort_unstable();
                fact.hid_applications = apps;
            }
        }
    }
    let label = property(node, CM_DRP_FRIENDLYNAME)
        .or_else(|_| property(node, CM_DRP_DEVICEDESC))
        .unwrap_or_else(|_| format!("USB {:04x}:{:04x}", facts.vid, facts.pid));
    Ok(Physical {
        info: DeviceInfo {
            id: id.to_owned(),
            port,
            facts,
            label,
        },
        snapshot,
        busid: format!("{bus}-{number}"),
    })
}

pub(super) fn enumerate(only_port: Option<&str>) -> io::Result<Vec<DeviceInfo>> {
    let flags = CM_GETIDLIST_FILTER_ENUMERATOR | CM_GETIDLIST_FILTER_PRESENT;
    let usb = wide("USB");
    let mut size = 0;
    cm(unsafe { CM_Get_Device_ID_List_SizeW(&mut size, usb.as_ptr(), flags) })?;
    if size > 1 << 22 {
        return Err(invalid("oversize USB device list"));
    }
    let mut buffer = vec![0u16; size as usize];
    cm(unsafe { CM_Get_Device_ID_ListW(usb.as_ptr(), buffer.as_mut_ptr(), size, flags) })?;
    let mut found = Vec::new();
    for id in strings(&buffer) {
        if !id.starts_with("USB\\VID_") || id.split('\\').nth(1).is_some_and(|s| s.contains("&MI_"))
        {
            continue;
        }
        if let Some(port) = only_port {
            if locate(&id)
                .and_then(|node| property(node, CM_DRP_LOCATION_PATHS))
                .as_deref()
                .ok()
                != Some(port)
            {
                continue;
            }
        }
        match inspect(&id) {
            Ok(device) if only_port.map_or(true, |p| p == device.info.port) => {
                found.push(device.info)
            }
            Ok(_) => (),
            Err(e) => log::trace!("Skipping uninspectable Windows USB device: {e}"),
        }
    }
    Ok(found)
}

pub(super) static ARRIVAL: Notify = Notify::const_new();

pub(super) struct Registration(usize);

impl Registration {
    pub fn new() -> io::Result<Self> {
        unsafe extern "system" fn notify(
            _: HCMNOTIFICATION,
            _: *const c_void,
            action: CM_NOTIFY_ACTION,
            _: *const CM_NOTIFY_EVENT_DATA,
            _: u32,
        ) -> u32 {
            if action == CM_NOTIFY_ACTION_DEVICEINTERFACEARRIVAL {
                ARRIVAL.notify_waiters();
            }
            0
        }
        let filter = CM_NOTIFY_FILTER {
            cbSize: size_of::<CM_NOTIFY_FILTER>() as u32,
            FilterType: CM_NOTIFY_FILTER_TYPE_DEVICEINTERFACE,
            u: CM_NOTIFY_FILTER_0 {
                DeviceInterface: CM_NOTIFY_FILTER_0_0 {
                    ClassGuid: GUID_DEVINTERFACE_USB_DEVICE,
                },
            },
            ..Default::default()
        };
        let mut handle = null_mut();
        cm(unsafe { CM_Register_Notification(&filter, null(), Some(notify), &mut handle) })?;
        Ok(Self(handle as usize))
    }
}

impl Drop for Registration {
    fn drop(&mut self) {
        if let Err(e) = cm(unsafe { CM_Unregister_Notification(self.0 as HCMNOTIFICATION) }) {
            log::trace!("USB notification cleanup failed: {e}");
        }
    }
}
