use super::{invalid, validate_snapshot, DEVICE_ID, GENERATION};
use std::{
    io::{self, Write},
    time::Duration,
};
use tokio::{
    io::{duplex, split, AsyncReadExt, AsyncWriteExt, DuplexStream, ReadHalf, WriteHalf},
    sync::watch,
    time::{sleep, timeout, Instant},
};
use usb_tunnel_proto::{
    read_command, read_reply, write_urb, BoxStream, DescriptorSnapshot, Pending, Platform,
    TunnelStream, Urb, CMD_SUBMIT, DIR_IN,
};
use usb_tunnel_proxy::{run_exporter, run_importer, PumpOptions};

async fn relay(
    mut src: ReadHalf<DuplexStream>,
    mut dst: WriteHalf<DuplexStream>,
) -> io::Result<()> {
    let mut buf = [0; 4096];
    loop {
        let n = src.read(&mut buf).await?;
        if n == 0 {
            return Err(invalid("USB pump disconnected before the relay cut"));
        }
        sleep(Duration::from_millis(80)).await;
        dst.write_all(&buf[..n]).await?;
    }
}

async fn submit(stream: &mut impl TunnelStream, request: &Urb) -> io::Result<Urb> {
    write_urb(stream, request).await?;
    let reply = read_reply(stream, |seq| {
        (seq == request.seqnum).then(|| Pending::from(request))
    })
    .await?;
    if reply.status != 0 || reply.data.len() != 1 {
        return Err(io::Error::other(format!(
            "GET_CONFIGURATION returned status {} and {} bytes",
            reply.status, reply.length
        )));
    }
    Ok(reply)
}

async fn exercise(
    guest: &mut DuplexStream,
    gate: &mut DuplexStream,
    physical: &mut BoxStream,
    devid: u32,
    configuration: u8,
) -> io::Result<()> {
    let mut previous = None;
    for seqnum in 1..=2 {
        let request = Urb {
            command: CMD_SUBMIT,
            seqnum,
            devid,
            direction: DIR_IN,
            length: 1,
            setup: [0x80, 8, 0, 0, 0, 0, 1, 0],
            ..Default::default()
        };
        // Send only the locally constructed request, even if a pump changes.
        let forward = async {
            if read_command(gate).await? != request {
                return Err(invalid("unexpected Windows export request"));
            }
            let reply = submit(physical, &request).await?;
            write_urb(gate, &reply).await?;
            Ok(reply.data[0])
        };
        let start = Instant::now();
        let (actual, received) = tokio::try_join!(forward, submit(guest, &request))?;
        let elapsed = start.elapsed();
        if received.data != [actual]
            || (actual != 0 && actual != configuration)
            || previous.is_some_and(|value| value != actual)
        {
            return Err(invalid("inconsistent or unexpected USB configuration"));
        }
        previous = Some(actual);
        if elapsed < Duration::from_millis(150) {
            return Err(invalid("GET_CONFIGURATION took less than 150 ms"));
        }
        writeln!(
            io::stderr(),
            "Windows GET_CONFIGURATION {seqnum} returned {actual}{} in {} ms",
            if actual == 0 { " (unconfigured)" } else { "" },
            elapsed.as_millis()
        )?;
    }
    Ok(())
}

