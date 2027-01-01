//! Only the inherited control socket survives release. A fresh data socket
//! keeps a late USB/IP completion from becoming another attachment request.
use super::*;
use std::{
    io::{Read, Write},
    mem,
    os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd},
};
use tokio::io::{AsyncReadExt, AsyncWriteExt, Interest};
use usb_tunnel_proto::BoxStream;

const SETUP: Duration = Duration::from_secs(3);
const RELEASE: Duration = Duration::from_secs(2);
const RELEASE_REQUEST: u8 = 0;
const RELEASED: u8 = 1;

const FD_BYTES: u32 = mem::size_of::<RawFd>() as u32;
const RIGHTS_BYTES: usize = unsafe { libc::CMSG_SPACE(FD_BYTES) } as usize;
#[repr(align(8))]
struct Rights([u8; RIGHTS_BYTES]);

// A single byte carries exactly one supervisor-created socket. Only the
// unprivileged desktop receives rights. Linux closes any truncated excess.
fn transfer(control: &UnixStream, send: Option<&UnixStream>) -> io::Result<Option<OwnedFd>> {
    let mut marker = [1u8];
    let mut iov = libc::iovec {
        iov_base: marker.as_mut_ptr().cast(),
        iov_len: 1,
    };
    // SAFETY: Both buffers outlive the syscall. msg_control is cmsghdr-aligned,
    // with space for the entire header, one descriptor and its padding.
    unsafe {
        let mut rights = Rights([0; RIGHTS_BYTES]);
        let mut msg: libc::msghdr = mem::zeroed();
        msg.msg_iov = &mut iov;
        msg.msg_iovlen = 1;
        msg.msg_control = rights.0.as_mut_ptr().cast();
        msg.msg_controllen = rights.0.len() as _;
        let socket = control.as_raw_fd();
        let len = libc::CMSG_LEN(FD_BYTES) as usize;
        if let Some(data) = send {
            let header = libc::CMSG_FIRSTHDR(&msg);
            (*header).cmsg_level = libc::SOL_SOCKET;
            (*header).cmsg_type = libc::SCM_RIGHTS;
            (*header).cmsg_len = len as _;
            libc::CMSG_DATA(header)
                .cast::<RawFd>()
                .write(data.as_raw_fd());
            return match libc::sendmsg(socket, &msg, libc::MSG_NOSIGNAL) {
                1 => Ok(None),
                -1 => Err(io::Error::last_os_error()),
                _ => Err(denied()),
            };
        }
        // Exclude trailing padding, which could otherwise admit a second fd.
        msg.msg_controllen = len as _;
        let n = libc::recvmsg(socket, &mut msg, libc::MSG_CMSG_CLOEXEC);
        if n < 0 {
            return Err(io::Error::last_os_error());
        }
        let header = libc::CMSG_FIRSTHDR(&msg);
        if header.is_null()
            || (*header).cmsg_level != libc::SOL_SOCKET
            || (*header).cmsg_type != libc::SCM_RIGHTS
            || (*header).cmsg_len as usize != len
        {
            return Err(denied());
        }
        let fd = OwnedFd::from_raw_fd(libc::CMSG_DATA(header).cast::<RawFd>().read());
        if n != 1 || marker != [1] || msg.msg_flags & (libc::MSG_CTRUNC | libc::MSG_TRUNC) != 0 {
            return Err(denied());
        }
        Ok(Some(fd))
    }
}

pub(super) async fn receive(
    control: UnixStream,
    channel: Channel,
    generation: u32,
) -> io::Result<Attached> {
    let fd = timeout(
        SETUP,
        control.async_io(Interest::READABLE, || transfer(&control, None)),
    )
    .await??
    .ok_or_else(denied)?;
    let data = UnixStream::from_std(StdUnixStream::from(fd))?;
    let mut control = control.into_std()?;
    // Lease runs restoration on a dedicated thread, independent of the pump.
    let lease = Lease::new(move || {
        control.set_nonblocking(false)?;
        control.set_write_timeout(Some(RELEASE))?;
        control.set_read_timeout(Some(RELEASE))?;
        control.write_all(&[RELEASE_REQUEST])?;
        let mut ack = [0];
        control.read_exact(&mut ack)?;
        if ack != [RELEASED] {
            return Err(denied());
        }
        control.set_nonblocking(true)?;
        if let Some(next) = generation.checked_add(1) {
            *channel.lock().unwrap() = Some((control, next));
        }
        Ok(())
    });
    Ok(Attached {
        stream: Box::new(data),
        lease,
    })
}

async fn released(control: &mut UnixStream) -> io::Result<()> {
    if control.read_u8().await? != RELEASE_REQUEST {
        return Err(denied());
    }
    Ok(())
}

