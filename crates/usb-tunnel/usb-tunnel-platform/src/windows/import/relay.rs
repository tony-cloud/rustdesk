//! IPC can disappear before the desktop proxy's final completions reach UDE.
//! Keep ownership here through the last local write.
use super::{invalid, winusb_interfaces};
use std::{
    collections::HashMap,
    io,
    sync::{mpsc, Mutex},
    time::Duration,
};
use tokio::{
    io::{duplex, split, AsyncReadExt, DuplexStream},
    sync::oneshot,
    task::unconstrained,
    time::{timeout_at, Instant},
};
use usb_tunnel_proto::{
    read_command, read_reply, write_urb, DescriptorSnapshot, Pending, TunnelStream, Urb,
    CMD_SUBMIT, CMD_UNLINK, DIR_IN, RET_UNLINK,
};

const WRITE_LIMIT: Duration = Duration::from_millis(100);
const LOOKUP_LIMIT: Duration = Duration::from_millis(25);
const MAX_PENDING: usize = 512;
const USBIP_HEADER_SIZE: usize = 48;
const UNLINK_PADDING_START: usize = 24;

#[derive(Default)]
pub(super) struct BulkIn {
    devid: u32,
    interfaces: [Option<u8>; 16],
}

impl BulkIn {
    pub(super) fn new(snapshot: &DescriptorSnapshot) -> io::Result<Self> {
        let mut bulk = Self {
            devid: snapshot.devid,
            ..Self::default()
        };
        // The relay does not track configuration or alternate selection.
        if snapshot.descriptors.iter().filter(|d| d.kind == 2).count() != 1 {
            return Ok(bulk);
        }
        let interfaces = snapshot.interfaces()?;
        let mut alternate = [false; 256];
        for interface in &interfaces {
            alternate[interface.number as usize] |= interface.alternate != 0;
        }
        let mut seen = [false; 16];
        for interface in interfaces {
            for ep in interface.endpoints {
                if ep.address & 0x80 != 0 {
                    let index = (ep.address & 15) as usize;
                    bulk.interfaces[index] = (!seen[index]
                        && ep.attributes & 3 == 2
                        && !alternate[interface.number as usize])
                        .then_some(interface.number);
                    seen[index] = true;
                }
            }
        }
        Ok(bulk)
    }

    fn interface(&self, request: &Pending) -> Option<u8> {
        if request.command == CMD_SUBMIT
            && request.devid == self.devid
            && request.direction == DIR_IN
            && request.length > 0
            && request.iso.is_empty()
        {
            self.interfaces[request.ep as usize]
        } else {
            None
        }
    }

    fn disconnect(&self, submit: &Pending, winusb: &[bool; 256]) -> Urb {
        // WinUSB retries ECONNRESET and can return an untouched buffer as a
        // successful read on detach. ESHUTDOWN terminates that read.
        let status = if self.interface(submit).is_some_and(|i| winusb[i as usize]) {
            -108
        } else {
            -104
        };
        submit.completion(status, Vec::new())
    }
}

pub(super) struct Drain {
    stop: oneshot::Sender<()>,
    done: mpsc::Receiver<io::Result<()>>,
}

impl Drain {
    pub fn finish(self) -> io::Result<()> {
        // The relay can already have completed after an IPC EOF.
        let _ = self.stop.send(());
        self.done
            .recv_timeout(Duration::from_millis(275))
            .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "UDE drain did not finish"))?
    }
}

pub(super) fn start(
    driver: impl TunnelStream,
    port: Option<u16>,
    bulk: BulkIn,
) -> (DuplexStream, Drain) {
    let (client, ipc) = duplex(128 * 1024);
    let (stop, cancelled) = oneshot::channel();
    let (tx, done) = mpsc::channel();
    tokio::spawn(async move {
        let result = relay(driver, ipc, cancelled, port, bulk).await;
        if let Err(e) = &result {
            log::trace!("UDE relay stopped: {e}");
        }
        let _ = tx.send(result);
    });
    (client, Drain { stop, done })
}

