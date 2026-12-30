use super::{invalid, number};
use std::{
    collections::HashSet,
    fs, io,
    num::NonZeroU32,
    os::fd::{AsRawFd, FromRawFd, OwnedFd},
    path::Path,
    time::{Duration, Instant},
};
use usb_tunnel_policy::NetworkFacts;

pub(super) fn inspect(
    device: &Path,
    interfaces: &[std::path::PathBuf],
    session: Option<NonZeroU32>,
) -> io::Result<NetworkFacts> {
    let mut indices = HashSet::new();
    for interface in interfaces {
        let net = interface.join("net");
        if net.try_exists()? {
            for entry in fs::read_dir(net)? {
                indices.insert(number(&entry?.path().join("ifindex"))?);
            }
        }
    }
    // Some wireless and modem drivers register their netdev below an intermediate device.
    for entry in fs::read_dir("/sys/class/net")? {
        let path = entry?.path().canonicalize()?;
        if path.starts_with(device) {
            indices.insert(number(&path.join("ifindex"))?);
        }
    }
    let mut facts = NetworkFacts {
        complete: true,
        ..Default::default()
    };
    if indices.is_empty() {
        return Ok(facts);
    }
    facts.is_nic = true;
    facts.complete = session.is_some();
    facts.carries_session = session.is_some_and(|s| indices.contains(&s.get()));
    for index in &indices {
        // A bonded or bridged interface can carry traffic assigned to its master.
        let mut name = [0; libc::IF_NAMESIZE];
        // SAFETY: if_indextoname writes at most IF_NAMESIZE bytes, including the NUL.
        if unsafe { libc::if_indextoname(*index, name.as_mut_ptr()) }.is_null() {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: if_indextoname succeeded and NUL terminated the buffer.
        let name = unsafe { std::ffi::CStr::from_ptr(name.as_ptr()) }
            .to_str()
            .map_err(|_| invalid("invalid network interface name"))?;
        let netdev = Path::new("/sys/class/net").join(name);
        if !netdev.canonicalize()?.starts_with(device)
            || fs::read_dir(netdev)?.try_fold(false, |upper, entry| {
                Ok::<_, io::Error>(
                    upper || entry?.file_name().as_encoded_bytes().starts_with(b"upper_"),
                )
            })?
        {
            facts.complete = false;
        }
    }
    dump(libc::RTM_GETADDR, |record| {
        if record.len() < 8 {
            return Err(invalid("short ifaddrmsg"));
        }
        if matches!(record[0] as i32, libc::AF_INET | libc::AF_INET6) {
            facts.has_ip |= indices.contains(&word(&record[4..]));
        }
        Ok(())
    })?;
    // Include policy routing tables, not just the main IPv4 table in /proc/net/route.
    dump(libc::RTM_GETROUTE, |record| {
        if record.len() < 12 {
            return Err(invalid("short rtmsg"));
        }
        let mut attrs = &record[12..];
        while !attrs.is_empty() {
            if attrs.len() < 4 {
                return Err(invalid("short route attribute"));
            }
            let len = usize::from(half(attrs));
            if !(4..=attrs.len()).contains(&len) {
                return Err(invalid("invalid route attribute"));
            }
            match half(&attrs[2..]) {
                libc::RTA_OIF if len == 8 => facts.has_route |= indices.contains(&word(&attrs[4..])),
                // Multipath or indirect nexthop references cannot establish an idle adapter.
                libc::RTA_OIF | libc::RTA_MULTIPATH | 30 /* RTA_NH_ID */ => facts.complete = false,
                _ => {}
            }
            attrs = attrs.get(len.next_multiple_of(4)..).unwrap_or_default();
        }
        Ok(())
    })?;
    Ok(facts)
}

fn half(bytes: &[u8]) -> u16 {
    u16::from_ne_bytes([bytes[0], bytes[1]])
}

fn word(bytes: &[u8]) -> u32 {
    u32::from_ne_bytes([bytes[0], bytes[1], bytes[2], bytes[3]])
}

pub(super) fn socket(protocol: i32, flags: i32) -> io::Result<OwnedFd> {
    // SAFETY: a successful socket call returns a new owned file descriptor.
    unsafe {
        let fd = libc::socket(
            libc::AF_NETLINK,
            libc::SOCK_RAW | libc::SOCK_CLOEXEC | flags,
            protocol,
        );
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(OwnedFd::from_raw_fd(fd))
    }
}

fn dump(kind: u16, mut visit: impl FnMut(&[u8]) -> io::Result<()>) -> io::Result<()> {
    let socket = socket(libc::NETLINK_ROUTE, 0)?;
    let fd = socket.as_raw_fd();
    // nlmsghdr followed by ifaddrmsg or rtmsg with family AF_UNSPEC.
    let mut request = [0u8; 28];
    let len = if kind == libc::RTM_GETADDR { 24u32 } else { 28 };
    request[..4].copy_from_slice(&len.to_ne_bytes());
    request[4..6].copy_from_slice(&kind.to_ne_bytes());
    request[6..8].copy_from_slice(&((libc::NLM_F_REQUEST | libc::NLM_F_DUMP) as u16).to_ne_bytes());
    request[8..12].copy_from_slice(&1u32.to_ne_bytes());
    // SAFETY: send reads len initialized bytes, and the default destination is the kernel.
    if unsafe { libc::send(fd, request.as_ptr().cast(), len as usize, 0) } < 0 {
        return Err(io::Error::last_os_error());
    }
    let mut buf = vec![0u8; 65536];
    let deadline = Instant::now() + Duration::from_millis(500);
    while Instant::now() < deadline {
        let mut pollfd = libc::pollfd {
            fd,
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: poll has one writable pollfd, recvfrom has a live buffer and address.
        let received = unsafe {
            if libc::poll(&mut pollfd, 1, 100) < 0 {
                return Err(io::Error::last_os_error());
            }
            if pollfd.revents == 0 {
                continue;
            }
            let mut from: libc::sockaddr_nl = std::mem::zeroed();
            let mut size = std::mem::size_of_val(&from) as libc::socklen_t;
            let n = libc::recvfrom(
                fd,
                buf.as_mut_ptr().cast(),
                buf.len(),
                libc::MSG_TRUNC | libc::MSG_DONTWAIT,
                (&mut from as *mut libc::sockaddr_nl).cast(),
                &mut size,
            );
            if n < 0 {
                return Err(io::Error::last_os_error());
            }
            if from.nl_pid != 0 || n == 0 || n as usize > buf.len() {
                return Err(invalid("untrusted or truncated routing dump"));
            }
            n as usize
        };
        let mut bytes = &buf[..received];
        while !bytes.is_empty() {
            if bytes.len() < 16 || word(&bytes[8..]) != 1 || half(&bytes[6..]) & 0x10 != 0 {
                return Err(invalid("incomplete routing dump"));
            }
            let len = word(bytes) as usize;
            if !(16..=bytes.len()).contains(&len) {
                return Err(invalid("invalid routing record"));
            }
            let payload = &bytes[16..len];
            match half(&bytes[4..]) {
                3 if payload.len() >= 4 && word(payload) == 0 => return Ok(()), // NLMSG_DONE
                reply if reply == kind - 2 => visit(payload)?,
                _ => return Err(invalid("routing dump failed")),
            }
            bytes = bytes.get(len.next_multiple_of(4)..).unwrap_or_default();
        }
    }
    Err(io::Error::new(
        io::ErrorKind::TimedOut,
        "routing dump timed out",
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kernel_network_dumps_include_loopback() -> io::Result<()> {
        let mut has_loopback = false;
        dump(libc::RTM_GETADDR, |record| {
            has_loopback |= record.len() >= 8 && word(&record[4..]) == 1;
            Ok(())
        })?;
        dump(libc::RTM_GETROUTE, |_| Ok(()))?;
        assert!(has_loopback);
        Ok(())
    }
}