async fn forward(control: &mut UnixStream, driver: &mut BoxStream) -> io::Result<bool> {
    let (mut data, child) = UnixStream::pair()?;
    let send = control.async_io(Interest::WRITABLE, || transfer(control, Some(&child)));
    tokio::select! {
        biased;
        _ = idle_eof(control) => return Err(denied()),
        result = timeout(SETUP, send) => result??,
    };
    drop(child);
    let (mut from_child, mut to_child) = data.split();
    let (mut from_driver, mut to_driver) = tokio::io::split(driver);
    let requests = copy(&mut from_child, &mut to_driver);
    tokio::pin!(requests);
    // Closing the pump with unread URBs can reset its socket before the
    // release request arrives. Only the control channel confirms release.
    let closed = |result: io::Result<u64>| match result {
        Ok(_) => Ok(()),
        Err(error) if super::super::disconnected(&error) => Ok(()),
        Err(error) => Err(error),
    };
    tokio::select! {
        result = released(control) => {
            result?;
            // As in the broker, drain any local unlinks queued before release.
            if let Ok(result) = timeout(Duration::from_millis(100), requests).await {
                closed(result)?;
            }
            Ok(false)
        }
        result = &mut requests => closed(result).map(|_| true),
        result = copy(&mut from_driver, &mut to_child) => closed(result).map(|_| true),
    }
}

async fn generation(
    control: &mut UnixStream,
    child_exit: &mut oneshot::Receiver<()>,
    Attached {
        stream: mut driver,
        lease,
    }: Attached,
) -> io::Result<()> {
    let result = tokio::select! {
        biased;
        _ = &mut *child_exit => Err(denied()),
        result = forward(control, &mut driver) => result,
    };
    drop(driver);
    timeout(RELEASE, lease.release()).await??;
    let needs_release = result?;
    tokio::select! {
        biased;
        _ = child_exit => Err(denied()),
        result = timeout(SETUP, async {
            if needs_release {
                released(control).await?;
            }
            control.write_u8(RELEASED).await
        }) => result?,
    }
}

async fn idle_eof(stream: &UnixStream) -> io::Result<bool> {
    stream
        .async_io(Interest::READABLE, || {
            let mut byte = [0u8];
            // SAFETY: Peek without consuming the first byte of the next frame.
            match unsafe {
                libc::recv(
                    stream.as_raw_fd(),
                    byte.as_mut_ptr().cast(),
                    1,
                    libc::MSG_PEEK,
                )
            } {
                -1 => Err(io::Error::last_os_error()),
                n => Ok(n == 0),
            }
        })
        .await
}

pub(super) async fn serve(
    mut stream: UnixStream,
    selector: (u16, u16),
    mut child_exit: oneshot::Receiver<()>,
) -> io::Result<()> {
    let backend = native_backend();
    let mut expected = 1u32;
    loop {
        let first = expected == 1;
        // Allow the broker's full replacement setup budget after a release.
        let limit = Duration::from_secs(if first { 300 } else { 28 });
        let next = async {
            if !first && idle_eof(&stream).await? {
                return Ok(None);
            }
            request(&mut stream, selector, expected).await.map(Some)
        };
        let snapshot = tokio::select! {
            biased;
            _ = &mut child_exit => return if first { Err(denied()) } else { Ok(()) },
            result = timeout(limit, next) => result??,
        };
        let Some(snapshot) = snapshot else {
            return Ok(());
        };
        // Once sysfs attach has started, even cancellation must collect its lease.
        let attached = backend.attach(&snapshot).await?;
        generation(&mut stream, &mut child_exit, attached).await?;
        expected = expected.checked_add(1).ok_or_else(denied)?;
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::offer;
    use super::*;

    #[tokio::test]
    async fn each_replacement_needs_a_fresh_stream_and_confirmed_release() {
        let (child, mut owner) = UnixStream::pair().unwrap();
        let importer = backend(child.into_std().unwrap(), 1, 2, true).unwrap();
        let (_exit, mut exited) = oneshot::channel();
        let (mut device, snapshot) = offer();
        let mut next = Device {
            generation: 2,
            ..device.clone()
        };
        assert!(importer.check_replacement(&next).is_err());
        for expected in [1, 2] {
            let (driver, mut kernel) = tokio::io::duplex(32);
            let (restore, mut restored) = oneshot::channel();
            let supervisor = async {
                assert_eq!(
                    request(&mut owner, (1, 2), expected).await.unwrap(),
                    snapshot
                );
                let native = Attached {
                    stream: Box::new(driver),
                    lease: Lease::new(move || restore.send(()).map_err(|_| denied())),
                };
                generation(&mut owner, &mut exited, native).await.unwrap();
            };
            let client = async {
                let mut attached = importer.attach_approved(&snapshot, &device).await.unwrap();
                assert!(importer.check_replacement(&next).is_err());
                attached.stream.write_u32(expected).await.unwrap();
                assert_eq!(kernel.read_u32().await.unwrap(), expected);
                kernel.write_all(&[42, 43]).await.unwrap();
                assert_eq!(attached.stream.read_u8().await.unwrap(), 42);
                if expected == 1 {
                    drop(attached.stream); // Leave the last byte unread on reset.
                    attached.lease.release().await.unwrap();
                } else {
                    assert_eq!(attached.stream.read_u8().await.unwrap(), 43);
                    attached.lease.release().await.unwrap();
                    assert_eq!(attached.stream.read(&mut [0]).await.unwrap(), 0);
                }
                restored.try_recv().unwrap();
            };
            tokio::join!(supervisor, client);
            importer.check_replacement(&next).unwrap();
            next.pid = 3;
            assert!(importer.check_replacement(&next).is_err());
            next.pid = 2;
            device = next.clone();
            next.generation += 1;
        }
        drop(importer);
        assert!(idle_eof(&owner).await.unwrap());
    }
}
