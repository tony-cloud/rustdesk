//! Receive-only CDC probe. Close all local consoles before capture.
//! `--baud` explicitly selects 8N1. The default preserves the current line coding.
//! No serial payload or DTR/RTS request is sent. A silent port cannot prove byte delivery.

use std::{env, io, time::Duration};
use tokio::{
    io::{duplex, DuplexStream},
    sync::watch,
    time::{timeout, Instant},
};
use usb_tunnel_platform::{native_backend, Approval, Captured};
use usb_tunnel_policy::{classify, PolicyDecision};
use usb_tunnel_proto::{
    read_reply, write_urb, DescriptorSnapshot, Pending, TunnelStream, Urb, CMD_SUBMIT, DIR_IN,
    DIR_OUT,
};
use usb_tunnel_proxy::{run_exporter, run_importer, PumpOptions};

fn invalid(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message)
}

#[derive(Clone, Copy)]
struct Settings {
    listen: Duration,
    baud: Option<u32>,
}

fn settings(options: &[String]) -> io::Result<Settings> {
    let mut seconds = None;
    let mut baud = None;
    for pair in options.chunks(2) {
        let [flag, value] = pair else {
            return Err(invalid("missing option value"));
        };
        let number = value
            .parse::<u32>()
            .map_err(|_| invalid("invalid numeric option"))?;
        match flag.as_str() {
            "--listen-seconds" if seconds.is_none() && (1..=60).contains(&number) => {
                seconds = Some(number);
            }
            "--baud" if baud.is_none() && (300..=4_000_000).contains(&number) => {
                baud = Some(number);
            }
            _ => {
                return Err(invalid(
                    "use --listen-seconds 1..60 and --baud 300..4000000 at most once each",
                ))
            }
        }
    }
    Ok(Settings {
        listen: seconds
            .map(|n| Duration::from_secs(n.into()))
            .unwrap_or(Duration::from_millis(750)),
        baud,
    })
}

async fn submit(driver: &mut impl TunnelStream, request: &Urb) -> io::Result<Urb> {
    write_urb(driver, request).await?;
    let reply = read_reply(driver, |seq| {
        (seq == request.seqnum).then(|| Pending::from(request))
    })
    .await?;
    if reply.status != 0 {
        return Err(io::Error::other(format!(
            "USB request failed with status {}",
            reply.status
        )));
    }
    Ok(reply)
}

async fn through_pumps(
    mut driver: DuplexStream,
    descriptor: &Urb,
    bytes: &[u8],
    mut bulk: Urb,
    listen: Duration,
) -> io::Result<()> {
    let start = Instant::now();
    if submit(&mut driver, descriptor).await?.data != bytes {
        return Err(invalid("cached USB descriptor mismatch"));
    }
    eprintln!("Cached GET_DESCRIPTOR matched in {:?}", start.elapsed());
    let mut completions = 0u64;
    let mut received = 0usize;
    let start = Instant::now();
    eprintln!("Listening for CDC Bulk IN for up to {listen:?}");
    let result = timeout(listen, async {
        loop {
            let reply = submit(&mut driver, &bulk).await?;
            completions += 1;
            received += reply.data.len();
            if received != 0 {
                return Ok(());
            }
            bulk.seqnum = bulk.seqnum.wrapping_add(1);
        }
    })
    .await;
    eprintln!(
        "Bulk IN received {received} bytes across {completions} completions in {:?}",
        start.elapsed()
    );
    result.map_err(|_| {
        io::Error::new(
            io::ErrorKind::TimedOut,
            "No serial bytes arrived within the observation window.",
        )
    })?
}

