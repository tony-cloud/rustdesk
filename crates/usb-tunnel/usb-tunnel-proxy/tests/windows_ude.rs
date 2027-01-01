//! Run with --ignored and USB_TUNNEL_TEST_WINDOWS_UDE=1 in an idle Windows guest with usbip-win2.
#![cfg(target_os = "windows")]

use std::{
    collections::VecDeque,
    env, io,
    path::PathBuf,
    process::Stdio,
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use tokio::{
    io::{
        duplex, split, AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader, DuplexStream,
        ReadHalf, WriteHalf,
    },
    process::{Child, Command},
    sync::watch,
    time::{sleep, timeout, Instant},
};
use usb_tunnel_platform::{Backend, WindowsBackend};
use usb_tunnel_proto::{
    read_command, write_urb, Descriptor, DescriptorSnapshot, Urb, CMD_SUBMIT, CMD_UNLINK,
};
use usb_tunnel_proxy::{run_exporter, run_ude_importer, PumpOptions};

fn snapshot(serial: &str) -> DescriptorSnapshot {
    let mut string = vec![2 + 2 * serial.len() as u8, 3];
    string.extend(serial.encode_utf16().flat_map(u16::to_le_bytes));
    #[rustfmt::skip]
    let configuration = vec![
        9, 2, 67, 0, 2, 1, 0, 0x80, 50,
        9, 4, 0, 0, 1, 2, 2, 1, 0,
        5, 0x24, 0, 0x10, 1, // CDC header
        5, 0x24, 1, 0, 1, // Call management
        4, 0x24, 2, 2, // ACM
        5, 0x24, 6, 0, 1, // Union
        7, 5, 0x82, 3, 16, 0, 9,
        9, 4, 1, 0, 2, 0x0a, 0, 0, 0,
        7, 5, 0x01, 2, 0, 2, 0,
        7, 5, 0x81, 2, 0, 2, 0,
    ];
    let descriptor = |index, w_index, data: Vec<u8>| Descriptor {
        kind: data[1],
        index,
        w_index,
        data,
    };
    DescriptorSnapshot {
        devid: 0x00fe_007d,
        speed: 3,
        descriptors: vec![
            descriptor(
                0,
                0,
                vec![
                    18, 1, 0, 2, 2, 2, 0, 64, 255, 255, 253, 255, 0, 1, 0, 0, 1, 1,
                ],
            ),
            descriptor(0, 0, configuration),
            descriptor(0, 0, vec![4, 3, 9, 4]),
            descriptor(1, 0x409, string),
        ],
    }
}

async fn relay(
    mut src: ReadHalf<DuplexStream>,
    mut dst: WriteHalf<DuplexStream>,
) -> io::Result<()> {
    let mut buf = [0; 8192];
    loop {
        let n = src.read(&mut buf).await?;
        if n == 0 {
            return dst.shutdown().await;
        }
        sleep(Duration::from_millis(80)).await;
        dst.write_all(&buf[..n]).await?;
    }
}

fn control(request: &Urb, snapshot: &DescriptorSnapshot, coding: &mut [u8; 7]) -> Urb {
    let data: &[u8] = match request.setup {
        [0x80, 6, index, kind, lo, hi, ..] => {
            let lang = if kind == 3 && index == 1 {
                0x409
            } else {
                u16::from_le_bytes([lo, hi])
            };
            let Some(bytes) = snapshot.get(kind, index, lang) else {
                return request.completion(-32, vec![]);
            };
            bytes
        }
        [0x80..=0x82, 0, ..] => &[0, 0],
        [0x80, 8, ..] => &[1],
        [0x81, 10, ..] => &[0],
        [0x21, 0x20, .., 7, 0] => {
            coding.copy_from_slice(&request.data);
            &[]
        }
        [0xa1, 0x21, ..] => coding,
        [0x21, 0x22 | 0x23, ..]
        | [0, 5 | 9, ..]
        | [1, 11, ..]
        | [2, 1, ..]
        | [0x23, 3, 4, 0, ..] => &[],
        _ => return request.completion(-32, vec![]),
    };
    request.completion(0, data[..data.len().min(request.length as usize)].to_vec())
}

// Resolve the serial-specific PnP instance before opening its COM port. BeginRead
// bypasses SerialPort.ReadTimeout, so an unplug must produce an actual I/O error.
const EXERCISE: &str = r#"
$ErrorActionPreference = 'Stop'
$id = $env:USB_TUNNEL_TEST_INSTANCE
$filter = "DeviceID='" + $id.Replace('\', '\\') + "'"
function Find-Instance {
    Get-CimInstance Win32_PnPEntity -Filter $filter -OperationTimeoutSec 3 |
        Where-Object { $_.Present -and $_.DeviceID -eq $id }
}
$discovery = [Diagnostics.Stopwatch]::StartNew()
do {
    Start-Sleep -Milliseconds 100
    $device = Find-Instance
    if ($discovery.ElapsedMilliseconds -ge 15000) {
        if (!$device) { throw "Synthetic PnP instance $id did not appear" }
        throw "usbser did not start for $id (service $($device.Service), error $($device.ConfigManagerErrorCode))"
    }
} until ($device -and $device.Service -eq 'usbser' -and $device.ConfigManagerErrorCode -eq 0)
$key = "HKLM:\SYSTEM\CurrentControlSet\Enum\$id\Device Parameters"
$name = (Get-ItemProperty -LiteralPath $key -Name PortName).PortName
if ($name -notmatch '^COM[1-9][0-9]*$') { throw 'Invalid synthetic COM port' }
# usbser may report a started device before publishing the COM name.
while ([IO.Ports.SerialPort]::GetPortNames() -notcontains $name) {
    if ($discovery.ElapsedMilliseconds -ge 15000) {
        $device = Find-Instance
        throw "$name did not appear for $id (present $($device.Present), service $($device.Service), status $($device.Status), error $($device.ConfigManagerErrorCode))"
    }
    Start-Sleep -Milliseconds 100
}
$port = [IO.Ports.SerialPort]::new($name, 115200)
$port.ReadTimeout = 4000
$port.WriteTimeout = 4000
# Win32_SerialPort can omit usbser devices. Check every present Ports device.
$owners = @(Get-PnpDevice -PresentOnly -Class Ports | Where-Object {
    $params = "HKLM:\SYSTEM\CurrentControlSet\Enum\$($_.InstanceId)\Device Parameters"
    (Get-ItemProperty -LiteralPath $params -Name PortName).PortName -eq $name
})
if ($owners.Count -ne 1 -or $owners[0].InstanceId -ne $id -or $owners[0].Status -ne 'OK') {
    throw "Cannot verify a unique synthetic owner for $name"
}
$port.Open()
[byte[]]$bytes = 0..255
$echo = [byte[]]::new($bytes.Length)
$n = 0
$timer = [Diagnostics.Stopwatch]::StartNew()
$port.Write($bytes, 0, $bytes.Length)
while ($n -lt $echo.Length) {
    $n += $port.Read($echo, $n, $echo.Length - $n)
}
$timer.Stop()
if ([Convert]::ToBase64String($bytes) -cne [Convert]::ToBase64String($echo)) { throw 'Bad COM echo' }
[Console]::Error.WriteLine("$name echoed $n bytes in $($timer.ElapsedMilliseconds) ms")
if ($timer.ElapsedMilliseconds -lt 150) { throw 'COM echo arrived before the WAN round trip' }
$stream = $port.BaseStream
$read = $stream.BeginRead($echo, 0, 1, $null, $null)
if ($read.AsyncWaitHandle.WaitOne(50)) { throw 'COM read completed before WAN loss' }
[Console]::Out.WriteLine('pending')
[Console]::Out.Flush()
if ([Console]::In.ReadLine() -cne 'disconnect') { throw 'Missing WAN disconnect cue' }
if ($read.IsCompleted) { throw 'COM read completed before the disconnect cue' }
[Console]::Out.WriteLine('armed')
[Console]::Out.Flush()
if (!$read.AsyncWaitHandle.WaitOne(5000)) { throw 'COM read timed out after WAN loss' }
try {
    $count = $stream.EndRead($read)
    throw "Expected a COM read error, got $count bytes"
} catch {
    $cause = $_.Exception.GetBaseException()
    if ($cause -isnot [IO.IOException] -or ($cause.HResult -band 65535) -in 121,1460) { throw }
    [Console]::Error.WriteLine("Pending $name read failed with " + $cause.Message)
}
try { $port.Dispose() } catch [IO.IOException] {}
while (Find-Instance) { Start-Sleep -Milliseconds 50 }
"#;

async fn ports() -> io::Result<String> {
    let exe = PathBuf::from(env::var_os("ProgramFiles").unwrap()).join("USBip/usbip.exe");
    let result = timeout(
        Duration::from_secs(2),
        Command::new(exe).arg("port").kill_on_drop(true).output(),
    )
    .await??;
    if !result.status.success() {
        return Err(io::Error::other(format!(
            "usbip port failed: {}",
            result.status
        )));
    }
    Ok(String::from_utf8_lossy(&result.stdout).into_owned())
}

async fn exercise(
    device: &mut DuplexStream,
    snapshot: &DescriptorSnapshot,
    serial: &str,
) -> io::Result<Child> {
    let mut com = Command::new("powershell.exe")
        .args(["-NoProfile", "-NonInteractive", "-Command", EXERCISE])
        .env(
            "USB_TUNNEL_TEST_INSTANCE",
            format!(r"USB\VID_FFFF&PID_FFFD\{serial}"),
        )
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .kill_on_drop(true)
        .spawn()?;
    let mut output = BufReader::new(com.stdout.take().unwrap()).lines();
    let mut coding = [0, 0xc2, 1, 0, 0, 0, 8];
    let mut pending = VecDeque::<Urb>::new();
    let mut echo = VecDeque::<u8>::new();
    let mut written = 0;
    let mut reading = false;
    loop {
        let request = {
            let next = read_command(device);
            tokio::pin!(next);
            loop {
                if reading && pending.iter().any(|u| u.endpoint() == 0x81) {
                    if written != 256 || !echo.is_empty() || com.try_wait()?.is_some() {
                        return Err(io::Error::other(
                            "incomplete CDC echo or no pending COM read",
                        ));
                    }
                    eprintln!("256 bytes echoed through usbser, bulk IN pending");
                    com.stdin
                        .as_mut()
                        .unwrap()
                        .write_all(b"disconnect\n")
                        .await?;
                    let ack = timeout(Duration::from_secs(2), output.next_line()).await??;
                    if ack.as_deref() != Some("armed") {
                        return Err(io::Error::other("COM read ended before WAN loss"));
                    }
                    return Ok(com);
                }
                tokio::select! {
                    request = &mut next => break request?,
                    line = output.next_line() => {
                        if reading || line?.as_deref() != Some("pending") {
                            return Err(io::Error::other("COM probe failed before disconnect"));
                        }
                        reading = true;
                    }
                }
            }
        };
        match (request.command, request.endpoint()) {
            (CMD_UNLINK, _) => {
                let count = pending.len();
                pending.retain(|u| u.seqnum != request.unlink_seqnum);
                let status = if pending.len() < count { -104 } else { 0 };
                write_urb(device, &request.completion(status, vec![])).await?;
            }
            (CMD_SUBMIT, 0 | 0x80) => {
                write_urb(device, &control(&request, snapshot, &mut coding)).await?;
            }
            (CMD_SUBMIT, 1) => {
                written += request.data.len();
                echo.extend(&request.data);
                write_urb(device, &request.completion(0, vec![])).await?;
            }
            (CMD_SUBMIT, 0x81 | 0x82) if request.length > 0 => pending.push_back(request),
            _ => {
                return Err(io::Error::other(format!(
                    "unexpected USB request {request:?}"
                )))
            }
        };
        while !echo.is_empty() {
            let Some(i) = pending.iter().position(|u| u.endpoint() == 0x81) else {
                break;
            };
            let input = pending.remove(i).unwrap();
            let n = echo.len().min(input.length as usize);
            write_urb(device, &input.completion(0, echo.drain(..n).collect())).await?;
        }
    }
}

#[tokio::test]
#[ignore = "requires an idle Windows guest with usbip-win2 UDE installed"]
async fn ude_bulk_over_wan() -> io::Result<()> {
    assert_eq!(env::var("USB_TUNNEL_TEST_WINDOWS_UDE").as_deref(), Ok("1"));
    assert!(WindowsBackend::capabilities().await.1, "UDE unavailable");
    let baseline = ports().await?;
    assert!(!baseline.contains("Port ") && !baseline.contains("usbip://"));
    let serial = format!(
        "UDE{:X}",
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    );
    let snapshot = snapshot(&serial);
    let attached = WindowsBackend.attach(&snapshot).await?;
    let (mut device, stub) = duplex(8192);
    let (import_wan, left) = duplex(8192);
    let (export_wan, right) = duplex(8192);
    let (left_rx, left_tx) = split(left);
    let (right_rx, right_tx) = split(right);
    let wan = tokio::spawn(async move {
        tokio::try_join!(relay(left_rx, right_tx), relay(right_rx, left_tx))
    });
    let (_stop, rx) = watch::channel(false);
    let options = PumpOptions {
        read_ahead_depth: 0,
        ..Default::default()
    };
    let exporter = tokio::spawn(run_exporter(
        stub,
        export_wan,
        snapshot.clone(),
        options.clone(),
        rx.clone(),
    ));
    let importer = tokio::spawn(run_ude_importer(
        attached.stream,
        import_wan,
        snapshot.clone(),
        options,
        rx,
    ));
    let transfer = timeout(Duration::from_secs(30), async {
        let listing = ports().await?;
        if listing.matches("Port ").count() != 1 || !listing.contains("-> usbip://127.0.0.1:") {
            return Err(io::Error::other("expected one loopback UDE port"));
        }
        exercise(&mut device, &snapshot, &serial).await
    })
    .await;

    let start = Instant::now();
    wan.abort();
    let pumps = timeout(Duration::from_secs(2), async {
        tokio::join!(importer, exporter)
    })
    .await;
    attached.lease.release().await?;
    let mut com = transfer.map_err(io::Error::other)??;
    let (imported, exported) = pumps.map_err(io::Error::other)?;
    for result in [imported?, exported?] {
        assert_eq!(result.unwrap_err().kind(), io::ErrorKind::UnexpectedEof);
    }
    tokio::time::timeout_at(start + Duration::from_secs(5), async {
        if !com.wait().await?.success() {
            return Err(io::Error::other("COM disconnect or PnP removal failed"));
        }
        while ports().await? != baseline {
            sleep(Duration::from_millis(50)).await;
        }
        Ok::<_, io::Error>(())
    })
    .await??;
    eprintln!(
        "PnP and UDE port removed after WAN loss in {:?}",
        start.elapsed()
    );
    Ok(())
}
