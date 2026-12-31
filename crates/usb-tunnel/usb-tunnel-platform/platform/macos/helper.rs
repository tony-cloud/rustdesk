use std::{
    cell::RefCell,
    collections::HashMap,
    env, io,
    os::{fd::FromRawFd, unix::net::UnixStream as StdStream},
    process::Command,
    sync::OnceLock,
};
use tokio::{io::AsyncWriteExt, net::UnixStream, sync::mpsc};
use usb_tunnel_proto::{
    read_reply, write_urb, IsoPacket, Pending, Urb, CMD_SUBMIT, CMD_UNLINK, DIR_OUT, MAX_DATA,
    RET_UNLINK,
};

#[link(name = "usb_tunnel_controller", kind = "static")]
#[link(name = "Foundation", kind = "framework")]
#[link(name = "IOUSBHost", kind = "framework")]
#[link(name = "IOKit", kind = "framework")]
#[link(name = "CoreFoundation", kind = "framework")]
#[link(name = "Security", kind = "framework")]
extern "C" {
    fn getuid() -> u32;
    fn geteuid() -> u32;
    fn usb_tunnel_entitled() -> bool;
    fn usb_tunnel_root_peer() -> bool;
    fn usb_tunnel_open(speed: u32) -> bool;
    fn usb_tunnel_close();
    fn usb_tunnel_complete(seqnum: u32, status: i32, bytes: *const u8, length: u32) -> bool;
}

struct Controller;

impl Controller {
    fn open(speed: u32) -> io::Result<Self> {
        if unsafe { usb_tunnel_open(speed) } {
            Ok(Self)
        } else {
            Err(denied("IOUSBHostControllerInterface initialization failed"))
        }
    }
}

impl Drop for Controller {
    fn drop(&mut self) {
        unsafe { usb_tunnel_close() }
    }
}

struct Requests {
    devid: u32,
    speed: u32,
    tx: mpsc::Sender<Urb>,
}

static REQUESTS: OnceLock<Requests> = OnceLock::new();

#[no_mangle]
unsafe extern "C" fn usb_tunnel_request(
    seqnum: u32,
    target: u32,
    endpoint: u8,
    setup: u64,
    iso: bool,
    interval: u8,
    buffer: *const u8,
    length: u32,
) -> bool {
    let Some(requests) = REQUESTS.get() else {
        return false;
    };
    if length as usize > MAX_DATA - 64 || endpoint & 0x70 != 0 {
        return false;
    }
    let mut urb = Urb {
        command: if target == 0 { CMD_SUBMIT } else { CMD_UNLINK },
        seqnum,
        devid: requests.devid,
        direction: u32::from(endpoint >> 7),
        ep: u32::from(endpoint & 15),
        setup: setup.to_le_bytes(),
        length,
        unlink_seqnum: target,
        ..Urb::default()
    };
    if length != 0 && urb.direction == DIR_OUT {
        if buffer.is_null() {
            return false;
        }
        // The IOUSBHost mapping expires when the controller acknowledges this slot.
        urb.data = unsafe { std::slice::from_raw_parts(buffer, length as usize) }.to_vec();
    }
    if iso {
        // Controller frame counters are unrelated across hosts. Send one service
        // opportunity per URB, scheduled at the next available exporter frame.
        urb.transfer_flags = 2; // URB_ISO_ASAP
        urb.start_frame = -1;
        urb.iso.push(IsoPacket {
            length,
            ..IsoPacket::default()
        });
    }
    if interval != 0 {
        urb.interval = if iso || requests.speed >= 3 {
            1 << (interval - 1).min(15)
        } else {
            i32::from(interval)
        };
    }
    requests.tx.try_send(urb).is_ok()
}