async fn probe(
    mut stream: impl TunnelStream,
    snapshot: DescriptorSnapshot,
    expected: (u16, u16),
    options: Settings,
) -> io::Result<()> {
    snapshot.validate()?;
    if snapshot.vid_pid()? != expected {
        return Err(invalid("captured a different device"));
    }
    let interfaces = snapshot.interfaces()?;
    let mut controls = interfaces
        .iter()
        .filter(|i| i.class == 2 && i.subclass == 2 && i.alternate == 0);
    let control = controls
        .next()
        .ok_or_else(|| invalid("missing CDC-ACM control interface"))?
        .number;
    if controls.next().is_some() {
        return Err(invalid("ambiguous CDC-ACM control interface"));
    }
    let mut endpoints = interfaces
        .iter()
        .filter(|iface| iface.class == 0x0a && iface.alternate == 0)
        .flat_map(|iface| &iface.endpoints)
        .filter(|ep| ep.address & 0x80 != 0 && ep.attributes & 3 == 2);
    let endpoint = endpoints
        .next()
        .filter(|ep| (1..=1024).contains(&ep.max_packet_size))
        .ok_or_else(|| invalid("missing CDC Bulk IN endpoint"))?;
    if endpoints.next().is_some() {
        return Err(invalid("ambiguous CDC Bulk IN endpoint"));
    }
    let descriptor = Urb {
        command: CMD_SUBMIT,
        seqnum: 1,
        devid: snapshot.devid,
        direction: DIR_IN,
        length: 18,
        setup: [0x80, 6, 0, 1, 0, 0, 18, 0],
        ..Urb::default()
    };
    let physical = submit(&mut stream, &descriptor).await?;
    if snapshot.get(1, 0, 0) != Some(&physical.data) {
        return Err(invalid("physical USB descriptor mismatch"));
    }
    eprintln!("Physical GET_DESCRIPTOR matched the validated snapshot");
    let configuration = submit(
        &mut stream,
        &Urb {
            seqnum: 3,
            length: 1,
            setup: [0x80, 8, 0, 0, 0, 0, 1, 0],
            ..descriptor.clone()
        },
    )
    .await?;
    let value = snapshot
        .get(2, 0, 0)
        .ok_or_else(|| invalid("missing CDC configuration"))?[5];
    if snapshot.get(2, 1, 0).is_some() || value == 0 {
        return Err(invalid("ambiguous CDC configuration"));
    }
    if configuration.data == [0] {
        // Capture can leave the adapter unconfigured. Select its only
        // configuration without sending line-state requests or serial bytes.
        submit(
            &mut stream,
            &Urb {
                seqnum: 4,
                direction: DIR_OUT,
                length: 0,
                setup: [0, 9, value, 0, 0, 0, 0, 0],
                ..descriptor.clone()
            },
        )
        .await?;
    } else if configuration.data != [value] {
        return Err(invalid("unexpected CDC configuration"));
    }
    if let Some(baud) = options.baud {
        let mut coding = baud.to_le_bytes().to_vec();
        coding.extend_from_slice(&[0, 0, 8]);
        submit(
            &mut stream,
            &Urb {
                seqnum: 5,
                direction: DIR_OUT,
                length: 7,
                setup: [0x21, 0x20, 0, 0, control, 0, 7, 0],
                data: coding,
                ..descriptor.clone()
            },
        )
        .await?;
        eprintln!("CDC line coding selected at {baud} baud, 8N1");
    }
    let bulk = Urb {
        seqnum: 6,
        ep: u32::from(endpoint.address & 15),
        length: u32::from(endpoint.max_packet_size),
        setup: [0; 8],
        ..descriptor.clone()
    };
    let listen = options.listen;
    let options = PumpOptions {
        read_ahead_depth: 0,
        ..Default::default()
    };
    let (driver, local) = duplex(4096);
    let (a, b) = duplex(4096);
    let (_stop, rx) = watch::channel(false);
    // Dropping both pumps closes the physical USB/IP stream on every exit.
    tokio::select! {
        result = run_importer(local, a, snapshot.clone(), options.clone(), rx.clone()) => {
            result?;
            Err(io::Error::other("import pump stopped early"))
        }
        result = run_exporter(stream, b, snapshot, options, rx) => {
            result?;
            Err(io::Error::other("export pump stopped early"))
        }
        result = through_pumps(driver, &descriptor, &physical.data, bulk, listen) => result,
    }
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> io::Result<()> {
    let args = env::args().skip(1).collect::<Vec<_>>();
    let [mode, port, vid, pid, options @ ..] = args.as_slice() else {
        return Err(invalid(
            "serial_probe --inspect|--capture PORT VID_HEX PID_HEX [--listen-seconds N] [--baud N]",
        ));
    };
    if !matches!(mode.as_str(), "--inspect" | "--capture") || port.is_empty() {
        return Err(invalid("choose --inspect or --capture and a physical port"));
    }
    if mode == "--inspect" && !options.is_empty() {
        return Err(invalid("only --capture accepts serial options"));
    }
    let options = settings(options)?;
    let hex = |s: &str| u16::from_str_radix(s, 16).map_err(|_| invalid("invalid USB ID"));
    let expected = (hex(vid)?, hex(pid)?);
    let backend = native_backend();
    let mut devices = backend
        .enumerate()
        .await?
        .into_iter()
        .filter(|d| d.port == *port);
    let device = devices
        .next()
        .ok_or_else(|| invalid("no device on the selected port"))?;
    let facts = &device.facts;
    if devices.next().is_some() || (facts.vid, facts.pid) != expected {
        return Err(invalid("unexpected or ambiguous physical device"));
    }
    let mut approval = Approval::default();
    approval.context.importer_macos = cfg!(target_os = "macos");
    if classify(facts, &approval.config, &approval.context) != PolicyDecision::Allow
        || !facts
            .interfaces
            .iter()
            .any(|i| i.class == 2 && i.subclass == 2)
        || !facts.interfaces.iter().any(|i| i.class == 0x0a)
        || facts
            .interfaces
            .iter()
            .any(|i| !matches!(i.class, 2 | 0x0a))
    {
        return Err(invalid("probe requires a policy-approved CDC-ACM device"));
    }
    eprintln!("Unique port and device IDs matched. CDC-ACM policy returned Allow.");
    if mode == "--inspect" {
        return Ok(());
    }
    let Captured {
        stream,
        snapshot,
        lease,
    } = backend
        .capture(&device, &approval)
        .await
        .map_err(|e| io::Error::new(e.kind(), format!("USB capture failed: {e}")))?;
    let result = timeout(
        options.listen + Duration::from_secs(2),
        probe(stream, snapshot, expected, options),
    )
    .await;
    let start = Instant::now();
    lease.release().await?;
    let elapsed = start.elapsed();
    eprintln!(
        "Capture lease released in {elapsed:?}. Verify native driver reappearance separately."
    );
    if elapsed > Duration::from_secs(2) {
        return Err(io::Error::new(
            io::ErrorKind::TimedOut,
            "USB release exceeded two seconds",
        ));
    }
    result?
}