async fn relay(
    driver: impl TunnelStream,
    ipc: DuplexStream,
    mut cancelled: oneshot::Receiver<()>,
    port: Option<u16>,
    bulk: BulkIn,
) -> io::Result<()> {
    let (mut input, mut output) = split(driver);
    let (mut replies, mut requests) = split(ipc);
    let pending = Mutex::new(HashMap::new());
    let mut drain_deadline = None;
    let write_deadline = || Instant::now() + WRITE_LIMIT;
    let outcome = {
        let forward = async {
            loop {
                let mut header = [0; USBIP_HEADER_SIZE];
                input.read_exact(&mut header).await?;
                // UDE reuses the header and only writes through the unlink target.
                if header.starts_with(&CMD_UNLINK.to_be_bytes()) {
                    header[UNLINK_PADDING_START..].fill(0);
                }
                let command = read_command(&mut header.as_slice().chain(&mut input)).await?;
                {
                    let mut live = pending.lock().unwrap();
                    if live.contains_key(&command.seqnum) {
                        return Err(invalid("duplicate UDE request"));
                    }
                    live.insert(command.seqnum, Pending::from(&command));
                    if live.len() > MAX_PENDING {
                        return Err(invalid("too many outstanding UDE requests"));
                    }
                }
                write_urb(&mut requests, &command).await?;
            }
        };
        tokio::pin!(forward);
        loop {
            // A cooperative yield between the header and payload must not look
            // like an empty IPC queue at stop. Only one record bypasses the budget.
            let reply = read_reply(&mut replies, |seq| {
                pending.lock().unwrap().get(&seq).cloned()
            });
            let response = tokio::select! {
                biased;
                reply = unconstrained(reply) => {
                    match reply {
                        Ok(response) => response,
                        Err(e) => break Err(e),
                    }
                }
                _ = async {}, if drain_deadline.is_some() => break Ok(()),
                _ = &mut cancelled => break Ok(()),
                result = &mut forward => break result,
            };
            // Ready replies take priority over stop, but share the final drain's
            // budget so a slow driver cannot restart the timeout for each one.
            if drain_deadline.is_none()
                && !matches!(
                    cancelled.try_recv(),
                    Err(oneshot::error::TryRecvError::Empty)
                )
            {
                drain_deadline = Some(write_deadline());
            }
            // Never append another record to a partially written USB/IP reply.
            // If the driver itself stalls, proceed directly to bounded detach.
            let deadline = drain_deadline.unwrap_or_else(write_deadline);
            timeout_at(deadline, write_urb(&mut output, &response)).await??;
            let mut live = pending.lock().unwrap();
            if let Some(request) = live.remove(&response.seqnum) {
                if response.command == RET_UNLINK && matches!(response.status, -104 | -2) {
                    live.remove(&request.unlink_seqnum);
                }
            }
        }
    };
    let mut pending = pending.into_inner().unwrap();
    let deadline = drain_deadline.unwrap_or_else(write_deadline);
    timeout_at(deadline, async {
        // A successful unlink retires its target without a second completion.
        let unlinks: Vec<_> = pending
            .values()
            .filter(|p| p.command == CMD_UNLINK)
            .cloned()
            .collect();
        for unlink in unlinks {
            pending.remove(&unlink.seqnum);
            let target = unlink.unlink_seqnum;
            let status = if pending
                .get(&target)
                .is_some_and(|p| p.command == CMD_SUBMIT)
            {
                pending.remove(&target);
                -104
            } else {
                -2
            };
            write_urb(&mut output, &unlink.completion(status, Vec::new())).await?;
        }
        let mut winusb = [false; 256];
        let lookup_deadline = Instant::now() + LOOKUP_LIMIT;
        if let Some(port) = port.filter(|_| {
            lookup_deadline < deadline && pending.values().any(|p| bulk.interface(p).is_some())
        }) {
            let lookup = crate::blocking(move || winusb_interfaces(port));
            match timeout_at(lookup_deadline, lookup).await {
                Ok(Ok(drivers)) => winusb = drivers,
                Ok(Err(e)) => log::trace!("UDE driver lookup failed: {e}"),
                Err(_) => log::trace!("UDE driver lookup timed out"),
            }
        }
        for submit in pending.into_values() {
            write_urb(&mut output, &bulk.disconnect(&submit, &winusb)).await?;
        }
        Ok::<_, io::Error>(())
    })
    .await??;
    match outcome {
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
        other => other,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::{io::AsyncWriteExt, time::timeout};
    use usb_tunnel_proto::DIR_OUT;

    fn command(seqnum: u32, unlink_seqnum: u32) -> Urb {
        Urb {
            command: if unlink_seqnum == 0 {
                CMD_SUBMIT
            } else {
                CMD_UNLINK
            },
            seqnum,
            unlink_seqnum,
            devid: 0x10001,
            ep: if unlink_seqnum == 0 { 1 } else { 0 },
            direction: if unlink_seqnum == 0 { DIR_IN } else { DIR_OUT },
            length: if unlink_seqnum == 0 { 32 } else { 0 },
            ..Default::default()
        }
    }

    #[test]
    fn only_winusb_bulk_reads_report_shutdown_on_disconnect() {
        #[rustfmt::skip]
        let snapshot = crate::tests::snapshot(vec![
            9, 2, 62, 0, 2, 1, 0, 128, 1,
            9, 4, 0, 0, 2, 0xff, 0, 0, 0,
            7, 5, 0x82, 2, 64, 0, 0,
            7, 5, 0x84, 2, 64, 0, 0,
            9, 4, 1, 0, 3, 0xff, 0, 0, 0,
            7, 5, 0x81, 2, 64, 0, 0,
            7, 5, 0x83, 3, 16, 0, 1,
            7, 5, 0x84, 2, 64, 0, 0,
        ]);
        let bulk = BulkIn::new(&snapshot).unwrap();
        let mut winusb = [false; 256];
        winusb[1] = true;
        let mut read = Pending::from(&command(1, 0));
        read.devid = snapshot.devid;
        assert_eq!(
            bulk.disconnect(&read, &winusb),
            read.completion(-108, vec![])
        );
        for (ep, length) in [(2, 32), (3, 32), (4, 32), (1, 0)] {
            read.ep = ep;
            read.length = length;
            assert_eq!(
                bulk.disconnect(&read, &winusb),
                read.completion(-104, vec![])
            );
        }
    }

    #[tokio::test]
    async fn ipc_loss_drains_once_even_with_interleaved_unlinks() {
        let (mut kernel, driver) = duplex(1024);
        let (mut client, ipc) = duplex(1024);
        let (_stop, rx) = oneshot::channel();
        let task = tokio::spawn(relay(driver, ipc, rx, None, BulkIn::default()));
        let mut pending = HashMap::new();
        for request in [
            command(1, 0),
            command(2, 0),
            command(3, 1),
            command(4, 0),
            command(5, 2),
        ] {
            if request.seqnum == 3 {
                // Simulate a reused UDE header before the next independent submit.
                let mut bytes = Vec::new();
                write_urb(&mut bytes, &request).await.unwrap();
                bytes[UNLINK_PADDING_START..].fill(0xa5);
                kernel.write_all(&bytes).await.unwrap();
            } else {
                write_urb(&mut kernel, &request).await.unwrap();
            }
            let forwarded = read_command(&mut client).await.unwrap();
            assert_eq!(forwarded, request);
            pending.insert(forwarded.seqnum, Pending::from(&forwarded));
        }
        write_urb(&mut client, &pending[&2].completion(0, vec![42]))
            .await
            .unwrap();
        drop(client);
        timeout(Duration::from_secs(2), task)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        let mut seen = Vec::new();
        for _ in 0..4 {
            let reply = read_reply(&mut kernel, |s| pending.get(&s).cloned())
                .await
                .unwrap();
            seen.push((reply.seqnum, reply.status));
        }
        seen.sort_unstable();
        assert_eq!(seen, [(2, 0), (3, -104), (4, -104), (5, -2)]);
        assert!(kernel.read_u8().await.is_err());
    }

    #[tokio::test]
    async fn stop_preserves_queued_completions_without_forwarding_new_requests() {
        let (mut kernel, driver) = duplex(128 * 1024);
        let (mut client, ipc) = duplex(128 * 1024);
        let (stop, rx) = oneshot::channel();
        let task = tokio::spawn(relay(driver, ipc, rx, None, BulkIn::default()));
        let mut batch = Vec::new();
        for seq in 1..=MAX_PENDING as u32 {
            write_urb(&mut kernel, &command(seq, 0)).await.unwrap();
            let forwarded = read_command(&mut client).await.unwrap();
            let reply = forwarded.completion(0, seq.to_be_bytes().to_vec());
            write_urb(&mut batch, &reply).await.unwrap();
        }
        // Start with a fresh poll budget so the full batch, next request and
        // stop are all ready when the current-thread relay next runs.
        tokio::task::yield_now().await;
        client.write_all(&batch).await.unwrap();
        write_urb(&mut kernel, &command(MAX_PENDING as u32 + 1, 0))
            .await
            .unwrap();
        stop.send(()).unwrap();
        task.await.unwrap().unwrap();
        for seq in 1..=MAX_PENDING as u32 {
            let reply = read_reply(&mut kernel, |s| Some(Pending::from(&command(s, 0))))
                .await
                .unwrap();
            assert_eq!((reply.seqnum, reply.status), (seq, 0));
            assert_eq!(reply.data, seq.to_be_bytes());
        }
        assert!(client.read_u8().await.is_err());
        assert!(kernel.read_u8().await.is_err());
    }

    #[tokio::test]
    async fn blocked_driver_does_not_extend_detach_or_receive_a_duplicate() {
        let (mut kernel, driver) = duplex(16);
        let (mut client, ipc) = duplex(1024);
        let (stop, rx) = oneshot::channel();
        let task = tokio::spawn(relay(driver, ipc, rx, None, BulkIn::default()));
        write_urb(&mut kernel, &command(1, 0)).await.unwrap();
        let request = read_command(&mut client).await.unwrap();
        write_urb(&mut client, &request.completion(0, vec![42]))
            .await
            .unwrap();
        let mut first = [0; 8];
        kernel.read_exact(&mut first).await.unwrap();
        stop.send(()).unwrap();
        let error = timeout(Duration::from_secs(2), task)
            .await
            .unwrap()
            .unwrap()
            .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::TimedOut);
        let mut tail = Vec::new();
        kernel.read_to_end(&mut tail).await.unwrap();
        assert!(tail.len() <= 16);
    }
}