async fn serve(mut socket: UnixStream, mut requests: mpsc::Receiver<Urb>) -> io::Result<()> {
    socket.write_u8(1).await?;
    let (mut reader, mut writer) = socket.split();
    let pending = RefCell::new(HashMap::<u32, Pending>::new());
    let send = async {
        while let Some(urb) = requests.recv().await {
            {
                let mut map = pending.borrow_mut();
                if map.len() >= 256 || map.insert(urb.seqnum, Pending::from(&urb)).is_some() {
                    return Err(io::Error::other("USB controller request limit exceeded"));
                }
            }
            write_urb(&mut writer, &urb).await?;
        }
        Ok(())
    };
    let receive = async {
        loop {
            let reply = read_reply(&mut reader, |seq| pending.borrow().get(&seq).cloned()).await?;
            let request = pending
                .borrow_mut()
                .remove(&reply.seqnum)
                .ok_or_else(|| io::Error::other("Unknown USB controller request"))?;
            let seqnum = if reply.command == RET_UNLINK {
                // Only a winning cancellation replaces the submit completion.
                let target = request.unlink_seqnum;
                if reply.status != -104 || pending.borrow_mut().remove(&target).is_none() {
                    continue;
                }
                target
            } else {
                reply.seqnum
            };
            let status = match reply.iso.first() {
                Some(packet) if reply.status == 0 => packet.status,
                _ => reply.status,
            };
            let bytes = if reply.data.is_empty() {
                std::ptr::null()
            } else {
                reply.data.as_ptr()
            };
            // read_reply checks the requested length, direction and ISO layout.
            // The controller copies IN bytes before this synchronous call returns.
            if !unsafe { usb_tunnel_complete(seqnum, status, bytes, reply.length) } {
                return Err(io::Error::other("USB controller rejected a transfer"));
            }
        }
    };
    tokio::select! {
        result = send => result,
        result = receive => result,
    }
}

fn denied(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::PermissionDenied, message)
}

fn development_probe() -> io::Result<()> {
    let status = Command::new("/usr/bin/csrutil")
        .env_clear()
        .arg("status")
        .output()?;
    if !status.status.success()
        || String::from_utf8_lossy(&status.stdout).trim()
            != "System Integrity Protection status: disabled."
    {
        return Err(denied(
            "Development probe requires an existing SIP-disabled test host",
        ));
    }
    Controller::open(0).map(drop)
}

pub(super) async fn run() -> io::Result<()> {
    if unsafe { getuid() != 0 || geteuid() != 0 } {
        return Err(denied("The USB controller helper requires the root broker"));
    }
    let args: Vec<_> = env::args().skip(1).collect();
    if args == ["--probe-development"] {
        return tokio::task::spawn_blocking(development_probe)
            .await
            .map_err(io::Error::other)?;
    }
    if !unsafe { usb_tunnel_entitled() } {
        return Err(denied("Missing USB host controller entitlement"));
    }
    if args == ["--probe"] {
        return Controller::open(0).map(drop);
    }
    let [action, devid, speed] = args.as_slice() else {
        return Err(denied("Expected an inherited USB controller socket"));
    };
    if action != "--attach" || !unsafe { usb_tunnel_root_peer() } {
        return Err(denied("Untrusted USB controller socket"));
    }
    let devid: u32 = devid.parse().map_err(io::Error::other)?;
    let speed: u32 = speed.parse().map_err(io::Error::other)?;
    if devid == 0 || !matches!(speed, 1..=3 | 5 | 6) {
        return Err(io::Error::other("Invalid USB device ID or speed"));
    }
    // fd 0 is the private full-duplex socketpair end installed by the broker.
    let socket = unsafe { StdStream::from_raw_fd(0) };
    socket.set_nonblocking(true)?;
    let socket = UnixStream::from_std(socket)?;
    let (tx, rx) = mpsc::channel(32);
    REQUESTS
        .set(Requests { devid, speed, tx })
        .map_err(|_| io::Error::other("USB controller already active"))?;
    let _controller = Controller::open(speed)?;
    match serve(socket, rx).await {
        Err(e)
            if matches!(
                e.kind(),
                io::ErrorKind::UnexpectedEof
                    | io::ErrorKind::BrokenPipe
                    | io::ErrorKind::ConnectionReset
            ) =>
        {
            Ok(())
        }
        result => result,
    }
}