async fn exchange(snapshot: DescriptorSnapshot, mut physical: BoxStream) -> io::Result<()> {
    let configuration = validate_snapshot(&snapshot)?;
    let devid = snapshot.devid;
    let options = PumpOptions {
        device_id: DEVICE_ID,
        generation: GENERATION,
        exporter_platform: Some(Platform::Windows),
        streaming_endpoints: Some(vec![]),
        read_ahead_depth: 0,
        ..Default::default()
    };
    let (mut guest, import) = duplex(4096);
    let (mut gate, export) = duplex(4096);
    let (import_wan, left) = duplex(4096);
    let (export_wan, right) = duplex(4096);
    let (left_rx, left_tx) = split(left);
    let (right_rx, right_tx) = split(right);
    let (_stop, rx) = watch::channel(false);
    let importer = run_importer(
        import,
        import_wan,
        snapshot.clone(),
        options.clone(),
        rx.clone(),
    );
    let exporter = run_exporter(export, export_wan, snapshot, options, rx);
    tokio::pin!(importer, exporter);
    // Dropping both relay futures cuts the WAN while both local ports stay open.
    tokio::select! {
        result = &mut importer => return result.and(Err(invalid("importer stopped early"))),
        result = &mut exporter => return result.and(Err(invalid("exporter stopped early"))),
        result = relay(left_rx, right_tx) => return result,
        result = relay(right_rx, left_tx) => return result,
        result = exercise(&mut guest, &mut gate, &mut physical, devid, configuration) => result?,
    }
    let (imported, exported) = timeout(Duration::from_secs(2), async {
        tokio::join!(importer, exporter)
    })
    .await
    .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "USB pump shutdown"))?;
    for result in [imported, exported] {
        match result {
            Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => (),
            Err(e) => return Err(e),
            Ok(()) => return Err(invalid("expected EOF after cutting USB relay")),
        }
    }
    writeln!(io::stderr(), "Both USB pumps observed relay EOF")
}

#[cfg(windows)]
pub(super) async fn run(args: &[String]) -> io::Result<()> {
    use super::{check_device, PID, VID};
    use std::env;
    use usb_tunnel_platform::{Approval, Backend, Captured, WindowsBackend};
    use usb_tunnel_policy::{classify, PolicyDecision};

    if args != ["--inspect"] && args != ["--windows-export"] {
        return Err(invalid("use --inspect or --windows-export"));
    }
    let instance = env::var("USB_PROBE_INSTANCE")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| invalid("set USB_PROBE_INSTANCE to the approved PnP instance"))?;
    let location = env::var("USB_PROBE_LOCATION")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| invalid("set USB_PROBE_LOCATION to the approved location path"))?;
    let mut devices = timeout(Duration::from_secs(5), WindowsBackend.enumerate())
        .await
        .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "Windows USB enumeration"))??
        .into_iter()
        .filter(|d| (d.facts.vid, d.facts.pid) == (VID, PID));
    let device = devices
        .next()
        .ok_or_else(|| invalid("no inspectable 1a86:55d3 device"))?;
    if devices.next().is_some() {
        return Err(invalid("multiple 1a86:55d3 devices"));
    }
    if device.id != instance || device.port != location {
        return Err(invalid("approved PnP instance or location mismatch"));
    }
    check_device(&device.facts)?;
    let mut approval = Approval::default();
    approval.context.rtt = Duration::from_millis(160);
    if classify(&device.facts, &approval.config, &approval.context) != PolicyDecision::Allow {
        return Err(invalid("Windows USB export policy denied this device"));
    }
    writeln!(
        io::stderr(),
        "Matched one approved 1a86:55d3 CDC-ACM adapter"
    )?;
    if args == ["--inspect"] {
        return Ok(());
    }
    let Captured {
        snapshot,
        stream,
        lease,
    } = WindowsBackend.capture(&device, &approval).await?;
    let result = timeout(Duration::from_secs(8), exchange(snapshot, stream)).await;
    let start = Instant::now();
    lease.release().await?;
    writeln!(
        io::stderr(),
        "Windows physical lease released in {} ms",
        start.elapsed().as_millis()
    )?;
    result.map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "Windows USB exchange"))?
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn unconfigured_export_only_reads_configuration_twice() {
        let snapshot = crate::synthetic();
        let devid = snapshot.devid;
        let (physical, mut driver) = duplex(4096);
        let hardware = async {
            for seqnum in 1..=2 {
                let request = read_command(&mut driver).await.unwrap();
                assert_eq!(
                    request,
                    Urb {
                        command: CMD_SUBMIT,
                        seqnum,
                        devid,
                        direction: DIR_IN,
                        length: 1,
                        setup: [0x80, 8, 0, 0, 0, 0, 1, 0],
                        ..Default::default()
                    }
                );
                write_urb(&mut driver, &request.completion(0, vec![0]))
                    .await
                    .unwrap();
            }
            assert_eq!(driver.read(&mut [0]).await.unwrap(), 0);
        };
        let probe = exchange(snapshot, Box::new(physical));
        let (result, ()) = tokio::join!(timeout(Duration::from_secs(8), probe), hardware);
        result.unwrap().unwrap();
    }
}
