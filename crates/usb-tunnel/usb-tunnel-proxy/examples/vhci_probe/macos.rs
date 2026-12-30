use super::{check_device, gate::Gate, invalid, DEVICE_ID, GENERATION, PID, VID};
use std::{io, path::Path, time::Duration};
use tokio::{
    io::duplex,
    net::UnixStream,
    sync::watch,
    time::{timeout, Instant},
};
use usb_tunnel_platform::{native_backend, Approval, Captured};
use usb_tunnel_policy::{classify, PolicyDecision};
use usb_tunnel_proto::{read_frame, write_frame, Body, BoxStream, DescriptorSnapshot, Frame};
use usb_tunnel_proxy::{run_exporter, PumpOptions};

async fn connect(socket: &str, uid: &str) -> io::Result<UnixStream> {
    let uid = uid
        .parse::<u32>()
        .ok()
        .filter(|&uid| uid != 0 && uid != u32::MAX)
        .ok_or_else(|| invalid("expected a non-root relay UID"))?;
    if !Path::new(socket).is_absolute() {
        return Err(invalid("expected an absolute relay socket path"));
    }
    let stream = timeout(Duration::from_secs(3), UnixStream::connect(socket)).await??;
    if stream.peer_cred()?.uid() != uid {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "unexpected relay user",
        ));
    }
    Ok(stream)
}

async fn exchange(
    mut relay: UnixStream,
    mut snapshot: DescriptorSnapshot,
    stream: Option<BoxStream>,
) -> io::Result<()> {
    let mode = if stream.is_some() {
        "physical"
    } else {
        "synthetic"
    };
    let mut gate = Gate::prepare(&mut snapshot, stream).await?;
    let frame = Frame {
        device_id: DEVICE_ID,
        generation: GENERATION,
        body: Body::Snapshot(snapshot.clone()),
    };
    timeout(Duration::from_secs(10), async {
        write_frame(&mut relay, &frame, false, false).await?;
        let (ack, _) = read_frame(&mut relay, false).await?;
        if ack.device_id != DEVICE_ID || ack.generation != GENERATION || ack.body != Body::Pong(0) {
            return Err(invalid("expected scoped USB attach acknowledgment"));
        }
        Ok(())
    })
    .await??;

    let options = PumpOptions {
        device_id: DEVICE_ID,
        generation: GENERATION,
        read_ahead_depth: 0,
        ..Default::default()
    };
    let (local, requests) = duplex(4096);
    let (_stop, rx) = watch::channel(false);
    let result = tokio::select! {
        // Only EOF on the relay side is expected at the end of the probe.
        result = gate.serve(requests) => result.map_err(io::Error::other),
        result = run_exporter(local, relay, snapshot, options, rx) => result,
    };
    eprintln!(
        "{mode} guest GET_CONFIGURATION completions={}, denied controls={}, denied writes={}",
        gate.reads, gate.denied_controls, gate.denied_writes
    );
    match result {
        Err(error) if error.kind() == io::ErrorKind::UnexpectedEof && gate.reads >= 2 => Ok(()),
        Err(error) => Err(error),
        Ok(()) => Err(invalid("USB exporter stopped early")),
    }
}

pub(super) async fn run(args: &[String]) -> io::Result<()> {
    let (link, port, vid, pid) = match args {
        [mode, socket, uid] if mode == "--synthetic" => {
            let relay = connect(socket, uid).await?;
            return timeout(
                Duration::from_secs(32),
                exchange(relay, super::synthetic(), None),
            )
            .await?;
        }
        [mode, port, vid, pid] if mode == "--inspect" => (None, port, vid, pid),
        [mode, socket, uid, port, vid, pid] if mode == "--export" => {
            (Some((socket, uid)), port, vid, pid)
        }
        _ => {
            return Err(invalid(
                "use --inspect PORT VID PID, --export SOCKET UID PORT VID PID or --synthetic SOCKET UID",
            ))
        }
    };
    if port.is_empty()
        || u16::from_str_radix(vid, 16) != Ok(VID)
        || u16::from_str_radix(pid, 16) != Ok(PID)
    {
        return Err(invalid(
            "specify the physical port and expected hexadecimal USB IDs",
        ));
    }
    let backend = native_backend();
    let mut devices = timeout(Duration::from_secs(5), backend.enumerate())
        .await??
        .into_iter()
        .filter(|d| d.port == *port);
    let device = devices
        .next()
        .ok_or_else(|| invalid("no device on selected port"))?;
    check_device(&device.facts)?;
    let mut approval = Approval::default();
    approval.context.rtt = Duration::from_millis(160);
    if devices.next().is_some()
        || classify(&device.facts, &approval.config, &approval.context) != PolicyDecision::Allow
    {
        return Err(invalid(
            "expected one policy-approved device on selected port",
        ));
    }
    eprintln!("Selected port and USB IDs match a policy-approved CDC-ACM adapter.");
    let Some((socket, uid)) = link else {
        return Ok(());
    };
    let relay = connect(socket, uid).await?;
    let Captured {
        snapshot,
        stream,
        lease,
    } = timeout(Duration::from_secs(5), backend.capture(&device, &approval)).await??;
    let result = timeout(
        Duration::from_secs(32),
        exchange(relay, snapshot, Some(stream)),
    )
    .await;
    let start = Instant::now();
    timeout(Duration::from_secs(2), lease.release()).await??;
    eprintln!("Physical lease released in {:?}", start.elapsed());
    result?
}
