# Bidirectional USB sharing

TcDesk can offer a USB device from either side of an authenticated desktop session. The exporter leases a physical port. The importer presents a virtual port to its operating system. The viewer opens the control connection and every device connection, including when the controlled computer exports the device. Both directions can operate concurrently.

The target is stable operation above 150 ms RTT, with local descriptor and buffered-read responses below 1 ms and native driver restoration within five seconds of link loss. These are hardware qualification goals. The simulations, build checks and driver prerequisites below do not establish those timings on a physical device.

## Quick start

Use Rust 1.81 or newer for the standalone workspace and USB-enabled application. The protocol package uses `lz4_flex` 0.11.6 or a compatible patched release. The application still declares Rust 1.75 with USB disabled. From the repository root, run the standalone suite first.

```sh
cargo test --manifest-path crates/usb-tunnel/Cargo.toml
```

With the application's native build dependencies installed, run the adapter and desktop integration tests separately.

```sh
cargo test --locked -p tcdesk_usb
cargo test --locked --lib --features usb-tunnel usb
```

Native Flutter builds need generated bridge files. On a fresh checkout, download `bridge-artifact` (default) or `bridge-artifact-flutter-3.44` (Flutter 3.44) from a trusted [Full Flutter CI](../.github/workflows/flutter-ci.yml) run for the same commit. Extract the archive at the repository root.

For Flutter 3.44, use a disposable checkout because the CI script edits sources, `pubspec.yaml` and `pubspec.lock` in place. Put GNU `sed` first on `PATH`. From the repository root, run `bash .github/patches/apply_flutter_3.44_source_patches.sh`, then `(cd flutter && flutter pub get --enforce-lockfile)`.

USB sharing is off by default. Build the Flutter desktop app and service for both computers using the [build script](../build.py).

```sh
python3 build.py --flutter --usb-tunnel
```

The flag requires `--flutter` on macOS 13+, Windows or a Linux deb or pacman build. On macOS it sets the deployment target to 13.0 for both Cargo and Flutter's Xcode build. Add `--print-features` to inspect the Cargo feature list without building. `--skip-cargo` reuses the existing native artifacts and `--package <folder>` packages a staged Debian build. Both require artifacts already built with `usb-tunnel`. The optional `--rkmpp` combination requires a native Linux ARM64 build without either reuse flag.

With `--usb-tunnel`, the build checks the staged Windows DLL for the USB pipe name and the Arch Linux library for the USB socket path. On macOS, both the staged library and service must include the host architecture and contain the socket path in every architecture slice. These checks also run with `--skip-cargo`. If a marker is missing, rebuild without `--skip-cargo`.

On Ubuntu ARM64, run the same command with both flags. The native Debian build defaults to `DEB_ARCH=arm64` and rejects other values. It prefers `flutter-elinux` on `PATH` and falls back to `flutter` unless you request `--rkmpp`. When packaging files staged for a different architecture, set `DEB_ARCH` to match the files. For example, on x64 use `DEB_ARCH=arm64 python3 build.py --flutter --usb-tunnel --package ./stage-arm64` for an ARM64 bundle. The script does not verify the ELF architecture.

If this ARM64 bundle uses DRM, put exactly one regular ARM64 `libdrmtap.so.0.*` file in the root of `./stage-arm64` or set `DRMTAP_PREBUILT_DIR` to the absolute path of the directory containing it. Otherwise the script can build an x64 library on the host. Use a trusted, ABI-compatible library with EGL enabled and `-Dhelper=disabled`. If `DRMTAP_PREBUILT_DIR` is outside the pinned `third_party/libdrmtap` checkout, the script also requires `DRMTAP_ALLOW_UNPINNED=1`.

For Debian USB packages, stage `/usr/share/tcdesk/tcdesk` and `/usr/share/tcdesk/lib/librustdesk.so` as regular files with no symlinks in either path. With `--usb-tunnel`, `build.py` requires the USB socket marker (`/run/tcdesk-usb-v1.sock`) in the staged library. Since `07504583e`, it packages USB builds with root ownership and removes group and other write permissions from files and directories under `/usr` so the broker can verify the launcher.

Install the appropriate [native drivers and helpers](#native-deployment) and verify that the installed service recognizes the local console process. A portable binary alone cannot acquire a privileged lease.

1. Connect using an encrypted TCP desktop session with a verified host identity. Use Auto or TCP in the connection settings. Open **USB devices** in the viewer toolbar or the host connection manager.
2. On the computer with the physical device, check the peer and device in the local list. For an eligible composite device, you can change [debugger storage visibility](#debugger-storage) before sharing. For a Tier 4 device with no warnings, select **Share** once. The importer accepts automatically, even when its USB dialog is closed.
3. If the device has warnings, review them and confirm **Share**. On the receiving computer, review the offer and select **Decline** or confirm **Attach** in the warning dialog.
4. Wait for **Connected** before using the device. To stop sharing, finish any writes, safely eject mounted storage and select **Detach**. Select **Cancel** to stop a pending connection.

Opening **USB devices** preserves the last sharing or attachment error. If this computer can only receive devices, start sharing on the other computer and use **Clear** to dismiss any error here. If this computer can share devices, **Refresh** clears the error and rescans local devices. The dialog tells you if this computer can share but cannot receive devices. If USB setup fails after negotiation, the dialog shows the reason. Reconnect the remote desktop to try setup again.

If an action is unavailable, check the feature on both builds, the negotiated route, broker identity and driver support for the requested direction. Neither peer can override a blocked device.

### Headless Windows export to Linux

The [Windows viewer](../libs/tcdesk_usb/src/bin/tcdesk-usb-share/viewer.rs) selects and shares one device with the [Linux host](../src/usb_host_cli.rs) in one invocation. Both ends require `Allow`. No one needs to click **Share** or **Attach**. Use the desktop UI for warnings. Protected and blocked devices remain unavailable. The Linux supervisor checks descriptors assuming three seconds of RTT, so it rejects isochronous devices even on a fast LAN. Each run permits one login and one device. By default, restart both commands after a disconnect or re-enumeration.

Use trusted, isolated guests on a private LAN. Restrict the Linux TCP port to the Windows guest, disable writable host shares and pass through only the approved idle device. Close local applications using it. The Linux guest gets ordinary USB access, including writes and resets. Install the [patched Windows export service and signed drivers](#windows-10-and-11) and load `vhci-hcd` on Linux with a free virtual port. These commands use their own privileged lease owners instead of the installed desktop broker.

Build as an ordinary user from each repository root with the native dependencies installed. On Linux with system codec libraries, run

```sh
cargo build --locked -p rustdesk --features inline,usb-tunnel,linux-pkg-config --bin tcdesk-usb-host
```

On Windows, run

```powershell
cargo build --locked -p tcdesk_usb --features share-cli --bin tcdesk-usb-share
```

Stage the executables from `target/debug` in administrator-controlled directories. Start an isolated X11 display such as Xvfb with TCP disabled and a private Xauthority cookie readable by a dedicated non-root account. Use its numeric UID and GID, display number and absolute authority path below. The root supervisor owns VHCI and runs the desktop child without supplementary groups. The CLI disables desktop control permissions. Replace the example LAN address and four-digit hexadecimal VID and PID on both ends. Keep the flags in the order shown.

To allow automatic reattachment, append `--reconnect` to **both** commands, after the credentials file on Linux and after `--timeout 300` on Windows. With only the host opted in, Windows never retries. With only the viewer opted in, Windows may briefly recapture the device before Linux refuses the replacement.

```sh
sudo /usr/local/sbin/tcdesk-usb-host --listen 192.168.50.2:21118 --vid 1a86 --pid 55d3 \
  --uid 1001 --gid 1001 --display :99 --xauthority /run/usb-display/Xauthority \
  --credentials /run/tcdesk-usb-login
```

Wait for `host_ready` on stderr. The host creates a new root-only file (mode `0600`) and waits up to 120 seconds for the first connection. Transfer its three lines through a separate authenticated, confidential channel to a trusted elevated Windows launcher. Keep credentials and device paths out of logs, arguments and shell history. Have the launcher start this command with a private stdin pipe and read stdout concurrently.

```powershell
.\tcdesk-usb-share.exe --peer 192.168.50.2:21118 --vid 1a86 --pid 55d3 --timeout 300
```

Write five newline-terminated UTF-8 lines in order, flush and keep the pipe open. A terminal is rejected.

1. Host ID from the file.
2. Base64 host public key from the file, pinned on every TCP connection.
3. Temporary password from the file, exactly as written.
4. The physical device's **Device instance path** from Windows Device Manager.
5. Its first **Location paths** entry.

Exactly one enumerated device must match the VID/PID. The [Windows selector](../libs/tcdesk_usb/src/headless/windows.rs) ignores ASCII case in the device instance path and requires an exact location path. The viewer prints `desktop_ready` after login and the first encoded keyframe. Wait for `usb_active` before using the device. Video and USB traffic can run concurrently on separate encrypted connections. The viewer tracks changes in encoded frame bytes without decoding or rendering the desktop.

With `--reconnect`, a local driver error of `NotConnected` starts a ten-second watch on the same port. This can also happen if the Windows USB service socket closes while the device is still plugged in. Release time counts toward those ten seconds. The device must still be the sole VID/PID match, with the same Windows instance and exact location path. Both ends must again return `Allow` with no warnings. A bootloader with a different identity needs a new run. Without a unique serial number, Windows may give an identical unit on the same port the same instance path. Keep physical access to the port restricted.

Reattachment stays within the existing desktop session and does not extend the viewer timeout or recover a lost network connection. The viewer prints `usb_active` only once. Wait for the device to reappear on Linux before resuming I/O. In this mode the [Linux supervisor](../libs/tcdesk_usb/src/headless/lease.rs) keeps a private control channel to the child, uses a fresh data socket for each generation and acknowledges VHCI release before the next attachment. The network protocol is unchanged.

Finish I/O, then write `stop` plus a newline as line six and flush. Sending `stop` before `usb_active`, closing stdin early or exceeding the overall viewer timeout fails the run. The timeout in seconds includes initial input and login. The viewer reports `video_frames_during_usb` on stop. Check for `usb_stopped` on viewer stdout and `host_stopped` on host stderr. Require both exit codes to be zero because `usb_stopped` can also follow a failure. To abort on Linux, send SIGINT or SIGTERM to the supervisor. Verify VHCI release and Windows driver restoration even on failure. The supervisor removes the credentials file on exit. Remove any private copies and check for leftovers after an abrupt termination.

## Code and ownership

[The standalone workspace](../crates/usb-tunnel/Cargo.toml) uses Cargo resolver 2, edition 2021 and its own lock file. It is excluded from the application workspace. Its packages have no dependency on TcDesk configuration, Flutter, hbb_common, librustdesk or scrap.

| Package | Responsibilities | Local dependencies |
| --- | --- | --- |
| [usb-tunnel-proto](../crates/usb-tunnel/usb-tunnel-proto/src/lib.rs) | USB/IP operations and URBs, WAN framing, descriptors and stream interfaces | None |
| [usb-tunnel-policy](../crates/usb-tunnel/usb-tunnel-policy/src/lib.rs) | Local evidence, HID report parsing, classification and warnings | None |
| [usb-tunnel-platform](../crates/usb-tunnel/usb-tunnel-platform/src/lib.rs) | Enumeration, capture, virtual ports, arrival events and driver cleanup | Proto and policy |
| [usb-tunnel-proxy](../crates/usb-tunnel/usb-tunnel-proxy/src/session.rs) | Control session, device pumps, cache, cancellation, read-ahead, reattachment and watchdog | All three above |
| [tcdesk_usb](../libs/tcdesk_usb/src/lib.rs) | Desktop session lifetime, stream tickets, encrypted transport, broker IPC and UI requests | All four standalone packages and application dependencies |

The standalone API accepts the caller's Tokio runtime. `TunnelStream` covers `AsyncRead + AsyncWrite + Unpin + Send + 'static`. `StreamProvider::open` and `accept` return `BoxStream` for `Control` or `Data { device_id, generation }`. The embedding application supplies authenticated, confidential, ordered, full-duplex streams. `session::start` takes the control stream, provider, backend and `SessionConfig`. It returns the command handle, event receiver and task handle. The caller monitors the task result for shutdown failures.

`Backend::enumerate` returns local `DeviceInfo` records with an opaque ID, topology path, display label and policy facts. `capture` returns a USB/IP stream, `DescriptorSnapshot` and `Lease`. `attach_approved` takes a validated snapshot and approved offer and returns a stream and lease. The broker rejects unscoped `attach`. The native backend repeats local identity and policy checks before changing a binding. `Lease::release` and drop start the same one-time cleanup action. A cancelled waiter cannot cancel a restoration thread.

## Desktop authentication and transport

[The bootstrap protocol](../libs/base/protos/message.proto) adds `Features.usb_tunnel` at field 6 and `Message.usb_bootstrap` at field 37. Version 1 uses a separate message because earlier receivers can interpret an unknown login variant as a desktop login. A peer with no matching advertisement receives no USB request. The rendezvous protocol and normal login defaults are unchanged.

The desktop host checks access before advertising USB and again when the viewer requests setup. **Screen share** (`access-mode=view`) or an explicit USB denial blocks sharing in both directions. If an installed host cannot read its managed policy, it denies USB access. These checks do not continuously monitor host settings after setup. The [headless Linux host](#headless-windows-export-to-linux) uses its own single-device authorization instead.

The viewer skips USB setup when **View mode** (`view-only`) is enabled locally or enforced by policy. Turning it on during a session cancels pending and active USB sharing. To restore USB, reconnect the remote desktop with **View mode** off.

1. [The host](../src/server/connection/usb.rs) advertises version 1 after remote desktop authorization, with a nonempty viewer ID, an eligible connection and a responsive local broker. The viewer checks the version, display list and its own broker. At login each side allows 300 ms for an authenticated local broker Ping. This checks only broker presence. During [USB session setup](../libs/tcdesk_usb/src/session.rs), each side checks both driver capabilities and stops if neither export nor import is available. The capability checks and control stream setup share a 10-second deadline.
2. [The viewer](../src/client/usb.rs) sends one Request on the parent desktop. The host issues a Grant for the control stream, then one grant per approved device generation. [Each ticket](../libs/tcdesk_usb/src/tickets.rs) is 32 random bytes scoped to a waiting parent, peer ID and stream role. Device ID and generation are both zero for control. Odd IDs belong to viewer exports and even nonzero IDs to host exports. Claims expire after 10 seconds and are removed atomically on redemption. A grant alone cannot start a dial.
3. The viewer uses a fresh `Client::start` session. It checks the original host public key, LAN identity and relay restrictions. After the server's Hash it sends Redeem and waits for a matching Ready without the ticket. Only prelogin permission records and server delay probes may intervene. Invalid scope, expiry or rejection closes USB setup. This connection never joins desktop, file, input or forwarding services.
4. [The transport adapter](../libs/tcdesk_usb/src/transport.rs) requires encrypted concrete TCP with a connected peer address. It excludes KCP, WebSocket, WebRTC, QUIC, Transport v1 admission and wrappers that cannot expose a concrete TCP peer. TCP constructors request TCP_NODELAY before erasing the socket type. The adapter cannot query that setting later. Direct and relay connections must both pass the same checks.
5. The adapter splits the existing framed codec, retaining buffered login bytes, the original cipher for sends and a clone at the negotiated receive counter. Both halves run concurrently. It skips plaintext keepalives of at most one byte, decrypts each other record and caps ciphertext at 64 KiB plus the authentication tag. Each direction uses 64 KiB chunks and a bounded 256 KiB duplex stream. The handoff is terminal. `set_raw` would clear encryption. Video and USB data have separate TCP queues but share network capacity.

Closing or replacing the desktop session revokes its USB access, removes the `Parent` from the registry and cancels pending and active work. In desktop mode, a permission switch accepted by the host revokes active sharing. Loss of the connection-manager channel disables USB for that connection. Device actions carry a session identifier so a confirmation from an earlier login cannot authorize a reused device ID. Tickets and broker data tokens stay out of Flutter and saved configuration. After reconnecting, select **Share** again.

## Local service and device authorization

The installed service starts the [broker](../libs/tcdesk_usb/src/broker/service.rs) on its own thread. The broker owns native leases. The existing Unix `_service` SyncConfig allowlist stays unchanged.

| System | Local endpoint | Identity checks |
| --- | --- | --- |
| Ubuntu | `/run/tcdesk-usb-v1.sock` | Root service PID from systemd, socket credentials, installed executable and the active local logind seat |
| macOS | `/private/var/db/tcdesk/usb/tcdesk-usb-v1.sock` | Root service, audit token, installed executable, console user and local graphical login session |
| Windows | `\\.\pipe\TcDesk-USB-v1` | Local-only pipe, SYSTEM owner, TcDesk service PID, installed executable, active console and logon token |

Broker control messages use a big-endian u32 length and at most 512 KiB of JSON. Each [device authorization](../libs/tcdesk_usb/src/broker/service/approval.rs) uses an authenticated control channel. The broker verifies the local caller, checks the peer ID format, re-enumerates the selected export and reserves its port against other broker requests. It checks policy again before each capture. For same-port replacements on Linux, the broker reuses the inspected arrival record instead of enumerating all devices again. The Linux backend compares the full record with a fresh inspection of that port. A single-use token opens the driver data stream. The broker admits up to 128 concurrent connections.

Before the first approved Linux capture, the broker tries to [lock the exact export port](../libs/tcdesk_usb/src/broker/service/serial.rs) at `/run/tcdesk-usb-serial/<port>`. It holds the lock through forwarding and the same-port replacement window. Cancellation, setup failure or broker exit releases the lock. If a replacement data channel fails to connect, the existing lock can remain until the three-second setup deadline. If the lock is unavailable, capture proceeds without the serial delay.

During forwarding the client sends heartbeat byte 1 each second on the control channel. Byte 0 requests release. A three-second read timeout, EOF, logout or service stop ends forwarding independently of stalled driver I/O. The broker checks the caller's console session again before changing a driver and periodically during use. It closes the data stream and waits up to two seconds for native cleanup.

The [desktop widget](../flutter/lib/desktop/widgets/usb_sharing.dart) uses `session_usb_request` for a live viewer UUID and `cm_usb_request` for a verified [connection-manager channel](../src/ipc/usb_cm.rs). On Unix the host verifies the manager's executable and requires the current non-root user or, for a root host, the active console user. The manager checks its host peer. Linux permits a distinct root host PID because an unprivileged manager cannot inspect its executable. Windows reuses the file-transfer peer checks.

The [adapter](../libs/tcdesk_usb/src/session/ui.rs) returns JSON snapshots with local, offered, pending and active rows. The request limit is 1 KiB and the queue holds 16 commands. Refresh enumerates locally. TcDesk returns an empty catalogue to remote List requests and rejects unsolicited requests for devices. Only **Share** discloses an offer. Mobile, web and feature-off builds have no USB backend exposed through this UI.

The adapter checks the selected device, generation and warning mask. It sends valid first-generation offers with no warnings directly to the import broker for authorization. Offers with warnings wait for confirmation on the receiving computer. The adapter allows five seconds for each broker authorization. The importer still validates the actual descriptors before attaching the device.

## Safety decisions

The [classifier](../crates/usb-tunnel/usb-tunnel-policy/src/lib.rs) checks the whole device across configurations and alternate settings. Before capture, the native backend compares the current enumeration ID, port, VID/PID, device class fields and interface facts with the selection, then reruns policy. The [local broker's JSON](../libs/tcdesk_usb/src/broker/mod.rs) carries each interface's `identity` as `[configuration, number, alternate]`. A missing identity defaults to three zeros, meaning the configuration is unknown. The importer reads these fields from the USB descriptors, so the offer needs no interface identity fields.

1. `HardBlocked` covers hubs, virtual USB/IP devices, unknown ancestry, missing interfaces, incomplete network evidence, network adapters by default and unknown HID functions.
2. `ProtectedInput` covers boot keyboards and mice, top-level Generic Desktop Pointer, Mouse, Keyboard and Keypad applications (page 01, usages 01, 02, 06, 07) and all Digitizer applications (page 0d). A vendor-defined or FIDO application alone does not trigger input protection.
3. `AllowWithWarning` combines bits 1, 2 and 4 as applicable. The UI checks the selection and displayed warning mask. The core checks the current RTT and importer platform again at capture and attachment. Unknown bits or newly required warnings prevent attachment.
4. `Allow` means the classifier found no warnings. Vendor HID, serial adapters, debuggers and bootloader modes qualify by their evidence. Neither Apple VID 05ac nor built-in status alone blocks a device.

The classifier returns `Allow` for an eligible idle NIC with no other warnings. The standalone session adds bit 8 when `describe` builds the offer.

| Bit | Condition | User impact |
| --- | --- | --- |
| 1 | Standalone mass storage (class 08) | WAN throughput may be low. A disconnect during writes can corrupt the filesystem. |
| 2 | Bluetooth controller e0/01/01, internal or external | Locally paired Bluetooth keyboards and mice will disconnect. |
| 4 | Isochronous endpoint with either RTT above 25 ms or a macOS importer | Audio or video may stutter or stop. |
| 8 | Idle capture NIC identified by the exporter OS (standalone sessions only) | The exporter loses local access to the adapter. The viewer must approve this device. |

Any storage interface triggers bit 1 unless it has a class 02, 03 or ff companion on a **different interface number** at alternate setting zero in the **same known configuration**. An alternate of the storage interface cannot qualify. A class 08 device with no class 08 interface also triggers the warning.

The UI uses the control stream's measured RTT and the importer OS negotiated in Hello. RTT starts at three seconds until a measurement arrives. The broker also uses three seconds if the supplied RTT is zero. The importing proxy and broker independently derive required warnings from the snapshot and their local OS. They refuse an attachment if the offer omits a required warning. The broker checks the approved ID, generation, initial label and VID/PID, then matches each snapshot's VID/PID to its offer. A replacement must advance exactly one generation and may only retain or drop warning bits.

### Network adapters

TcDesk denies recognized network adapters on both sides. Export requires complete OS network evidence for every device. Any assigned IP address, route or interface carrying the session blocks capture, even when the OS has not identified the device as a NIC. Both sides check device and interface descriptors against these hexadecimal values.

| Match | Values |
| --- | --- |
| Class/subclass/protocol (`*` means any protocol) | `02/06/*`, `02/0d/*`, `02/0e/*`, `02/0c/07`, `02/02/ff`, `e0/01/03`, `ef/01/01`, `ef/04/01` |
| VID and PID alone | `0bda` with `8050`, `8053`, `8152`, `8153`, `8155` through `8157`, `815a` or `8176`. All pairs in the [Linux v6.12 ASIX product table](https://github.com/torvalds/linux/blob/v6.12/drivers/net/usb/asix_devices.c#L1338-L1498), including Apple `05ac:1402`, except `066b:20f9` because the driver flags possible vendor ID reuse. |
| VID and PID with `ff/ff/00` at device or interface level | `0b95:1790` or `0b95:178a` |
| VID and PID with an `ff/ff/00` interface | [AX88179](https://github.com/torvalds/linux/blob/v6.12/drivers/net/usb/ax88179_178a.c#L1776-L1824) pairs `04b4:3610`, `04e8:a100`, `050d:0128`, `0711:0179`, `07c9:000e` through `07c9:0010`, `0930:0a13`, `0df6:0072`, `17ef:304b`, `2001:4a00` |
| VID and PID with an `ff/ff/ff` interface | [Realtek](https://github.com/torvalds/linux/blob/v6.12/drivers/net/wireless/realtek/rtl8xxxu/core.c#L7644-L7655) `0bda` with `8178`, `817f`, `819a`, `8754` or `817c`. [Quectel](https://github.com/torvalds/linux/blob/v6.12/drivers/net/usb/qmi_wwan.c#L1015-L1021) `2c7c` with `0122`, `0125`, `0306`, `0512`, `0620`, `0800` or `0801`. |

The standalone exception applies only to generation 1. Use [`session::start_with_unrouted_capture_nic_support`](../crates/usb-tunnel/usb-tunnel-proxy/src/session.rs) on both ends only when local policy permits it and the authenticated parent connection has confirmed mutual support. The viewer is the dialer. The listener can run unattended.

Linux exporters must pass the verified local session socket's interface index to [`LinuxBackend::with_session_interface`](../crates/usb-tunnel/usb-tunnel-platform/src/linux.rs). The default backend marks network evidence incomplete for detected NICs, so capture stays blocked.

* When the viewer exports, approve the selected NIC by setting `Approval.config.allow_unrouted_capture_nic` on its `Command::Share`. The listener can send `Command::Accept` with default `PumpOptions`.
* When the listener exports, its local policy must enable the same export flag for the selected device. The viewer must confirm the `session::UNROUTED_CAPTURE_NIC` warning and set `PumpOptions.import_policy.allow_unrouted_capture_nic` on that offer's `Command::Accept`. Without it the viewer rejects the offer before opening a data stream or capturing the device.

The exporter must identify the NIC through the OS and recheck network activity before capture. A descriptor match alone cannot authorize capture. Bit 8 also covers vendor interfaces whose descriptors do not identify them as NICs. The importer must trust the exporter to check its OS network state. Other blocks and warnings still apply. The exception never carries over to an unflagged device or a replacement. TcDesk desktop, broker and CLI paths keep their default denial.

## Wire protocol

Local drivers use [USB/IP 1.1.1](https://docs.kernel.org/usb/usbip_protocol.html) over anonymous stream sockets or IPv4 loopback. The 8-byte operation prefix contains version 0x0111, operation and status. DEVLIST permits up to 256 devices. IMPORT uses a 32-byte bus ID. No listener on a LAN or WAN interface is required.

The 48-byte URB header contains command, sequence, device, direction, endpoint and 28 command-specific bytes. SUBMIT and UNLINK each have a distinct reply type. OUT submits and IN completions carry payload, followed by up to 1,024 ISO packet records of 16 bytes each. The USB setup packet keeps its little-endian fields. The local reply decoder restores omitted routing information from the pending request. WAN replies include those fields and are checked against that request's length and packet layout.

### WAN records

[Version 1](../crates/usb-tunnel/usb-tunnel-proto/src/frame.rs) uses a 28-byte big-endian header. Each reader owns a complete frame until delivery or stream closure.

| Offset | Width | Meaning |
| --- | --- | --- |
| 0 | 4 | ASCII `USBT` |
| 4 | 1 | Major version 1 |
| 5 | 1 | 1 Control, 2 Snapshot, 3 Urb, 4 Ping, 5 Pong, 6 Reset, 7 ReadAhead |
| 6 | 2 | Bit 0 selects an LZ4 block. Other bits must be zero. |
| 8 | 8 | Device ID |
| 16 | 4 | Generation |
| 20 | 4 | Wire body length |
| 24 | 4 | Decoded body length |

* Control uses zero device ID and generation. Its body starts with a nonzero u64 request ID and u8 operation tag. Request IDs increase strictly within each direction. Replies echo the request ID. Hello negotiates version, OS, export, import and LZ4. Other operations are List, Devices, Offer, Request, Accept, Reject, Detach, Ack and Error. The maximum is 64 KiB with up to 256 list entries and 1,024 bytes per UTF-8 text field.
* Hello version 1 does not negotiate bit 8. Older USB peers close the session on unknown warning bits in Devices or Offer. Use `session::start` whenever support is unknown. It omits flagged catalogue entries and reports a local failure for a capture NIC share. Standalone callers constructing a catalogue must mark idle NIC entries with bit 8. The session derives the offer bit from OS evidence on Share.
* A [standard Offer](../crates/usb-tunnel/usb-tunnel-proto/src/control.rs) uses operation tag 4. Only a change from the local storage default sends OfferWithSquelch (tag 11), which appends one byte to the device record (0 to show the volume, 1 to hide it). The receiver accepts this operation only for generation 1 with no warnings. Older USB prototypes that lack tag 11 can close the USB session on an unknown operation. Leave the default unchanged with those peers.
* Device records require nonzero ID and generation. A snapshot has u32 device number, u32 speed, u16 record count and up to 4,096 descriptors within 1 MiB. Each record contains kind and index bytes, u16 wIndex, u32 length and bytes. HID reports use the interface number as wIndex. Strings use the language ID.
* Urb carries one transfer. ReadAhead carries an IN endpoint byte, signed i32 status and packet or credit data. Either body is limited to 4 MiB. Negotiated LZ4 applies only to qualifying Bulk data over 128 bytes when the compressed body is smaller. Decoding must produce exactly the bounded declared size.
* Ping and Pong carry a u64 nonce on control or data streams. Reset has an empty body. A wrong generation, wrong scope, unsupported flag or malformed length terminates the affected stream.

## Attachment, recovery and WAN behavior

Both peers exchange Hello and Ack before the session becomes ready. Up to 64 requests may be pending, with at most 32 live devices and 4,096 distinct device IDs per session. Initial offers use generation 1 and expire after 60 seconds. Rejection, cancellation and detach release reservations.

Once the importer accepts, both peers establish the first dedicated data stream while the physical device still has its native driver. The exporter then captures the device and queues its snapshot before any heartbeat pings. The importer verifies the descriptors and warnings, attaches a virtual port and sends `Pong(0)` before reading any queued pings. The exporter requires this acknowledgment as the first reply before reporting the device active or forwarding USB transfers. Data heartbeat nonces start at 1.

### Local operations

* **EP0 cache.** The exporter gathers device and configuration descriptors, BOS, HID reports and common strings as available. The importer answers matching standard IN GET_DESCRIPTOR requests locally, truncating to the requested length. Misses and reads after cache invalidation go to the exporter. For successful standard device, configuration and HID report descriptor reads, the [importer](../crates/usb-tunnel/usb-tunnel-proxy/src/edge.rs) checks the reply against the approved snapshot truncated to the requested length. An unapproved descriptor or byte mismatch ends the generation before the reply reaches the virtual driver.

  After the device strings, Linux and macOS exporters try at most one additional HID `iInterface` index in the first advertised language. For example, [DAPLink `0d28:0204`](https://github.com/STMicroelectronics/OpenOCD/blob/openocd-cubeide-r7/doc/usb_adapters/cmsis_dap/0d28_0204_nxp_daplink.txt#L59-L68) names its HID interface `CMSIS-DAP` at index 6. Linux uses a 150 ms usbfs timeout. macOS requires at least 250 ms left in the capture budget. Windows importers can use the cached name until SET_CONFIGURATION invalidates the cache. Windows exporters fetch HID interface names on demand because they cannot safely abandon an outstanding read on the same stream.
* **Cancellation.** Unlink U targets submit S. If S already completed, the importer returns `RET_SUBMIT(S)` once and `RET_UNLINK(U, 0)`. If cancellation wins, it returns only `RET_UNLINK(U, -104)` and removes the local waiter. The WAN mapping survives until completion or confirmed cancellation. Valid late serial and ADB Bulk IN bytes stay in submission order per endpoint. A later request consumes only what fits and leaves the remainder buffered. OUT transfers are never replayed.
* **Read-ahead.** In v1 the importer may subscribe only to pipes the exporter enables. The exporter closes that device stream on an unauthorized subscription without reading the pipe. The TcDesk UI uses matching defaults. Standalone callers should match any explicit FTDI endpoint selections on both sides. The exporter uses the smaller of the two positive depths (2 through 4, default 2). Depth 0 disables speculative reads while retaining ordered late reads. If the exporter sets 0, the importer must also set 0.

  With read-ahead enabled, a successful nonzero SET_CONFIGURATION or the first eligible IN request starts a subscription. The importer sends a status-zero ReadAhead with one depth byte. The exporter posts one maximum-size packet per read and tracks internal sequences separately. The sum of outstanding and uncredited packets cannot exceed 256 per endpoint. The importer returns one empty status-zero ReadAhead credit only after consuming a full packet, including a zero-length completion. An empty record in the opposite direction is a completion.
* **Limits.** The pumps bound ordinary pending requests to 256 and reserve up to 16 MiB for outstanding data. Under pressure the importer can return -EAGAIN. A malformed credit or exhausted link queue fails the stream instead of overwriting buffered bytes.

### Serial and ADB reads

The [endpoint selector](../crates/usb-tunnel/usb-tunnel-proxy/src/edge.rs) starts read-ahead automatically for CDC-ACM data and known serial bridges on stable interfaces. A stable interface has no alternate settings and the device has one configuration. ADB and multifunction FTDI devices (`0403:6010`, `0403:6011`, `0403:6014`) retain late data without automatic read-ahead. A standalone caller can explicitly select eligible FTDI pipes in `PumpOptions.streaming_endpoints`.

The importer also retains late bytes on the following Bulk IN endpoints when each address is unique and its interface is stable.

* `0x81` on the [ESP32-S3 USB Serial/JTAG controller](https://github.com/espressif/openocd-esp32/blob/master/doc/usb_adapters/esp_usb_jtag/303a_1001_esp_usb_jtag.txt#L38-L130) (`303a:1001`, interface class/subclass/protocol `0a/02/00` with ACM control) and [QEMU's FTDI serial adapter](https://github.com/qemu/qemu/blob/master/hw/usb/dev-serial.c#L118-L174) (`0403:fe72`, `ff/ff/ff`).
* `0x82` on `ff/01/02` interfaces for four IDs in the [Linux CH341 driver](https://github.com/torvalds/linux/blob/master/drivers/usb/serial/ch341.c#L80-L87) (`1a86:5523`, `4348:5523`, `9986:7523` and `2184:0057`). A device reporting `2184:0057` with a different layout does not qualify.

By default these pipes use ordinary v1 requests even on Windows, so older exporters need no new subscription. To enable read-ahead, select the endpoint explicitly on both peers.

For these direct pipes, a reset, purge or other [control affecting the pipe](#control-requests-and-resets) discards buffered bytes and leaves pending transfers with the physical driver. Until the importer receives the control reply, only the original waiter can consume a completion. After that reply, the importer again retains late bytes in submission order, including bytes from a transfer posted before the control.

Even with multiple configurations or alternate settings, the importer can retain late Bulk IN data for eligible serial and ADB endpoints. CDC data requires an ACM control interface in the same configuration. If an endpoint address recurs, every occurrence must qualify and have the same class, subclass, protocol and maximum packet size. Reused addresses never use read-ahead or compression.

For Windows exports, cancelling a buffered Bulk IN read removes the local waiter and leaves the physical read pending, including on the direct serial pipes above. On unlink, [usbipd-win](https://github.com/dorssel/usbipd-win/blob/aa3db8b82c4cb5071fd31bc54211606c70886912/Usbipd/AttachedClient.cs#L85-L150) can abort the whole pipe and suppress the target's reply even if it contains data.

For Linux exports, the importer also leaves physical reads pending on recognized serial and ADB pipes. Linux usbip-host can return only the unlink reply and discard bytes already received by a partially filled transfer. Selecting a generic vendor pipe explicitly does not change its Linux cancellation behavior.

On either platform, a shorter retry on a retained read still waits for the original transfer to complete at its requested length or with a short packet. The importer returns what fits and buffers the rest. The same [control and reset rules](#control-requests-and-resets) apply.

Sessions get the exporter's platform from Hello. Direct callers of `run_importer` should set `PumpOptions.exporter_platform` to `Some(Platform::Linux)` or `Some(Platform::Windows)` for the corresponding exporter.

For FTDI VID `0403`, the exporter suppresses a repeated two-byte status report if it arrives less than one second after the last one it forwarded on that read-ahead pipe. Status changes, errors and payload pass immediately. When a short read splits a buffered packet, the [importer](../crates/usb-tunnel/usb-tunnel-proxy/src/import.rs) repeats that packet's two status bytes on each continuation. For example, a packet with status `AB` and payload `xyz` can return `ABx` then `AByz`. If the buffer cannot fit the header and at least one pending payload byte, the read returns -EOVERFLOW and keeps the bytes for a retry.

### Control requests and resets

When the [pumps](../crates/usb-tunnel/usb-tunnel-proxy/src/lib.rs) see one of these controls, the importer drops buffered bytes and cancels waiters on the affected Bulk IN pipes. The exporter queues unlinks for outstanding monitored reads before forwarding the control. Until it completes, new reads on affected pipes can return -EAGAIN. Other pipes can continue.

| Control | Affected reads |
| --- | --- |
| CLEAR_FEATURE(ENDPOINT_HALT) | The named IN endpoint. A stall stops read-ahead refills and returns any accompanying data once. |
| FTDI reset or RX purge | The selected channel's inputs. Channel 1 maps to interface 0. A TX-only purge leaves receive data intact. |
| SET_INTERFACE | Inputs of the selected interface in the current configuration. Before selection the pumps consider that interface across configurations. |
| SET_CONFIGURATION or Linux USB/IP port reset | All monitored inputs. Both controls also invalidate the descriptor cache and clear pending storage emulation. |

The [Linux USB/IP host](https://github.com/torvalds/linux/blob/master/drivers/usb/usbip/stub_rx.c#L46-L63) recognizes a port reset with setup bytes starting `23 03 04 00`. The pumps only see it if it reaches the USB/IP stream. [Linux VHCI](https://github.com/torvalds/linux/blob/master/drivers/usb/usbip/vhci_hcd.c#L576-L600) handles ordinary virtual root-hub resets locally. [usbip-win2 v.0.9.8.1](https://github.com/vadimgrn/usbip-win2/blob/v.0.9.8.1/drivers/ude/device.cpp#L492-L505) leaves its device reset callback disabled. On macOS a post-enumeration reset ends the generation. A WAN `Reset` frame also ends the generation. Neither a virtual reset nor a WAN frame guarantees an electrical reset.

### Debugger storage

`PumpOptions.squelch_composite_msc` defaults to automatic selection. Before one-click sharing, the exporting computer offers **Hide the debugger storage volume** for allowed devices with no warnings and a SCSI Bulk-Only storage interface (`08/06/50`). The box is checked for DAPLink `0d28:0204` and ST-Link `0483:374b`, `0483:374e` and `0483:374f`. Other eligible models show it unchecked under **Settings**. Changing the selection still allows automatic acceptance on the receiving computer.

When Bluetooth or isochronous warnings require confirmation, the receiving computer offers the same choice and defaults at **Attach**. A storage warning hides the option and disables storage hiding. Offers carry no interface layout, so the importer checks for a companion disk using the snapshot.

On automatic reattachment, the importer keeps the storage choice if both the VID and PID match. If either changes, the importer uses the new model's default. A storage warning always keeps the volume visible.

After attachment, the importer requires one configuration, a stable class 02, 03 or ff companion and exactly one stable SCSI Bulk-Only mass storage interface (`08/06/50`) with one unique Bulk IN and one unique Bulk OUT endpoint. Other layouts pass through. For a match, TEST UNIT READY and READ CAPACITY receive failed status wrappers. A following REQUEST SENSE for the same logical unit reports NOT READY / Medium Not Present (`02/3a/00`). Other commands, including writes, and other interfaces use the ordinary path. This option does not provide write protection.

### Timeouts and restoration

| Event | Behavior |
| --- | --- |
| Broker after authorization | The broker waits up to 75 seconds for the initial capture request and three seconds for a replacement capture request after arrival. It waits 15 seconds for the first import attach request and 28 seconds for each replacement request. Each import snapshot has a separate three-second receive deadline. |
| Initial connection | Both peers allow ten seconds to establish the first data stream. Capture has a separate three-second limit. |
| Physical disconnect | Only a physical `NotConnected` starts a ten-second watch on the same topology port, including release time. The importer releases the old port before waiting up to 13 seconds for a replacement offer. |
| Replacement | The exporter increments the generation, clears any explicit streaming endpoint list and rechecks policy. It captures within three seconds before reoffering. It then allows three seconds for acceptance. Both peers have a separate ten seconds to establish the new stream. The importer also clears explicit endpoint selection. A bootloader can change the label and VID/PID in desktop mode. The [headless commands](#headless-windows-export-to-linux) require the original VID/PID. |
| Every snapshot | The importer allows three seconds to receive the snapshot, another three seconds to validate it and attach the device, then up to three seconds to send `Pong(0)`. The exporter must send the snapshot and receive that acknowledgment within three seconds of the data stream and capture becoming ready. |
| Lost control or data stream | Each stream has a three-second watchdog. EOF and explicit cancellation start cleanup immediately. Losing control stops all device workers. Losing a data stream ends that generation. |
| Pending local transfers | The importer allows 250 ms for final local writes. It returns `-ECONNRESET` for submits and `-ENOENT` for unlinks, except that Windows UDE imports leave pending positive-length Bulk IN reads to the relay. |
| Shutdown | The session allows two seconds for restoration. The exporter allows two seconds for lease release. The importer reserves 600 ms for pump drain and 1.4 seconds for release. Overdue or failed restoration reports an error. Cleanup already running may outlive the waiter. |

The Hello exchange has its own three-second deadline. The [control watchdog](../crates/usb-tunnel/usb-tunnel-proxy/src/session.rs) starts once, when the handshake succeeds and the session reaches `Ready`, before either peer acquires a USB lease. Older peers still enforce their own startup timeout.

The exporter starts its [data watchdog](../crates/usb-tunnel/usb-tunnel-proxy/src/link.rs) when it queues the snapshot. The importer starts its watchdog after sending `Pong(0)`. This acknowledgment does not extend the exporter's deadline. Each peer must receive its first heartbeat pong within three seconds of starting its watchdog. After that, the deadline is three seconds from the original send time of the last acknowledged ping. This counts time in flight against detection and leaves a separate two seconds for restoration. Pings go out one second apart, so the next ping has roughly two seconds to make the round trip. A sudden RTT spike above that can end the session. The local broker uses its own heartbeat byte and read timeout.

On physical disconnect, the exporter gives ready driver replies priority over a failed read refill. It allows up to 250 ms to finish the current WAN frame, send queued replies in FIFO order and shut down the writer. The [encrypted adapter](../libs/tcdesk_usb/src/transport.rs) acknowledges shutdown locally only after its outbound sink closes. This does not confirm peer receipt. A stalled drain can lose final replies and still returns `NotConnected`. Explicit cancellation can interrupt the drain.

If an importer write fails while returning read-ahead credit, the [link](../crates/usb-tunnel/usb-tunnel-proxy/src/link.rs) keeps reading replies for up to 250 ms. It preserves the write error without retrying. Neither drain changes the wire format or watchdog deadlines.

The ten-second replacement window includes the initial port check and any retries. All three platforms recheck the same port while the OS publishes missing HID collections or network evidence. Linux listens for netlink uevents and retries the sysfs path after 100 ms without an event. Windows uses Configuration Manager notifications and macOS uses IOKit. Both retry after 200 ms without a notification. A definitive denial returns immediately. Neither a delayed notification nor missing evidence extends the window.

The five-second goal depends on a running broker and responsive OS drivers. Losing the desktop process closes its IPC channel. On Linux, SIGTERM stops the service supervisor, signals broker shutdown and joins the broker thread. Abrupt broker death such as SIGKILL can interrupt cleanup. There is no persistent lease journal or automatic startup repair for abandoned bindings. Check native driver and port ownership before manual recovery.

## Native deployment

### Ubuntu on x86_64 and ARM64

Install the kernel's USB/IP modules and load them before starting the service. A generic Ubuntu kernel may need the following packages.

```sh
sudo apt install linux-tools-generic "linux-modules-extra-$(uname -r)"
sudo modprobe usbip-core
sudo modprobe usbip-host
sudo modprobe vhci-hcd
```

To load the modules at boot, list `usbip-core`, `usbip-host` and `vhci-hcd` on separate lines in `/etc/modules-load.d/tcdesk-usb.conf`.

The broker expects `tcdesk.service`, the installed `/usr/bin/tcdesk` executable, access to usbfs and writable sysfs controls. The [Linux backend](../crates/usb-tunnel/usb-tunnel-platform/src/linux.rs) reads descriptors, HID reports, USB interface network links, addresses and routes. It rejects virtual ancestry and already reserved devices. The physical port is the bus and hub chain, for example `1-2.3`.

After rechecking the device, policy and descriptor snapshot, [capture](../crates/usb-tunnel/usb-tunnel-platform/src/linux/host.rs) unbinds the generic USB driver, adds the host match, binds `usbip-host`, marks the match for removal and injects the socket-pair FD through `usbip_sockfd`. The backend keeps the socket private while it fetches optional descriptors through a fresh usbfs handle. It verifies the binding before and after those reads and validates the completed snapshot before returning the stream. If setup fails after unbinding, it attempts to restore the native driver. Automatic recapture cannot guarantee exclusive access during replug. A local application can open the native TTY before `usbip-host` takes over.

Only the USB-enabled Ubuntu `.deb` installs the [systemd drop-in](../res/usb-serial.conf) and [udev rule](../res/70-tcdesk-usb-serial.rules). Running TcDesk does not install them. When a `ttyUSB*` or `ttyACM*` device appears on the exporting computer, udev delays normal permissions only if the broker holds the lock for that exact port. The `/usr/bin/flock` wait lasts up to 250 ms, plus driver and scheduling overhead. This gives recapture time to finish before ordinary local opens without changing the device's ownership or final permissions.

Import writes a free speed-compatible port, FD, device number and speed to VHCI attach. Neither path launches usbip or usbipd. Release unbinds, reprobes and checks the original driver and kernel match. A stale `match_busid` entry can block recapture. A failing kernel unbind or retained match requires local inspection.

[Linux 6.12](https://github.com/torvalds/linux/blob/v6.12/drivers/usb/usbip/vhci_sysfs.c#L265-L278) accepts SuperSpeedPlus (6). Only if VHCI rejects 6 with `EINVAL`, as on [Linux 6.8](https://github.com/torvalds/linux/blob/v6.8/drivers/usb/usbip/vhci_sysfs.c#L265-L277), does import retry once at SuperSpeed (5) with the same port, socket and device ID. The wire protocol stays unchanged.

### Windows 10 and 11

Follow the [driver packaging guide](../crates/usb-tunnel/usb-tunnel-platform/src/windows/README.md). Export requires a dedicated [patched usbipd-win 5.3.0 service](../crates/usb-tunnel/usb-tunnel-platform/src/windows/usbipd-win-5.3.0.patch) with signed VBoxUSB and VBoxUSBMon drivers. It binds only to `127.0.0.1:3240`, omits the subnet firewall rule and issues a fresh connection GUID matched to a volatile registry entry. The stock wildcard service is rejected. This installation occupies the normal usbipd service slot and changes access for WSL and other clients.

During capture the service checks for broker EOF and service cancellation before restarting the device, installing the filter, attempting each claim and reporting success. When the device is missing, the service waits 100 ms between attempts and retries for up to ten seconds. Service cancellation interrupts the wait. A driver call already in progress can still delay cleanup. If the claim fails, the service closes its own monitor handle before replying. Lease deletion acknowledges a cleanup attempt. Check the native driver and port separately.

The backend follows the hub port chain and CfgMgr32 device tree, checks HID collections with `HidP_GetCaps` and correlates network devices with `GetAdaptersAddresses` and `GetIpForwardTable2`. Check the registry ACL and confirm the UDE port disappears on detach. If both services die, volatile binding keys may remain until reboot.

Import uses the architecture-matched signed [usbip-win2](https://github.com/vadimgrn/usbip-win2) UDE driver and protected `%ProgramFiles%\USBip\usbip.exe` in low-latency mode against an ephemeral loopback listener. Detach targets the returned port. Windows 10 x64 requires version 1903 or later. ARM64 import requires Windows 11. **Windows 10 ARM64 import is unsupported.** The Rust build does not install either driver package.

The [Windows import relay](../crates/usb-tunnel/usb-tunnel-platform/src/windows/import/relay.rs) permits 512 outstanding requests. The UDE driver can reuse a request buffer and leave stale bytes in `CMD_UNLINK` padding. Only the local Windows driver input ignores those bytes. The shared decoder and wire protocol still require zero padding.

The relay starts after the attach receipt or port recovery attempt. If setup fails before applications can issue reads, early enumeration requests may go unanswered. Cleanup still attempts detach if it can identify the port. Windows sessions call `run_ude_importer` when the backend returns `true` from `uses_ude_relay()`. Direct UDE callers must use the same entry point.

At shutdown the relay stops accepting requests and delivers complete queued replies. It resolves pending unlinks first, returning `-104` for a pending target and `-2` for a missing one. A cancelled target receives no second completion.

WinUSB can retry `-104` and then report an untouched buffer as a successful read on detach. For a pending positive-length Bulk IN read, the relay returns `-108` (`ESHUTDOWN`) with no data only if Windows confirms that WinUSB has started on the device or matching interface at the port named in the attach receipt. The snapshot must have one configuration, a unique IN endpoint address and no alternate settings on that interface. All other submits get `-104`, including CDC (`usbser`) and unknown or ambiguous bindings. The relay waits at most 25 ms for driver identification within the 100 ms drain budget. It falls back immediately to `-104` if the lookup fails, times out or cannot fit in the remaining budget.

A driver write already in progress has a 100 ms timeout. Once the relay observes stop, queued replies and cancellation responses share another 100 ms. A failed or timed-out write ends the relay immediately because another reply after a partial write would corrupt the stream. [Cleanup](../crates/usb-tunnel/usb-tunnel-platform/src/windows/import.rs) waits up to 275 ms for the relay, then attempts detach on the identified port even if draining failed. It keeps the socket open until detach finishes. It gives the detach process 900 ms before requesting termination.

### macOS 13+ on Intel and Apple Silicon

For a [fresh installation](usb-macos-package.md), verify the publisher and signatures of the installer package and app. Use a trusted installer package to deploy a clean, protected `/Applications/TcDesk.app` before enabling the root LaunchDaemon. Never promote a user-writable copy by changing its ownership in place. The [initial service installer](../src/platform/privileges_scripts/install.scpt) protects the plists and leaves app deployment to the installer.

The [broker](../libs/tcdesk_usb/src/broker/auth/macos.rs) verifies that the non-root local console user runs `Contents/MacOS/TcDesk` and that the root service runs `Contents/MacOS/service` or `Contents/MacOS/TcDesk` in that bundle. Verify that the executables and enclosing directories through the app bundle are root-owned, contain no symlinks along those paths and deny group and other writes. The socket's parent directories require the same protection. Recheck permissions after [updates](../src/platform/macos.rs).

The root LaunchDaemon registers IONotificationPort arrival monitoring before [IOUSBHost device capture](https://developer.apple.com/documentation/iousbhost/iousbhostobjectinitoptions/devicecapture). It uses locationID for topology, IORegistry DeviceUsagePairs for HID classification and IONetworkInterface, BSD interfaces, addresses and routes for network evidence. Normal `-destroy` resets the device and re-registers native drivers. DeviceSurrender skips both steps. Export is independent of controller signing and requires no kext or dext.

The exporter checks for cancellation after device inventory, just before starting capture. Cancellation cannot interrupt a capture already in progress.

Before forwarding a [control that clears reads](#control-requests-and-resets), the [macOS exporter](../crates/usb-tunnel/usb-tunnel-platform/src/macos/host.rs) asks IOUSBHost to abort pending IN transfers synchronously on the affected pipes. An FTDI RX purge targets only Bulk IN pipes on the selected interface. If the abort fails, the stream ends so an old read cannot consume new data. This path still needs verification on physical FTDI hardware.

For physical Bulk OUT, the [macOS exporter](../crates/usb-tunnel/usb-tunnel-platform/src/macos/host.m) honors `URB_ZERO_PACKET` (`0x0040`) when a nonempty payload is an exact multiple of the endpoint's maximum packet size. After a successful full write, it queues a zero-length packet before later writes on that pipe. The URB reports the terminator's status and the payload byte count. An unlink requests a hardware abort only if its target is the sole pending request on the pipe. A whole-pipe abort or teardown cancels deferred writes.

Import requires the separately packaged [USB host controller helper](../crates/usb-tunnel/usb-tunnel-platform/platform/macos/README.md) at `/Library/PrivilegedHelperTools/usb-tunnel-macos-import.app`. Its [entitlement template](../crates/usb-tunnel/usb-tunnel-platform/platform/macos/import.entitlements) requests `com.apple.developer.usb.host-controller-interface`. A valid signed grant, protected installation and successful controller probe are required. The broker passes a private duplex socket to one helper per import. A development probe on an already configured test host cannot enable production import. USB 3 nonzero bulk stream IDs are unsupported. Isochronous transfers use exporter timing.

The [macOS controller](../crates/usb-tunnel/usb-tunnel-platform/src/macos/controller.m) permits a virtual enumeration reset before device creation and I/O. A later in-place reset returns `NotPermitted`, disconnects the virtual port and ends the generation. Reattach to start a new session with the device. An electrical reset requires physical reattachment.

When a pause arrives during a Bulk IN read, the controller keeps the transfer mapped until the local importer resolves cancellation. It reports a completed read or `EndpointStopped` before acknowledging the pause. For endpoint creation and updates, it validates the descriptor against the command address. Apple's endpoint state machine reports address zero until creation completes.

## Verification and release gates

To build USB-enabled Windows, macOS and Linux Flutter clients, manually run [CI](../.github/workflows/ci.yml) with `usb_tunnel` enabled. The `usb-tunnel-desktop` job calls [flutter-build.yml](../.github/workflows/flutter-build.yml) with `upload-artifact: false`. The build flag defaults to off and stays off for artifact uploads. Hosted builds do not test physical device sharing.

The [Ubuntu 24.04 x86_64 workflow](../.github/workflows/ci.yml) specifies the standalone suite and USB-enabled root library tests filtered by `usb`. The root workspace suite covers the adapter. When artifact uploads are disabled, the [Windows x86_64 and macOS ARM64 test steps](../.github/workflows/flutter-build.yml) run the standalone suite, adapter library tests and USB-filtered root tests. The Linux job also checks the host binary with `cargo check --locked -p rustdesk --target=${{ matrix.job.target }} --features usb-tunnel --bin tcdesk-usb-host`. The Windows job checks the viewer with `cargo check --locked --release -p tcdesk_usb --features share-cli --bin tcdesk-usb-share`.

At `37480f414`, ten [USB CI jobs](https://github.com/tony-cloud/rustdesk/actions/runs/52871876931) passed, including Windows and Linux on both x64 and ARM64, and macOS on Intel. Neither the first attempt nor the [retry](https://github.com/tony-cloud/rustdesk/actions/runs/52871876931/attempts/2) obtained an Apple Silicon runner.

At `60c6969e6`, all 76 standalone tests passed on [Intel macOS in CI](https://github.com/tony-cloud/rustdesk/actions/runs/52999944200/job/164103349165) and locally on Apple Silicon. Both release builds of the import helper targeted macOS 13.0.

Local tests of the fixes used Apple's IOUSBHost endpoint state machine with an in-memory ring and interrupt sink. Endpoint creation succeeded. Successful reads of four and zero bytes and cancellation (`-104`, `EndpointStopped`) all allowed pause. A stall (`-32`, `StallError`) left the endpoint halted and pause returned `NotPermitted`.

A second harness paired the production importer, helper and controller with a simulated exporter and endpoint. It varied the order of read completion, pause and retry. All 40 runs across four orderings delivered `ABCDEFGH` exactly once in order. In the 20 cancellation runs, local pause acknowledgements took 70 to 331 µs while simulated WAN replies took 301 to 303 ms. Physical macOS import remains unverified.

At `4d896dcbd`, all 11 applicable jobs passed in [CI with `usb_tunnel=true`](https://github.com/tony-cloud/rustdesk/actions/runs/53068920592), including USB-enabled desktop builds for Windows, Linux and macOS on both x64 and ARM64. The run published no release and tested no physical devices.

### Local verification

In local runs before the push of `4d896dcbd`, all 77 standalone tests passed on macOS ARM64 with Rust 1.90.0. On Ubuntu 22.04.4 ARM64 in Parallels, 78 tests passed and three privileged tests were ignored.

The latest macOS ARM64 run includes three `vhci_probe` checks. The earlier Rust 1.81 and Rosetta runs include only the original two probe checks. Of the two Windows standalone runs, only x64 predates the test for a detach crossing acceptance of a replacement generation. The Debian x86_64 run included that test and the Linux change to wait for missing HID and network evidence.

| Environment | Local results |
| --- | --- |
| macOS ARM64 at `1760844b0` | The USB-enabled app built with ad hoc signing. 465 root, 22 clipboard, 73 standalone and 19 adapter tests passed. This run used no production USB host controller entitlement and did not verify physical device sharing. |
| Earlier macOS ARM64 runs | 68 standalone, 19 adapter and 11 Flutter widget tests passed. The USB-enabled root library passed 11 tests matching `usb`. Earlier runs covered the root library with and without Flutter. The Flutter build passed all five admission tests with USB enabled and all four with USB disabled. |
| macOS ARM64 minimum toolchain | With Rust and Cargo 1.81.0, `cargo test --locked --manifest-path crates/usb-tunnel/Cargo.toml` passed all 64 standalone tests, exited 0 and left the lockfile unchanged. |
| macOS ARM64 Rust release build | In a clean temporary workspace with Rust 1.90.0 and `MACOSX_DEPLOYMENT_TARGET=13.0`, `cargo build --locked --release --lib --bin service --features flutter,usb-tunnel` succeeded. The build linked IOUSBHost and emitted no USB warnings. |
| macOS x86_64 under Rosetta | 64 standalone tests passed. |
| Windows 11 ARM64 in Parallels | 70 native standalone tests passed, including FTDI and configuration cases. The ordinary run skipped one opt-in [signed UDE driver test](#reproduce-windows-ude-import-over-a-simulated-wan), which passed separately in all three final runs. In 20 runs on an earlier build, the in-memory relay delivered all 512 successful replies queued at stop and forwarded no new request. The in-memory relay checks used no signed driver. All 17 adapter tests passed in an isolated locked workspace whose dependency versions, sources and checksums matched the root lockfile. Before the non-isochronous IOCTL fix, all 1,561 selected managed tests passed, including lease GUID isolation and disconnect cleanup over real loopback connections with an isolated registry key. |
| Windows x64 under Windows 11 ARM64 emulation | 69 standalone tests passed without drivers, including FTDI and configuration cases. |
| [Patched usbipd-win 5.3.0](../crates/usb-tunnel/usb-tunnel-platform/src/windows/README.md#export) | With the earlier patch, locked NuGet restore with default settings, managed Release builds and local Native AOT publishing passed for x64 and ARM64 using .NET SDK 10.0.405 and Native AOT runtime 10.0.16. |
| Ubuntu ARM64 in Parallels | 50 standalone and 17 isolated adapter tests passed. The separate [kernel WAN test](#reproduce-the-linux-kernel-wan-test) used a synthetic endpoint. |
| Ubuntu 24.04.5 ARM64 under QEMU/HVF | With Rust 1.90.0 and locked offline dependencies, 67 standalone tests passed and three opt-in tests were skipped. The latest Linux runs passed 21 adapter tests and 14 root tests matching `usb`, including two CLI tests and two unrelated matches. Separate runs exercised the [service](#ubuntu-service-access-under-qemuhvf) and [kernel VHCI](#reproduce-the-linux-kernel-wan-test). |
| Debian x86_64 under QEMU 11.1.3 TCG | On kernel `6.12.117+deb13-amd64`, 67 ordinary tests and all three opt-in kernel tests passed with Rust 1.90.0 targeting `x86_64-unknown-linux-musl`. USB devices were synthetic. VHCI Bulk OUT took 181.93 ms and IN took 181.23 ms. A read with a 50 ms timeout cancelled after 60.88 ms and retries recovered both replies in order. Port release took 26.62 ms. The slowest native driver restoration took 1.017 seconds. After each kernel test, the native driver was back, `match_busid` was empty, VHCI ports were free and kernel taint was zero. The kernel logged `recv a header` (0 and -512), `lock for reset` and `vhci_device speed not set` during teardown. There was no kernel WARNING, oops or panic. |
| Debian ARM64 under QEMU/HVF | On kernel `6.12.107+deb13-arm64`, 67 ordinary tests and three opt-in tests passed, including [capture and recovery](#reproduce-linux-capture-and-recovery). A separate [two-session test](#linux-capture-to-vhci-over-a-simulated-wan) verified same-port reattachment. |
| ASIX filtering at `1d8109d6e` | The [network adapter list](#network-adapters) matched 37 exact ASIX pairs, including 34 additions, and excluded `066b:20f9`. On Debian ARM64 under QEMU (Linux 6.12.107), both import and export blocked driverless class `ff` devices `05ac:1402` and `0b95:772a` on `dummy_hcd`. The same checks allowed `05ac:1227` and `05ac:12a8`. |
| [WAN simulation](../crates/usb-tunnel/usb-tunnel-proxy/tests/wan.rs) | Paused Tokio time modeled 160 to 186 ms RTT, 17-byte fragments and blocked writes. The harness covers descriptor hits, both unlink outcomes, byte ordering, FTDI filtering, heartbeat and disconnect cleanup. A zero simulated delay shows that the response avoided a WAN round trip. Wall-clock latency needs separate measurement. |
| Simulated driver close | In-memory WAN tests check that final Bulk IN replies arrive once and in order at read-ahead depths 0, 2 and 4, and that a stalled writer still returns `NotConnected`. |
| Vendor HID through Linux VHCI | An emulated device exchanged three 8-byte reports each way through `hidraw`. The cached device descriptor took 282 µs. After SET_CONFIGURATION invalidated the cache, the HID report descriptor took 260 ms over the simulated WAN. Native `hidraw` returned in 273 ms. |
| Synthetic ISO transfers | A separate wire test added 160 ms each way and sent four packets in each direction. IN returned 377 bytes. The OUT buffer spanned 736 bytes including gaps, with 544 bytes successfully completed. Both directions preserved payload bytes and one packet error. |
| Bluetooth and ISO warnings | On macOS ARM64, the production broker and UI approval checks used a synthetic `e0/01/01` controller with two ISO endpoints. At 150 ms RTT, masks 0, 2 and 4 failed, as did mask 6 without confirmation. Confirmed mask 6 passed. A macOS importer required both warnings at every tested RTT. No physical Bluetooth controller was involved. |
| macOS Bulk OUT | Nine cases passed in a temporary Objective-C mock pipe harness covering ordering, byte counts, failure, abort and teardown. The [Rust test](../crates/usb-tunnel/usb-tunnel-platform/src/macos/host.rs) checks when a terminator is required. No physical device test verified the terminating zero-length packet. |
| [Session simulation](../crates/usb-tunnel/usb-tunnel-proxy/src/session/tests.rs) | In-memory peers exported concurrently and exchanged Bulk OUT payloads in both directions. Only the matching port reattached with a new PID and generation. Closing the session released both sides' leases. |
| Synthetic mode switches | Three in-memory tests at `bb635002f` covered iPhone to control-only DFU (`05ac:12a8` to `05ac:1227`), ESP32-S3 Serial/JTAG reset (unchanged `303a:1001`) and OEM ADB to Fastboot (`04e8:6860` to `18d1:4ee0`). After one acceptance, each session recaptured port `1-2.3` at USB address 8 instead of 7, ignoring a lookalike on `1-2.30`. Both peers reported the expected label and VID/PID in each generation. The importer received the matching descriptors and completed one transfer per generation (GETSTATUS for DFU, Bulk OUT otherwise). No physical devices or firmware flashing were involved. |
| [Encrypted loopback streams](../libs/tcdesk_usb/src/tickets/tests.rs) | 100 runs passed with three TCP sockets for control and opposite-direction exports. The test reordered grants, exchanged bytes both ways and checked replay rejection, revocation and cleanup. It used preset keys and in-process ticket redemption without a live desktop login. |
| [VHCI probe gate](../crates/usb-tunnel/usb-tunnel-proxy/examples/vhci_probe/gate.rs) | The [proxy manifest](../crates/usb-tunnel/usb-tunnel-proxy/Cargo.toml) includes three simulated driver checks in the ordinary standalone suite. Two cover allowed control reads and rejection of line control, data and malformed requests. The [Windows probe test](../crates/usb-tunnel/usb-tunnel-proxy/examples/vhci_probe/windows.rs) checks that only two configuration reads reach an unconfigured adapter. Physical probing remains opt-in. |
| [Windows ARM64 physical export](#reproduce-windows-physical-export) | The corrected service passed three focused managed tests and two control reads from the RK3506 adapter in one capture. The Windows x64 Rust probe cross-compiled. |
| macOS physical export | IOUSBHost captured the RK3506 serial adapter (`1a86:55d3`) at 1,500,000 baud, 8N1. The first two attempts timed out while idle. On the third, one byte passed through both local in-memory pumps before the intended output began. Its content was unverified. Lease release took about 65 ms and the native ACM driver returned. |

The unsigned macOS Flutter Release bundle built with Flutter 3.47.7 and Xcode 27.0 in a temporary checkout. This diagnostic build used the CI ARM64 patch, four dependency updates and a temporary C header matching the Rust exports because the generated host header was missing. The bundled dylib and service matched the hashes of their Rust release artifacts.

The executable references `wire_session_usb_request` and `wire_cm_usb_request` and resolves `@rpath/liblibrustdesk.dylib` through `@executable_path/../Frameworks`. The absolute checkout dependency seen in the debug build was absent. All three binaries and the app manifest target macOS 13.0. The check excluded standard CI code generation, signing, installation and launch.

Before the IOCTL fix, unsigned x64 and ARM64 usbipd Release MSIs built without warnings from the pinned source using .NET SDK 10.0.405 and WiX 6.0.2. Both packages configure `usbipd.exe server` to start automatically with a dependency on `VBoxUsbMon`. Neither contains a firewall table or firewall action. The service hashes matched the publish outputs for that earlier patch only. The driver files matched upstream.

On both architectures, SignTool `/pa /all` verified the embedded Oracle and Microsoft signatures on both SYS files. Standalone `/kp` checked only the primary Oracle signature and reported an untrusted root. SignTool rejected combining `/kp` with `/all` or `/ds`. On all four files, SignTool from SDK 10.0.26100.0 also rejected `/kp /ms` before evaluating signatures, both with and without a target OS. Kernel-policy catalog verification passed for the VBoxUSB SYS and INF. The catalog excludes VBoxUSBMon. Windows subsequently loaded the monitor under normal signature enforcement on ARM64. The x64 MSI and drivers have no runtime verification here.

Release MSI signing and qualification remain open. The RK3506 control-read probe used an in-process importer. It did not test serial payloads on the physical adapter, a real remote consumer or a full desktop session over a WAN.

### Silent loss on established USB streams

A temporary in-memory relay ran the production pumps with simulated USB leases. Unbind took either zero or 1.7 seconds. After 31 seconds of virtual idle time, the relay left the streams open and silently dropped traffic in one direction or both. Timings from cutoff used wall-clock time. These runs measured simulated cleanup without physical drivers.

At `e96b071b4`, 7 of 42 data cuts at 800 ms RTT took longer than five seconds to release the exporter. The slowest took 5.506 seconds. At `b137f41f8`, all 66 data cuts at 240 ms RTT, 42 data cuts at 800 ms RTT and 15 control-only cuts at 800 ms RTT met the five-second goal. Exporter release took at most 4.701 seconds. The pending read returned a single `-104` followed by EOF within 2.996 seconds. After each data cut the peers shared the device again over the same control stream.

One established session switched from 800 to 1,500 ms RTT and transferred data after 31 seconds of idle time. At both `e96b071b4` and `b137f41f8`, all ten cold starts per revision timed out at 1,500 ms RTT.

#### Two serial devices in one established Linux session

At `39bc44b02`, one production proxy session attached two `dummy_hcd` ACM gadgets through the Linux `usbip-host` and VHCI drivers. The Debian ARM64 guest ran kernel `6.12.117+deb13-arm64` under QEMU/HVF without a disk or network adapter. Relays added 80 ms each way. Control RTT ranged from 161.94 to 174.15 ms.

After `/proc` confirmed both serial reads were blocked, the relays dropped traffic while keeping the sockets open. The test ran each of seven cases once. The cuts affected the control stream alone or all streams together, in either direction separately or both at once. The remaining case cut both data streams in both directions while control traffic continued.

In every case both reads returned EOF, `cdc_acm` and the native TTYs returned for both devices, `match_busid` was empty and all VHCI ports were free. Cleanup took at most 2,954.78 ms from cutoff or 3,865.81 ms from the last delivery in any individual dropped direction. Each device exchanged 256 bytes each way through the tunnel before the cut and locally after recovery. The test used neither physical USB devices nor the GUI.

#### Simulated cold starts

Temporary tests ran the production proxy with Tokio's clock paused and simulated USB leases. At `ea47ee0cd`, all 20 starts at 1,500 ms RTT timed out before either peer acquired a lease. The peers sent Hello at 0 ms, reached `Ready` and sent Ping at 1,500 ms. Pong and Accept were due at 3,000 ms, exactly when the control watchdog expired.

At `fc739c006`, all 20 starts at 1,500 ms RTT succeeded. Both export directions worked at 800, 1,200, 1,450, 1,500, 1,550 and 1,800 ms RTT and with asymmetric one-way delays of 50 and 1,450 ms. A missing Ack timed out at three seconds without reaching `Ready` or acquiring a lease. The proxy rejected an incorrect Ack. When the first control Pong never arrived after `Ready` at 1.6 seconds, both leases were released at 4.6 seconds with zero simulated unbind delay.

In memory, pairing `fc739c006` with `ea47ee0cd` or `80fe78ebf` succeeded in all 16 combinations at 800 and 1,200 ms RTT. The older peer timed out in all 96 trials at the 1,500 ms boundary and all eight at 1,600 ms. No device attached in those trials, and the exporter released any capture it had acquired.

#### Installed Flutter desktops

[Run 53119901503](https://github.com/tony-cloud/rustdesk/actions/runs/53119901503) built the ARM64 package at `b137f41f8`. We tested that package on local Ubuntu 24.04.5 ARM64 desktop guests (kernel `6.8.0-155`, QEMU 11.1.3 with HVF). The installed clients shared an emulated FTDI adapter through the Linux USB drivers and an isolated relay. During a blocked 4,096-byte read, the test dropped traffic in both directions on the USB data connection alone. The sockets stayed established. Video and remote input continued to work. Sharing the adapter again from the GUI reused the same control connection.

Each transfer matched all 256 bytes in each direction. Times to EOF, VHCI release and native driver restoration include rule dispatch and polling every 10 ms.

| Added RTT (ms) | Idle (s) | Transfer before loss (ms) | EOF (ms) | All VHCI ports free (ms) | `ftdi_sio` restored (ms) | Transfer after sharing again (ms) |
| --- | --- | --- | --- | --- | --- | --- |
| 180 | 35.26 | 185.54 | 2660.6 | 2661.3 | 2747.2 | 184.25 |
| 800 | 35.37 | 801.81 | 1969.3 | 1979.9 | 2069.5 | 809.91 |

The added RTT rose to 800 ms while the previous share was active. The final share started at 800 ms. Logs showed stalls, unlink status `-104` and speed and flow-control errors. Both kernels remained untainted. These runs did not exercise physical hardware or a slow unbind.

#### Installed desktops at 1,500 ms RTT

[Package run 53131484791](https://github.com/tony-cloud/rustdesk/actions/runs/53131484791) built `fc739c006`. The installed Flutter clients ran in isolated Ubuntu ARM64 QEMU guests with Linux USB drivers, an emulated FTDI adapter and a relay. At 1,508.57 ms RTT, `b137f41f8` reported USB heartbeat loss while the desktop stayed connected. At 1,505.35 ms RTT, `fc739c006` started successfully. The TTY appeared about 20 seconds after clicking Share. All 256 bytes matched in each direction on the first transfer (1,507.73 ms), after 35.3 seconds idle (1,502.22 ms) and after sharing again (1,505.84 ms).

When the relay silently dropped only USB data traffic during a blocked read, the native driver returned after 716 ms, the reader saw EOF after 943 ms and VHCI was free after 953 ms. Detaching from the GUI took 271, 1,020 and 1,020 ms respectively for the same milestones.

At 1,505 ms RTT, FTDI data/parity and baud rate errors were consistent with the [one-second timeout in Linux 6.8](https://github.com/torvalds/linux/blob/v6.8/drivers/usb/serial/ftdi_sio.c#L1116-L1117). At 182.78 ms RTT, both opens succeeded without those errors. Both runs logged speed warnings, `-104` and a flow-control error on detach. The emulator could not confirm the settings on physical hardware.

### Frame sizes and FTDI reads over a simulated WAN

Temporary in-memory probes ran the proxy pumps on macOS ARM64 with Rust 1.90.0 at `bb635002f`. The probes used paused Tokio time and 17-byte fragments, without USB hardware or network transport.

The frame probe disabled read-ahead and added 80 ms each way. All 40 round trips preserved the payload. Each size below counts the data-bearing frame in bytes, including the 28-byte tunnel header. The opposite frame always took 76 bytes. Repeated data used `0x5a`. Pseudorandom data used the low byte of each xorshift32 step (13, 17, 5), starting from `0x12345678`.

| Transfer and payload | LZ4 off, either direction | LZ4 on, IN | LZ4 on, OUT |
| --- | ---: | ---: | ---: |
| Bulk, 128 bytes, either pattern | 204 | 204 | 204 |
| Bulk, 129 bytes, repeated | 205 | 69 | 64 |
| Bulk, 129 bytes, pseudorandom | 205 | 188 | 183 |
| Bulk, 64 KiB, repeated | 65,612 | 323 | 320 |
| Bulk, 64 KiB, pseudorandom | 65,612 | 65,612 | 65,612 |
| Control or interrupt, 512 bytes, either pattern | 588 | 588 | 588 |

LZ4 also covers the 48-byte USB/IP header. Its repeated fields can shrink a frame even with a short pseudorandom payload.

The FTDI probe used the [WAN harness](../crates/usb-tunnel/usb-tunnel-proxy/tests/wan.rs) with delays cycling through 80, 93, 84 and 89 ms each way. For synthetic `0403:6001` and `0403:6015`, it cancelled a 64-byte Bulk IN read 10 ms after the device completed it, while the reply was in flight. With default settings, the retry 250 ms later immediately returned all six bytes (`01 60 42 00 ff a5`). In a separate check, no duplicate idle status `01 60` reached the host during a 250 ms wait. The next packet `01 60 42` passed through.

At `bb635002f`, both checks for `0403:fe72` passed only with endpoint `0x81` explicitly selected on both pumps. With defaults, the retry timed out after 500 ms without new data and the duplicate status reached the host.

At `4d896dcbd`, the default pumps recovered late serial data without read-ahead. All 84 harness scenarios passed, including runs with older exporters (`80fe78ebf`, `bd0beb7de` and `417596a25`), an older importer (`417596a25`), CLEAR_HALT and the FTDI PURGE_RX cutoff.

In a networkless Debian ARM64 QEMU guest (Linux 6.12.117), a FunctionFS gadget emulated `0403:fe72` (`ff/ff/ff`) through `usbip-host`, VHCI and usbfs. With 120 ms delay each way and a 180 ms read timeout, the exporter returned 31 bytes before UNLINK. The retry recovered all 31 bytes in 2.8 ms end to end without another remote read. The next read returned a distinct payload. The native driver rebound and all virtual ports were free.

### ESP32-S3 reads over a simulated WAN

In an in-memory test at `c214206dd`, a simulated Windows exporter had two reads pending on `0x81` with 80 ms delay each way. At both 50 ms and 100 ms timeouts, suppressing the unlinked read's completion lost the first 16 bytes. With the fix, both 8-byte and 64-byte retries recovered all 64 bytes exactly once.

All 21 mixed-version cases passed with 85 ms delay each way and exporter pumps from `80fe78ebf`, `4d896dcbd` and `c214206dd`. They covered clearing a halt with a read pending, reversed completions, zero-length replies, repeated timeouts, STALL and shutdown. These tests used no physical Windows device.

A separate [Windows x64 and ARM64 run](https://github.com/tony-cloud/rustdesk/actions/runs/53208618243) connected the production Rust pumps over loopback to usbipd-win 5.3.0 (`aa3db8b82`). It used upstream `AttachedClient`, a patched `AttachedEndpoint` and synthetic `DeviceFile` completions. The run installed no signed driver and used neither USB hardware nor UDE.

With 80 ms of delay each way, cancellations targeted at 50 ms and 100 ms occurred at 63 to 65 ms and 106 to 115 ms, respectively. At `c214206dd`, UNLINK reached the physical-device path and the writer suppressed bytes 0 through 67, returning `-104`. At `0a0763b71`, cancellation stayed local and four reads delivered all 164 numbered bytes exactly once in chunks of 64, 4, 64 and 32 bytes.

### CH341 reads over a simulated WAN

With a simulated 160 ms round trip, all 32 in-memory cancellation cases recovered four bytes exactly once. The probes combined the four CH341 IDs above with Windows or unspecified exporter platforms and four exporter versions (`80fe78ebf`, `bd0beb7de`, `f7308260a` and `a617ff016`). Older importers also completed 16 ordinary reads against the `a617ff016` exporter. None of the 48 default cases sent ReadAhead. With endpoint `0x82` selected on both peers, all 48 cases preposted two reads.

In a macOS ARM64 debug build, 101 buffered reads per ID took 27.5 to 29.2 µs at the median and 35.2 to 36.8 µs at the 95th percentile across IDs. These probes used synthetic descriptors and data. They did not test a physical adapter.

A networkless Debian ARM64 QEMU guest (Linux `6.12.117+deb13-arm64`) ran the default proxy pumps with `vhci-hcd` and usbfs on the importer. The exporter simulated `1a86:5523` (`ff/01/02`, Bulk IN `0x82`) without a kernel exporter or physical hardware. With 120 ms delay each way, the initial read timed out after 180 ms on both builds.

At `f7308260a`, the retry lost the 12 pending bytes and returned the next payload after 263.43 ms, failing the test. At `a617ff016`, the retry recovered all 12 bytes unchanged in 0.438 ms without another device request. The next read returned a distinct payload after 256.00 ms. Detach freed the virtual port in 9.26 ms.

### HID interface names before configuration

All five in-memory v1 peer combinations passed. With the prefetched snapshot from `4863d8b8f`, importers at `80fe78ebf`, `560620b8e` and `4863d8b8f` returned exact and truncated names locally. In the two reverse cases, the older snapshots lacked the name, so the `4863d8b8f` importer forwarded the request to the device. Requests for another language or after SET_CONFIGURATION went to the exporter. A simulated macOS IOUSBHost device returned `CMSIS-DAP`. No physical adapter was tested.

A networkless Debian ARM64 QEMU guest (Linux 6.12.117) exported a vendor HID gadget on `dummy_hcd` through the Linux backend to VHCI with a simulated 220 ms round trip. The harness delayed driver binding to request the 28-byte name descriptor (index 4, first LANGID `0x0409`) before configuration. The debug baseline forwarded once and took 240 ms. Prefetch eliminated that round trip. Linux still forwarded its automatic name read after configuration.

The Rust 1.90 release build measured 100 warm reads per boot across four boots. The slowest cold usbfs ioctl took 1.679 ms, including 1.610 ms before the request reached the importer. Explicit reads after configuration took 228 to 236 ms.

| Warm read interval | Median | 95th percentile | Maximum |
| --- | ---: | ---: | ---: |
| Entire usbfs ioctl | 40.17 µs | 96 µs | 127.29 µs |
| Importer, complete request received through reply write | 2.44 µs | 4.17 µs | 23.75 µs |

### Debugger storage through Linux VHCI

At `bb635002f`, a diskless Debian ARM64 guest under QEMU/HVF (kernel `6.12.117+deb13-arm64`) used `dummy_hcd` to emulate DAPLink `0d28:0204` with a vendor loopback interface and a read-only 4 MiB disk. `LinuxBackend` connected `usbip-host` to VHCI through the proxy pumps with 80 ms of simulated delay each way.

* With automatic [debugger storage](#debugger-storage) selection (`None`), Linux enumerated a zero-sector disk. Opening it returned `ENOMEDIUM`. TEST UNIT READY, READ CAPACITY(10) and READ CAPACITY(16) returned CHECK CONDITION with sense `02/3a/00`. Of the SCSI commands captured by `usbmon`, only the two INQUIRY commands reached the gadget.
* With hiding disabled (`Some(false)`), all three probes succeeded. Both capacity replies reported 8,192 sectors of 512 bytes. Linux read the expected disk marker, and `usbmon` showed all three READ(10) commands reaching the gadget.

In both modes INQUIRY succeeded and vendor echoes matched at 31, 257 and 1,023 bytes. Native storage returned within 1.31 seconds of each detach and all 240 VHCI ports were free. The kernel logged offline reads during recapture and a `sendmsg` error (-32) at disconnect. The test used no physical debugger, desktop UI or relay. It did not exercise writes or explicit `Some(true)`. Hiding the volume is not access control.

At `c82daab53`, diskless Debian ARM64 6.12.117 (QEMU/HVF) emulated a composite gadget with `dummy_hcd` and configfs. The production proxy connected `usbip-host` to VHCI at 163 to 170 ms RTT. One explicit choice to hide the normally visible disk on `1d6b:0104` survived a same-ID replug (sense `02/3a/00`). Changing only the VID (`1209:0104`) or only the PID (`1d6b:0105`) exposed the read-only 512-sector disk. All 262,144 bytes matched in both cases. The companion interface echoed data in every generation. Each replacement became active within 1.41 seconds. Detach restored native drivers and freed all 240 VHCI ports.

### Standalone storage through Linux VHCI

At `8fe9522a3`, diskless Debian ARM64 6.12.117 (QEMU/HVF) connected a 256 KiB tmpfs disk through `dummy_hcd`, `usbip-host` and VHCI (168 to 173 ms RTT). Production sessions blocked sharing until the test harness accepted the storage warning. `usbmon` confirmed WRITE(10) transfers of 512, 4096, 65536 and 512 bytes and explicit SYNCHRONIZE CACHE(10). All bytes matched after flush, detach, reattach and final detach. Untouched sectors stayed zero. The two detaches restored native drivers and freed all 240 ports in 92 and 86 ms, respectively. One disconnect flush failed with `DID_NO_CONNECT` after the explicit flush succeeded. This tested neither hardware nor power loss.

### Physical ST-LINK through a deployed relay

The TcDesk CLI shared a physical ST-LINK/V2 (`0483:3748`) from Windows 11 ARM64 in Parallels to Ubuntu 24.04.5 ARM64 in a restricted QEMU guest. Temporary private socket bridges opened three independent TCP `RequestRelay` pairs on a deployed `hbbr` server. One carried the encrypted desktop session. The other two carried the ticket-authorized USB control and device streams. There was no direct fallback. The relay needed no server changes. This test bypassed `hbbs` discovery and the GUI. It queried the probe firmware version without debugging or flashing a target.

Windows initially reported Code 28 and no device class. The safety check blocked capture with `IncompleteNetwork`. Binding Microsoft's signed inbox WinUSB driver to that instance inside the Windows VM supplied the missing class information. With the [instance ID case fix](../libs/tcdesk_usb/src/headless/windows.rs), normal capture switched the device to signed VBoxUSB.

The second run returned the version and then failed a heartbeat after about six seconds. The cause remains unknown. The repeat stayed active for about 44 seconds and counted 166 changed encoded video frames. A 16-byte Bulk OUT to endpoint `0x02` took 26.4 ms. A six-byte Bulk IN from `0x81` took 63.3 ms and confirmed `V2J40S7`. Both commands exited with status 0 after a clean stop. Windows restored WinUSB in 506 ms.

With 80 ms added each way on the same relay route, the version matched again. Bulk OUT took 192.5 ms and Bulk IN took 191.3 ms. Cutting only the device stream caused the expected session failures. The Linux guest observed a free VHCI port after about 7 ms. Windows reported zero leases after 249 ms and a healthy WinUSB binding after 580 ms.

### Installed Flutter desktops through an isolated relay

Two Ubuntu 24.04.5 ARM64 guests under QEMU/HVF ran TcDesk 1.5.15 installed with `dpkg -i` from the [lab CI build](https://github.com/tony-cloud/rustdesk/actions/runs/52913492366) (source `b080b0a7d`, temporary workflows `2d2c7a40a`). A third isolated guest ran `hbbs` and `hbbr` from the server fork at `44e6351`. Both desktops used forced relay. The test drove the rendered Flutter UI on X11 with `xdotool`. It used no public cloud or physical USB devices.

In separate runs, we selected **Share** for an emulated FTDI adapter (`0403:6001`) from the viewer toolbar and from the controlled computer's connection manager. In both runs the receiver attached automatically without user input. At 115200 baud, 8N1, 384 random bytes matched in each direction per run. **Detach** restored the native driver and local data transfer, left `match_busid` empty and freed all VHCI ports.

Enabling **View mode** on the viewer stopped active sharing while desktop video continued. USB controls stayed hidden until reconnect. The host's **Screen share** setting (`access-mode=view`) also hid USB controls. Selecting **Cancel** at the warning for a blank, read-only 8 MiB disk left `usb-storage` bound locally and no disk appeared remotely. The emulated hub showed **Blocked (Hub)** with no **Share** action.

A separate storage test used installed TcDesk 1.5.15 clients (`d1b7cbdcd`) on Ubuntu 24.04.5 ARM64 and an isolated relay (`hbbs` and `hbbr` at `4a3679da981c`). A 90 ms delay on each client’s outbound traffic to the relay added 180 ms per peer round trip. The viewer listed the emulated keyboard as **Protected input (Keyboard)** with no **Share** action.

Sharing a read-only QEMU disk required approval at both desktops. After the viewer accepted the export warning, `usb-storage` stayed bound locally, `match_busid` stayed empty and no remote disk appeared while the receiver considered the import warning. **Cancel** kept the offer. **Decline** removed it. The viewer refreshed and offered the disk again.

After the receiver confirmed, the remote block device appeared in 6.43 seconds, before SCSI scanning finished. A direct read of the full 1 MiB took 14.56 seconds and matched the local SHA-256 digest. When the receiver detached, VHCI freed the port and the remote disk disappeared in 133 ms. The native driver returned in 328 ms. After sharing again, the viewer detached. The driver returned in 35 ms and remote cleanup took 868 ms. The restored local disk still matched the original digest. Timings include polling overhead. The disk had no filesystem. This test covered neither writes nor physical storage.

### Concurrent USB sharing in both directions from Flutter

Two Ubuntu 24.04.5 ARM64 desktops (kernel `6.8.0-155-generic`, QEMU 11.1.3 with HVF) ran installed TcDesk 1.5.15 clients at `d1b7cbdcd`. A third guest ran release `hbbs` and `hbbr` at `d8cb6d3`. The viewer reported a secured connection through the forced relay. Each client delayed outbound traffic to the relay by 90 ms, adding 180 ms per peer round trip. Mean ping RTTs to the relay were 95.638 and 99.507 ms.

The viewer shared an emulated FTDI `0403:6001` from the toolbar. The controlled desktop refreshed the connection manager and shared an identical adapter on the same bus ID. Each desktop simultaneously exported `1-1` through `usbip-host` and imported a serial port through VHCI at `3-1`. The connection manager blocked re-export of the virtual port. Relay connections rose from two to four per client. The viewer continued to show a ticking terminal clock during transfers.

In each of three simultaneous full-duplex runs, all four distinct 1,024-byte payloads, including NUL, XON and XOFF, arrived byte for byte with no extra data in the next 350 ms. Socket receives took 272.51 to 275.84 ms from the host trigger, including SSH dispatch. Detaching the viewer's export restored its native driver and left three relay connections per client. The reverse share still transferred data. **Refresh** and **Share** restored concurrent sharing.

With both adapters shared and both TTY handles closed, the test dropped all relay output to both peers. USB cleanup took 2,603.0 ms on the viewer and 2,652.4 ms on the controlled desktop, including SSH dispatch and 249.9 ms to install the rules. Probes checked every 10 ms for `ftdi_sio` restored, `match_busid` empty, all VHCI ports free and no imported TTY. Both native adapters then passed another simultaneous full-duplex exchange byte for byte. Two TCP connections per client remained visible immediately after cleanup. The test did not measure broker lease counts.

The kernels logged `speed not set` during enumeration, endpoint 0 stalls, unlink status `-104` and zero-byte headers at disconnect. Kernel taint stayed zero on both guests. This run used emulated USB devices and simulated WAN delay. It covered Linux peers only.

#### Detaching or dropping one active share

Two QEMU/HVF desktops ran the [Ubuntu ARM64 build](https://github.com/tony-cloud/rustdesk/actions/runs/53131484791/job/164530819232) at `fc739c006` (kernel `6.8.0-155-generic`). Each shared an emulated FTDI `0403:6001` over an isolated relay (mean RTT 189.636 ms). Over 90 seconds, all four simultaneous streams delivered 225 indexed 128-byte frames each, byte-exact with no extras. Frames went out every 400 ms. The longest gap was 439.5 ms.

Injecting data for six seconds after **Detach** initially produced a local mismatch. On repeat, injection stopped at detach in the controlled desktop's GUI. Its native driver returned in 489.2 ms and the viewer freed the matching VHCI port in 579.5 ms.

After re-sharing, we dropped only that share's relay pair. The UI reported **USB data heartbeat lost**. Each direction delivered 45/48 frames. VHCI released the port in 1,870.8 ms and the native driver returned in 1,962.1 ms, including command dispatch. Desktop and control sockets stayed connected.

On the opposite share, 100/100 frames matched each way in both tests. Both native adapters then delivered 25/25 matching frames each way. Logs showed FTDI flow-control and endpoint errors.

#### Same-port replacement and relay loss during a read

QEMU uses `0403:fe72` for its [braille device](https://github.com/qemu/qemu/blob/master/hw/usb/dev-serial.c#L136-L174). The proxy does not start read-ahead automatically for this ID.

In a separate run with the same installed Ubuntu ARM64 clients and relay delay, both guests registered `0403:fe72` through `ftdi_sio/new_id`. QEMU replaced the viewer's emulated `0403:6001` with `0403:fe72` on the same port during a blocking 4,096-byte read. Both open Flutter dialogs showed the new product and **Connected** without user action. Both adapters echoed six payload lengths exactly, with no extra bytes in 400 ms.

An incorrect comparison invalidated the first timing probe. After correcting the probe, we switched back to `6001` and then to `fe72`. On the final switch, the reader saw EOF at 92.8 ms, replug finished at 656.2 ms, `usbip-host` rebound at 1,005.6 ms and the imported TTY returned at 3,642.3 ms. On the reverse switch, the native driver was visible at 1,000.9 ms before capture at 1,011.4 ms.

In a follow-up on `d1b7cbdcd`, an unprivileged desktop process in `dialout` opened the local serial port read-only before recapture in one of six cycles. It closed the port immediately, so the test did not establish whether access could persist or data could pass. All six reattachments and 36 remote echoes succeeded.

On `80b61c4ad`, two Ubuntu ARM64 QEMU guests repeated the same-port test with alternating emulated FTDI IDs. The remote TTY returned in all 30 cycles and all 180 echoes matched byte for byte. An unprivileged process in `dialout` successfully opened the local TTY read-only in 3 of 30 cycles and immediately closed each handle without transferring data. From native TTY attachment to `usbip-host` registration, the kernel measured a median of 3.830 ms, a 95th percentile of 11.232 ms and a maximum of 39.322 ms. These runs do not establish a change in the likelihood of local access or predict physical hardware timings.

In separate substitutions on that build, the emulated keyboard stayed on `usbhid` with **Protected input (Keyboard)** and the test USB network adapter stayed on `cdc_ether` with **Blocked (IncompleteNetwork)**. Neither appeared on remote VHCI during its 14-second watch.

The udev rule from `55654ae04` passed `udevadm verify` in an Ubuntu 24.04 ARM64 QEMU guest. Across 36 emulated FTDI and ACM add events, only the 18 exact port matches ran the helper. All nodes reached mode `0660` and group ID 20. A simulated lock holder stood in for the broker, so this test measured the rule alone.

Two Ubuntu 24.04.5 ARM64 QEMU desktops then installed the [ARM64 package](https://github.com/tony-cloud/rustdesk/actions/runs/53012885248) from `55654ae04` ([separate x64 validation](https://github.com/tony-cloud/rustdesk/actions/runs/53013796357/job/164149843832)). With a simulated 180 ms relay round trip, the local `dialout` process received `EACCES` on every same-port FTDI replacement (0 successful opens in 30 cycles). All 30 reattached automatically and all 180 remote echoes matched. Kernel recapture peaked at 5.327 ms. No interval exceeded 15 ms, so this run did not reproduce the earlier 39.322 ms outlier. The two runs cannot isolate the rule's effect or establish exclusive access.

The same process could open a neighboring port during sharing and the original port after **Detach**. Detaching while unplugged and killing the broker in a separate test both released the lock. Keyboard and network adapter replacements stayed local with **Protected input (Keyboard)** and **Blocked (IncompleteNetwork)** respectively. The importer logged FTDI flow-control errors. Uninstalling the package removed the rule and drop-in, and local opens still succeeded.

In the earlier relay-loss test, the connection manager shared a second adapter in the opposite direction. When a keyboard replaced it, `usbhid` retained the keyboard locally. It never appeared on remote VHCI during a 14-second watch. **Refresh** showed **Protected input (Keyboard)**. The original share still passed all six echoes.

With another read blocked on the surviving share, we dropped all relay egress traffic to both clients. Elapsed times include 253.4 ms to apply the loss. The native driver returned and `match_busid` cleared by 2,265.8 ms, the reader saw EOF at 2,605.0 ms and VHCI cleared by 2,618.9 ms. Local echoes passed. Each guest had 16 free VHCI ports, no open USB serial descriptors, an empty `match_busid` and zero kernel taint. The kernels logged USB errors without a BUG, Oops or WARNING. One TCP connection per client remained established immediately after cleanup. The test did not measure broker leases.

### Native desktop sessions through an isolated relay

Three isolated QEMU/HVF guests ran Ubuntu 24.04 ARM64 (kernel `6.8.0-155`). The two clients had no direct route to each other. They used normal `hbbs` discovery and forced relay through `hbbr` on the third guest. Each client ran a non-root X11 session on `seat0` with a systemd USB broker. A temporary Rust harness in the installed test binary (`71f5ee8a7` plus the detach fix) called the production native Flutter session and connection manager FFI. Desktop decoding produced a 4,096,000-byte RGBA buffer. This test covered neither Flutter rendering nor an external relay.

The Linux kernel drivers handled a QEMU-emulated FTDI adapter (`0403:6001`). In four baseline and two delayed sessions, relay TCP pairs went from three while sharing to two after detach, back to three after sharing again and zero at shutdown. Before and after re-sharing, all 256 bytes matched in each direction. Remote exchanges took 1.4 to 2.0 ms at baseline and 185 to 202 ms with `tc` adding 90 ms on each egress path. If data EOF precedes a detach during driver release, the importer now reports a clean detach. The importer still reports driver release errors, including EOF from the release operation itself.

In a seventh session, `tc` dropped all traffic after a successful remote serial exchange. VHCI freed the port 2.78 seconds after the traffic shaping change completed, and `ftdi_sio` reclaimed the adapter 2.84 seconds after the change. A local 256-byte exchange matched in both directions.

In a separate deployment test, two disposable Ubuntu ARM64 QEMU guests used production `hbbs` and `hbbr` with no direct route or socket bridges. A temporary viewer and account wrapper around `d01a4216c` used the native desktop FFI and USB broker without rendering the Dart UI. It required secure signaling, logged in over TLS and verified the server key. Logout succeeded after both the completed run and an earlier authenticated attempt that the monitor stopped.

The viewer observed the first decoded frame at 837 ms. USB sharing was active by 1,343 ms. Each guest had three relay TCP connections while sharing, two after detach, three after re-sharing and zero after desktop shutdown. The emulated FTDI adapter (`0403:6001`) transferred 256 bytes exactly in each direction through Linux VHCI in 19.55 ms. After re-sharing with 90 ms added to each guest's egress, the same exchange took 211.26 ms. Both detach and desktop shutdown freed the VHCI port and restored the native driver.

### Headless Windows export to Linux VHCI

**The RK3506 boot log reached Ubuntu only with a diagnostic Windows setup.** The physical WCH adapter (`1a86:55d3`) uses 115,200 baud, 8N1. Three earlier sessions at 1,500,000 baud received no bytes. A native macOS read at the corrected speed recorded 41,772 bytes and 660 newlines.

With the production driver switch on Windows 11 ARM64 in Parallels 27.1.0, all nine control transfers succeeded but Windows Bulk IN reads stayed pending. macOS AppleUSBACM reclaimed both interfaces when Windows issued `SET_CONFIGURATION`. Delaying that request by two seconds shifted the rebind by two seconds. Skipping the hub cycle alone did not prevent it.

For the diagnostic run, the signed VBoxUSB driver was preselected for the exact physical device instance. After a temporary Parallels reconnect, a guest-only service checked the bus and device identity and skipped both `RestartingDevice` scopes for that instance. It retained the volatile lease GUID and issued the real `SET_CONFIGURATION`. Parallels kept both interfaces.

The encrypted headless TcDesk CLI desktop session received 1,783 video frames during USB sharing. On Ubuntu 24.04.5 ARM64, `vhci_hcd` and `cdc_acm` exposed `/dev/ttyACM0`. After one user reset, Windows recorded 743 successful Bulk IN completions on endpoint `0x82` totaling 41,829 bytes. Ubuntu `usbmon` matched both counts. The tty reader received 41,829 bytes with 661 newlines, 99.928% printable or whitespace characters, and DDR, RK3506, U-Boot and Linux boot markers. No Bulk OUT transfers occurred. No payload was retained, so only counts were compared.

Teardown cleared all pending requests and removed the lease. VBoxUSB remained selected until an explicit unforce restored a healthy native WCH driver with a different COM port number. This run did not verify native driver recovery within five seconds, the standard Windows capture path, the UI or WAN operation.

### Headless reattachment on Linux

At `5869ac887`, a physical ST-LINK (`0483:3748`) ran with signed WinUSB and patched usbipd-win 5.3.0 on Windows 11 ARM64 in Parallels. Ubuntu 22.04.4 ARM64 (kernel `5.15.0-208`) imported it over an encrypted headless desktop session on a private LAN. Both commands used `--reconnect`. The isolated CLI build used project version 1.5.15. An earlier build without version metadata failed login before capture.

The test closed only the exporter's loopback USB service socket, leaving the probe plugged in. The probe reported `V2J40S7` before and after the cut. No commands went to the target. Windows observed the old lease gone at 140 ms, WinUSB restored at 517 ms and a new lease at 537 ms. Ubuntu released the VHCI port, attached the replacement and read the version about 1.47 seconds after the cut by comparing guest clocks. Ubuntu alone measured 1.434 seconds from release to read. The viewer kept one desktop session and printed `usb_active` once. Both commands exited 0 and all 16 VHCI ports were free.

The test MSI was unsigned. The drivers were signed. Windows logged one VBoxUSB PnP event 411 (problem 0, status `0xc00000e5`). SetupAPI reported success. WinUSB was healthy and no leases remained before the Windows snapshot was restored and the ST-LINK returned to the Mac.

Six runs on Debian ARM64 under QEMU/HVF (kernel `6.12.117`) exercised `host_import`, stream tickets, the unprivileged child, its inherited lease channel and kernel VHCI. A Linux USB gadget simulated the Windows export, and private sockets replaced the authenticated desktop session. These runs did not test a live Windows reset.

With `--reconnect`, bidirectional bulk transfers resumed in 1.34 seconds. A separate run also succeeded with 16 reads pending at disconnect. Each used one control grant and freed the VHCI port before the replacement data grant. With reconnect disabled, a changed PID, a new warning or a ten-second timeout, the host issued only the initial data grant. All VHCI ports were free after each run.

### Ubuntu service access under QEMU/HVF

A transient, network-isolated `tcdesk.service` ran the production binary as root with `--service`. The socket peer PID matched systemd's `MainPID`. From a non-root PAM login on `seat0` at `tty1`, an installed diagnostic probe linked against the production Rust library queried both capabilities and the device inventory. With the drivers unloaded, both capabilities were false and the inventory was empty.

The service denied both queries from root over SSH and from a byte-identical copy on the same seat with a different inode. The installed probe succeeded again. This check did not exercise the shipped GUI, attach a device or use external USB hardware.

### Older RustDesk peers on Linux ARM64

In a disposable Ubuntu 24.04.5 ARM64 guest under QEMU/HVF, Rust 1.90 built TcDesk with `cargo build --offline --locked -p rustdesk --features inline,usb-tunnel,linux-pkg-config --bin rustdesk`. The tests used these official RustDesk ARM64 packages.

| Version | SHA-256 of the .deb | Digest source |
| --- | --- | --- |
| 1.2.3 | `b6c8a99f294e28840db618fcdac56f8fdcf2c9278c40c0ebb828d0a8572c6580` | Computed from the official download |
| 1.5.5 | `3d9e5f106b7844a306f6b7041075c47510693b62b3aff3b37d69edb99e5d2520` | Matched the published release digest |

Both RustDesk viewers connected to the TcDesk host. In the reverse direction, the TcDesk viewer crashed before dialing (SIGSEGV in Sciter 4.4.9.3 `set_attributes` while loading HTML). A probe linked to the same TcDesk rlib called the production `SciterSession::reconnect` method against both RustDesk hosts. All four sessions completed login, established a desktop session and carried video messages and a `test_delay` reply. None advertised USB tunneling or started USB bootstrap.

A separate fixture added only `Features.usb_tunnel=1` to the host reply. Both official viewer sessions continued after two video messages. The capture showed 23 matching `test_delay` replies after video for 1.2.3 and 22 for 1.5.5. Neither started USB bootstrap.

All sessions used direct plaintext connections on isolated loopback. These checks did not verify GUI rendering, encrypted negotiation or physical USB operation.

### Local response latency

On macOS ARM64, a release build ran the production proxy pumps with in-memory endpoints. Each row covers 10,240 warm samples timed with `Instant` from the host request through decoding the local reply. All samples took less than 1 ms. This check excluded physical hardware, kernel drivers and network transport.

| Local operation | p50 (µs) | p95 (µs) | p99 (µs) | Maximum (µs) |
| --- | ---: | ---: | ---: | ---: |
| Cached EP0 GET_DESCRIPTOR, 8 bytes | 13.292 | 15.459 | 19.959 | 50.250 |
| Bulk IN from the recovered FIFO, 1 byte | 13.292 | 16.084 | 20.209 | 40.042 |

At `4d896dcbd`, a Rust 1.90 release build on macOS ARM64 timed 1,001 retries per emulated device with the default pumps and simulated WAN delay. Wall-clock timing ran from the in-memory USB/IP request through decoding the reply. No retry sent another remote request.

| Serial retry | Median (µs) | p95 (µs) | Maximum (µs) |
| --- | ---: | ---: | ---: |
| ESP32-S3 `303a:1001` | 13.542 | 16.459 | 42.959 |
| FTDI `0403:fe72` | 13.417 | 15.833 | 199.167 |

### Regression surface in existing files

| Existing files | Why the path changes |
| --- | --- |
| `Cargo.toml`, `Cargo.lock`, `tools/native-quic-profile/Cargo.lock` | Declare the optional adapter and gate the Linux host binary on `usb-tunnel`. The new adapter manifest gates the Windows viewer on `share-cli`. The native QUIC profile uses its own lockfile, so both locks must resolve the optional dependencies for locked builds. QUIC transport code is unchanged. |
| `.github/workflows/ci.yml`, `.github/workflows/flutter-build.yml` | Add USB tests and an opt-in manual Flutter desktop build on Linux, Windows and macOS. Release build options and packaging remain unchanged. |
| `build.py` | Validate the Flutter desktop option, pass the opt-in Cargo feature and raise the macOS deployment target only for USB builds. |
| `libs/base/protos/message.proto`, `src/client.rs`, `src/client/io_loop.rs`, `src/ui_session_interface.rs` | Negotiate USB capability, authenticate dedicated TCP streams and revoke them when the viewer enables view-only mode or the desktop session ends. |
| `src/managed_policy/mod.rs` | Deny USB when the installed host cannot read its managed policy. |
| `src/server/connection.rs` | Authenticate USB sockets before login. With USB enabled, the host waits for the first login request or Flutter switch-sides login before starting the desktop input worker. Dedicated USB sockets skip that worker so they cannot reset another session's keyboard state. Only the Linux CLI listener restricts incoming desktop messages to its login, USB and video session and skips connection-manager startup and the input worker. Default builds keep the original startup path. |
| `src/ipc.rs`, `src/ipc/windows.rs`, `src/ui_cm_interface.rs` | Route connection-manager requests and replies through verified peers and reuse Windows peer checks. |
| `src/lib.rs`, `src/platform/linux.rs`, `src/platform/windows.rs` | Tie broker startup and cleanup to the macOS, Linux and Windows services respectively. `src/lib.rs` also exposes the Linux CLI host module only with USB enabled. |
| `src/flutter.rs`, `src/flutter_ffi.rs`, `flutter/lib/models/model.dart`, `flutter/lib/web/bridge.dart` | Pass the capability and session-scoped actions to Flutter and report unsupported web requests. |
| `flutter/lib/desktop/pages/server_page.dart`, `flutter/lib/desktop/widgets/remote_toolbar.dart`, `src/lang/*.rs` | Expose host and viewer controls, incoming offers and localized safety warnings. |

### Reproduce Linux capture and recovery

Use a disposable diskless Linux guest with no physical or emulated USB controllers. Load `dummy_hcd` first so the sole [test gadget](../crates/usb-tunnel/usb-tunnel-platform/tests/linux_capture.rs) appears at `1-1` under `dummy_hcd.0`. The Ubuntu `6.8.0-163-generic` installation we tried lacked `dummy_hcd`.

Build from the repository root on a compatible Linux system. Copy the test executable Cargo reports and its required libraries into the guest image, naming the executable `/linux_capture`.

```sh
cargo test --locked --manifest-path crates/usb-tunnel/Cargo.toml \
  -p usb-tunnel-platform --test linux_capture --no-run
```

Run as root in the fresh guest with sysfs mounted and matching kernel modules available. The test unbinds and rebinds the gadget. Discard the guest after inspecting the kernel log.

```sh
set -e
for module in dummy_hcd libcomposite usb_f_ss_lb usbip_host; do
  modprobe "$module"
done
mountpoint -q /sys/kernel/config || mount -t configfs configfs /sys/kernel/config
mkdir /sys/kernel/config/usb_gadget/rdtest
cd /sys/kernel/config/usb_gadget/rdtest
echo 0x1d6b >idVendor
echo 0x0104 >idProduct
echo 0x0200 >bcdUSB
echo 0x0100 >bcdDevice
mkdir strings/0x409
echo 'USB Tunnel' >strings/0x409/manufacturer
echo Loopback >strings/0x409/product
echo RDTEST001 >strings/0x409/serialnumber
mkdir configs/c.1 functions/Loopback.usb0
ln -s "$PWD/functions/Loopback.usb0" configs/c.1/
echo dummy_udc.0 >UDC
sleep 1
USB_TUNNEL_TEST_DUMMY_HCD=1 /linux_capture --ignored --exact capture_release_and_unplug --nocapture
cat /proc/sys/kernel/tainted
dmesg
```

Three initial runs on Debian ARM64 kernel `6.12.107+deb13-arm64` passed four USB/IP GET_DESCRIPTOR reads each. The native driver returned after release with the stream open and after stream loss. The slowest restoration after stream loss took 1.026 seconds. Simulated unplug cleared the USB/IP match, and the replacement could be captured and released again. The kernel logged priority 3 USB/IP messages during teardown, including `recv header` (-512 or 0) and `lock for reset`. There was no kernel WARNING, oops or taint.

### Reproduce the Linux kernel WAN test

Use a disposable Ubuntu ARM64 guest with writable VHCI sysfs controls and access to usbfs. The [ignored test](../crates/usb-tunnel/usb-tunnel-proxy/tests/linux_vhci.rs) runs as root and attaches a synthetic endpoint to the real kernel. Run from the repository root with a trusted checkout.

```sh
sudo modprobe vhci-hcd
CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_RUNNER=sudo \
  cargo test --locked --target aarch64-unknown-linux-gnu \
  --manifest-path crates/usb-tunnel/Cargo.toml -p usb-tunnel-proxy \
  --test linux_vhci -- --ignored --exact vhci_bulk_over_wan --nocapture
```

Both Ubuntu ARM64 guests ran the test three times with 80 ms delay each way. In each guest, a usbfs read with a 50 ms timeout expired, retries returned both payloads in order and dropping the simulated link reset the outstanding read.

In the earlier Parallels runs, Bulk IN and OUT took 167.38 to 169.14 ms. Port release took 0.48 to 12.72 ms.

Ubuntu 24.04.5 under QEMU/HVF used signed `usbip-core` and `vhci-hcd` modules on kernel `6.8.0-139-generic`. Bulk OUT took 165.84 to 172.34 ms and IN took 166.14 to 177.95 ms. The read timed out after 51.58 to 57.95 ms. Port release took 0.408 to 0.442 ms. All 16 VHCI ports were free after teardown and kernel taint was zero. The guest lacked `dummy_hcd`, so this test covered import only.

On Ubuntu ARM64 `6.8.0-163-generic` (QEMU/HVF), speed 6 failed with `EINVAL` at `6a3687a05`. With fallback, synthetic USB 3.10 reported 5 Gbps and a 50-byte BOS. Speed 5 passed unchanged. With 80 ms each way, production pumps took 169.8 ms OUT and 221.8 ms IN. Cancellation took 53.1 ms (50 ms timeout). Retries recovered both replies in order. Release took 5.8 ms after WAN loss.

Debian ARM64 6.12.117 (QEMU) traced a direct speed-6 attach and first `GET_DESCRIPTOR`. Release took 3.26 ms. Neither guest tested hardware or 10 Gbps throughput.

Deliberately leaving the first request unanswered can delay the next `GET_DESCRIPTOR` by about six seconds. Only the test waits up to 15 seconds. Release must finish within two seconds.

### Synthetic mode switches and Bluetooth on Linux

At `8fe9522a3`, production sessions ran under QEMU/HVF ARM64 with 80 ms added each way. Debian 6.12.117 routed FunctionFS gadgets through `dummy_hcd`, `usbip-host` and VHCI. Both trials needed one Share/Accept each, matched the initial bulk echo, restored native drivers and freed VHCI ports. After a 550 ms unbind, generation 2 re-enumerated on port `1-1` with new descriptors. Times start at unbind.

* ADB (`18d1:4ee7 ff/42/01`) to Fastboot (`18d1:4ee0 ff/42/03`) took 1.878 s. `getvar:product` returned `OKAYsynthetic` at 2.227 s.
* usbmux (`05ac:12a8 ff/fe/02`) to control-only DFU (`05ac:1227 fe/01/02`) took 1.825 s. GETSTATUS returned `00 00 00 00 02 00` at 2.012 s.

On Ubuntu 6.8.0-163, `btusb` bound both synthetic HCI interfaces. At 171 ms RTT, the offer included Bluetooth and ISO warnings. Four command/interrupt pairs took 211 to 256 ms. Seven ACL payloads (10 to 1023 bytes) matched both ways in 195 to 310 ms. The socket rejected 1024 bytes before USB. Cleanup took 18 ms. ISO stayed inactive. Tests excluded physical phones, firmware, full phone protocols, radio, GATT and SCO.

### Reproduce Windows physical export

This run predates claim cancellation. Windows 11 ARM64 build 22621 in Parallels ran the patched usbipd-win 5.3.0 service from a locally built unsigned test MSI. Locked restore used .NET SDK 10.0.405. The three [focused tests](../crates/usb-tunnel/usb-tunnel-platform/src/windows/README.md#export) in that revision passed, including the regression for failed and cancelled non-isochronous IOCTLs. Both now return `-EIO` with zero bytes. Windows loaded the Oracle- and Microsoft-signed VBoxUSB and VBoxUSBMon drivers under normal signature enforcement. The service listened only on `127.0.0.1:3240`, with a restricted Devices registry ACL and no usbipd firewall rule.

One inspection and one capture used the WCH serial adapter connected to the RK3506 console (`1a86:55d3`). The [probe](../crates/usb-tunnel/usb-tunnel-proxy/examples/vhci_probe/windows.rs) connected a synthetic in-process consumer through the production importer and exporter pumps with 80 ms added each way. Two fixed, read-only `GET_CONFIGURATION` requests each returned one byte, `0` (unconfigured), in 223 and 186 ms. Both pumps observed EOF when the relay closed. The probe never opened the COM port or sent serial data or CDC writes.

Lease release took 119 ms. At the check 33 ms after process exit, the native WCH `CH343SER_M64` driver and COM port were healthy. No lease keys or active USB/IP connections remained. Kernel-PnP logged event 411 for VBoxUSB with problem code 0 and status `0xc00000e5`. SetupAPI recorded success 8 ms later and Code Integrity logged no errors. After handback to macOS, AppleUSBACM was idle.

Use an isolated, snapshotted Windows 11 ARM64 guest with no existing usbipd bindings. Follow the [packaging guide](../crates/usb-tunnel/usb-tunnel-platform/src/windows/README.md#export). Do not deploy unsigned builds or disable signature enforcement. Verify the driver signatures, loopback listener, registry permissions and absence of a firewall exception before attaching hardware. Build the trusted checkout as an ordinary user from the repository root.

```powershell
cargo build --locked --manifest-path crates/usb-tunnel/Cargo.toml --target-dir crates/usb-tunnel/target -p usb-tunnel-proxy --example vhci_probe
if ($LASTEXITCODE -ne 0) { throw 'Probe build failed' }
```

Pass through only the approved idle adapter. Close serial consoles first. Capture and release can cycle the USB port and reset the device. In Device Manager, verify the physical USB device's **Device instance path** and first **Location paths** entry against the approved device and port. Keep these values private. From an elevated PowerShell in the same trusted checkout, enter both strings exactly.

```powershell
$probe = '.\crates\usb-tunnel\target\debug\examples\vhci_probe.exe'
$env:USB_PROBE_INSTANCE = Read-Host 'Approved PnP instance'
$env:USB_PROBE_LOCATION = Read-Host 'Approved location path'
& $probe --inspect
if ($LASTEXITCODE -ne 0) { throw 'Inspection failed' }
```

Proceed only if inspection reports exactly one approved adapter. Inspection does not capture it. Run the following command once in the same shell.

```powershell
& $probe --windows-export
if ($LASTEXITCODE -ne 0) { throw 'Export probe failed' }
```

Expect two matching one-byte replies, each taking at least 150 ms, then EOF on both pumps and lease release. On success or failure, check the native driver and COM port without opening it. Verify that `HKLM\SOFTWARE\usbipd-win\Devices` has no lease keys and TCP 3240 has no established connections. Review PnP, SetupAPI and Code Integrity logs before returning the adapter to its host and restoring the snapshot.

### Reproduce Windows UDE import over a simulated WAN

The [Windows Server 2025 x64 run](https://github.com/tony-cloud/rustdesk/actions/runs/52902690995/job/163781007982) used image `20261213.340.1`, Rust 1.100.1 and temporary commit `bf4ee6937` with USB code unchanged from `bd0beb7de`. The usbip-win2 0.9.8.1 installer passed pinned SHA-256 and Authenticode checks. Both drivers passed Microsoft Windows Hardware Compatibility Publisher signature checks on their SYS and CAT files and kernel-policy catalog verification. Setup requested a restart, but the test ran before reboot. With 80 ms of delay each way, the synthetic CDC device echoed 256 bytes through the real UDE driver in 173 ms. Cutting the link aborted the pending read with an I/O error. Both pumps reported `UnexpectedEof`, and the PnP device and UDE port were gone within 401 ms. The image had test signing enabled by default. The run changed no security settings and verified functionality only. It did not qualify strict signature enforcement or Windows 10 or 11 clients.

A temporary fixture paired a synthetic WinUSB interface with the signed usbip-win2 0.9.8.1 UDE driver on a hosted Windows Server 2025 x64 runner with test signing enabled. [Returning `-104` for an independent read](https://github.com/tony-cloud/rustdesk/actions/runs/53025141909/job/164187660094) made WinUSB report a successful 512-byte read even though the fixture sent no payload. Detach timed out.

Follow-up runs used the same hosted configuration, unmodified signed driver and synthetic devices only. At raw IPC disconnect or simulated WAN loss, [`b1067c752`](https://github.com/tony-cloud/rustdesk/actions/runs/53081159002) returned `-62` (`ETIME`) for independent IN requests except control and isochronous transfers. On both paths WinUSB reported error 995 for the aborted read and 31 for the independent read. Cleanup took 79 ms over IPC and 53 ms over the WAN. Both CDC WAN trials passed, but CDC over raw IPC failed.

In [repeat CDC IPC trials at `821ac0a38`](https://github.com/tony-cloud/rustdesk/actions/runs/53081806018), all three `-104` baseline runs passed in 22, 22 and 32 ms. Two of three `-62` runs passed and one timed out at 1,739 ms. [Returning `-71` (`EPROTO`) at `c3af7a3f1`](https://github.com/tony-cloud/rustdesk/actions/runs/53082216707) passed both WinUSB paths and CDC over the WAN, but one of three CDC IPC trials timed out at 1,691 ms. In both timed-out trials, the relay drained two pending IN reads in under 1 ms. Detach reached its 900 ms timeout and the wait exceeded the 1,400 ms proxy release limit. The PnP device was gone afterward. Neither alternative reliably handled both device classes.

[WinUSB traces at `bd478277e`](https://github.com/tony-cloud/rustdesk/actions/runs/53096445714/job/164419403788) used the unmodified signed usbip-win2 0.9.8.1 driver on hosted Windows x64 with test signing enabled. Each trial issued one 512-byte read on synthetic endpoint `0x82` without calling `AbortPipe`. While attached, the fixture sent an empty `RET_SUBMIT` for each request and throttled replies after 128 retries. The two `-104` trials recorded 298 and 317 additional reads. The `-2` trial recorded 305. In all three, the original read was still pending at 2 seconds and just before IPC disconnect. After the detach signal, WinUSB reported a successful 512-byte read, but the sentinel buffer was unchanged.

While still attached, status `0` returned zero bytes and `-108` failed with Windows error 433 and zero bytes. Neither triggered retries. No trial recorded an unlink, reset or clear-halt request. Lease timeouts in the `-2` trial and one `-104` trial failed the job. All five trials cleaned up without leaving a device or port behind.

The [USB 2 baseline](https://github.com/tony-cloud/rustdesk/actions/runs/53152466790) recorded seven port-to-service mappings.

After an installer retry on a fresh runner, [temporary commit `3d87382fd`](https://github.com/tony-cloud/rustdesk/actions/runs/53154254076) tested the exact USB patch on Windows Server 2025 x64 with signed usbip-win2 0.9.8.1 drivers and test signing allowed. All 12 synthetic device probes, four relay tests and 15 WAN tests passed.

Seven WinUSB probes covered three IPC disconnects, three WAN cuts and one WAN cut on port 2 while CDC stayed attached on port 1. Each recorded a matching unlink. The aborted read on `0x81` failed with error 995, though the driver could report 512 bytes. The independent read on `0x82` failed with error 433 and zero bytes. Both sentinel buffers stayed unchanged. All five CDC probes echoed 256 bytes and the pending reads failed with error 995. All 24 port and PnP checks passed. Cleanup took less than 329 ms.

Two synthetic tests used signed usbip-win2 0.9.8.1 on hosted Windows Server 2025 x64 with test signing allowed. Neither tested physical hardware. In the [SuperSpeed run](https://github.com/tony-cloud/rustdesk/actions/runs/53165227868) (temporary commit `10a36baad` over `6a3687a05`), the USB/IP attach receipt, port listing and WinUSB device address all identified port 31. The listing showed 5 Gbps. WinUSB exposed two 1,024-byte bulk IN pipes. Three IPC disconnects and three WAN cuts passed. WAN vendor requests took 169, 294 and 334 ms round trip. Cleanup took 55 to 113 ms.

The [composite run](https://github.com/tony-cloud/rustdesk/actions/runs/53165079043) (`9b54d4029`) held reads pending on both functions of one high-speed USBCCGP device on port 1. Both trials recorded matching unlinks for WinUSB (`MI_00`). The usbser function (`MI_01`) echoed 256 bytes in 8 ms over IPC and 173 ms over the WAN. Cleanup took 223 and 274 ms, respectively. Pending CDC reads failed with error 995.

In both runs, aborted WinUSB reads failed with error 995 despite reported counts of 1,024 bytes for SuperSpeed and 512 for composite. Independent reads failed with error 433 and zero bytes. Both buffers stayed unchanged. No ports remained attached.

Hosted [Windows 11 ARM64](https://github.com/tony-cloud/rustdesk/actions/runs/53168441019/job/164644756459) Enterprise build 26200 ran the synthetic composite probe natively (temporary commit `83074dd63` over `9b500af2a`, signed usbip-win2 0.9.8.1, test signing still allowed). No physical hardware was tested. Both functions shared one parent on port 1. CDC echoed 256 bytes in 20 ms over IPC and 247 ms over WAN (80 ms each way). Both trials recorded matching unlinks. Canceled reads returned 995, independent WinUSB reads returned 433 with zero bytes, and both buffers stayed unchanged. PnP and UDE cleanup took 254.4 ms (IPC) and 184.9 ms (WAN). Nothing remained attached.

The hosted ARM64 [SuperSpeedPlus qualification](https://github.com/tony-cloud/rustdesk/actions/runs/53168978208/job/164646483689) (`3d9ebfaa0` over `9b500af2a`) encoded USB/IP speed 6 for a synthetic USB 3.10 Gen 2x1 device. Both UDE listings showed Super Speed (5000Mbps) on port 31, matching the WinUSB address. WinUSB exposed two 1,024-byte bulk IN pipes. Both trials recorded matching unlinks and unchanged buffers. Aborted reads failed with error 995 despite a reported 1,024 bytes. Independent reads failed with error 433 and zero bytes. PnP and UDE removal took 91.35 ms over IPC and 103.61 ms over WAN (80 ms each way).

On Windows 11 ARM64 build 22621 in Parallels with Rust 1.90.0, Authenticode verification passed for the usbip-win2 v.0.9.8.1 installer. Both drivers’ SYS and CAT files verified against Microsoft Windows Hardware Compatibility Publisher. Compact setup requested a restart. The UDE controller and filter were running, and all tests ran before any restart.

During installation, Windows logged two Kernel-PnP event 411 errors for `USBHUB3` and `usbip2_ude` with status `0xc00000e5`. Both later reported problem code 0. There were no bugchecks or Code Integrity errors, and no PnP errors during testing.

Windows detected the synthetic USB CDC ACM device before its COM port was ready. With 80 ms of delay each way, all three final runs without instrumentation echoed all 256 bytes unchanged through the COM port in 220, 197 and 290 ms, respectively. Each link drop aborted the pending read with an I/O error and both pumps reported `UnexpectedEof`. The PnP device and UDE port disappeared in 142, 116 and 228 ms, respectively. No virtual devices or ports remained.

Use an idle, isolated Windows 11 ARM64 guest with no physical USB passthrough or writable host shares. Keep the trusted checkout and build output on the guest disk. Take a VM snapshot before installation. The [upstream installer](https://github.com/vadimgrn/usbip-win2/blob/v.0.9.8.1/userspace/innosetup/setup.iss) adds the `usbip2_filter` upper filter and UDE driver. [Setup restarts all USB 3.0 hubs](https://github.com/vadimgrn/usbip-win2/blob/v.0.9.8.1/README.md#install-usbip), briefly interrupting connected devices.

Download `USBip-0.9.8.1-arm64.exe` from the [official usbip-win2 release](https://github.com/vadimgrn/usbip-win2/releases/tag/v.0.9.8.1). Check its SHA-256 against `cab7ff97f79275eeb5c5b8bb2eb3111ff6b6c4eead07d9bec9be5bd1e3a35800`. Install the client with Microsoft-signed drivers in the default directory and reboot the guest. Stop if Windows rejects the drivers. Leave Secure Boot and signature enforcement intact, keep test signing off and do not import test certificates.

In guest PowerShell, confirm that `usbip.exe port` lists no attachments before running the [ignored test](../crates/usb-tunnel/usb-tunnel-proxy/tests/windows_ude.rs) from the repository root.

```powershell
& "$env:ProgramFiles\USBip\usbip.exe" port
$env:USB_TUNNEL_TEST_WINDOWS_UDE = '1'
cargo test --locked --manifest-path crates/usb-tunnel/Cargo.toml -p usb-tunnel-proxy `
  --test windows_ude -- --ignored --exact ude_bulk_over_wan --nocapture
```

Expect one loopback UDE attachment and a 256-byte echo through the synthetic CDC device's `usbser` COM port in at least 150 ms. When the test cuts the simulated link, the pending read must fail with an I/O error, both pumps must report `UnexpectedEof` and the PnP device and UDE port must disappear within five seconds. Record the timings and confirm one test passed. This exercises Windows import with an in-memory link. Physical USB capture and desktop transport remain separate checks. Restore the pre-install snapshot after the run, including on failure.

### Linux capture to VHCI over a simulated WAN

A temporary test on Debian ARM64 used `LinuxBackend` to capture the `dummy_hcd` Loopback gadget and import it through kernel VHCI. Two production `session::start` instances communicated over in-memory control and data relays with 80 ms of delay each way. The test ran outside a desktop login and used no physical USB device.

Bulk OUT and IN through usbfs preserved every byte at payload sizes of 1, 31, 511, 513, 1023, 4095 and 4096 bytes. Each operation took 165.9 to 314.5 ms. Cutting both relays during an outstanding IN produced `ECONNRESET` and `UnexpectedEof`. After 1.033 seconds the native driver was back, `match_busid` was empty and the VHCI port was free. The kernel logged the same priority 3 USB/IP teardown messages as in the capture test. Its taint value remained zero.

A separate run with the same injected delay tested same-port reattachment after the Linux arrival and detach fixes. The test disconnected the dummy USB device controller during an active IN and reconnected the gadget on the same topology port after 588 ms. The exporter automatically captured the new enumeration and both peers reached generation 2 in 1.371 seconds, using VHCI port 0. All seven payload sizes matched byte for byte before and after reattachment. Within 7.85 ms of relay loss the native driver was back, the virtual port was free and `match_busid` was empty. The kernel logged USB/IP receive messages and remained untainted.

### Emulated FTDI serial port on Ubuntu ARM64

A temporary harness on Ubuntu 24.04.5 ARM64 under QEMU/HVF (kernel `6.8.0-139-generic`) used an emulated FTDI device (`0403:6001`) backed by a private Unix socket echo service. `LinuxBackend` captured the device from `ftdi_sio` through `usbip-host` and imported it through kernel VHCI. The production pumps used the default read-ahead of two requests with 80 ms of delay each way. The test used no physical device or desktop session.

Binary payloads of 1, 31, 128, 257, 512 and 1024 bytes echoed byte for byte directly, through the tunnel and after driver restoration. Tunneled echoes took 165 to 345 ms. Release with the TTY closed took 11.7 ms.

In a separate run with the TTY open, ten syscall samples confirmed a pending read. Cutting the simulated WAN produced EOF and `POLLHUP | POLLERR`. The reader exited within 4.89 ms. Within 2.75 ms of the cut, `ftdi_sio` was back, `match_busid` was empty and all 16 VHCI ports were free. The kernel logged `speed not set` and endpoint 0 stalls during enumeration, then `recv a header` (0) and a flow-control URB error at disconnect. Kernel taint remained zero.

### Emulated FTDI serial port on Ubuntu x64

On Ubuntu x64 under QEMU (kernel `6.8.0-31-generic`), all 36 echoes matched across read-ahead depths 0, 2 and 4, including local checks before capture and after restoration. The tunnel added 80 ms each way. Depth 0 sent no subscriptions. Depths 2 and 4 each delivered 5,408 payload bytes through read-ahead. Both pumps reported `UnexpectedEof` at teardown in each run. Native driver restoration took up to 275 ms.

The [Ubuntu x64 USB guest](https://github.com/tony-cloud/rustdesk/actions/runs/52901556652/job/163777322100) job used GitHub's `ubuntu-24.04` image `20261129.29.1` and Rust 1.100.1. Temporary test commit `4e84dbea4` left production code unchanged from `bd0beb7de`. In QEMU (Ubuntu x86_64 kernel `6.8.0-163-generic`), Rust's `LinuxBackend` and proxy pumps connected an emulated FTDI adapter through kernel `usbip-host`, VHCI and `ftdi_sio`. Payloads of 1, 31, 128, 257, 512 and 1024 bytes echoed exactly before capture, through the tunnel and after restoration. With 80 ms added each way, tunneled echoes took 169.17 to 356.53 ms. Cutting the relays during a blocked read produced EOF and `POLLHUP | POLLERR` within 51.39 ms. Within 268.75 ms, `ftdi_sio` was back, `match_busid` was empty and all 16 VHCI ports were free. The kernel logged speed and endpoint 0 warnings during enumeration and errors at disconnect. Kernel taint stayed zero. The test used no physical USB device or desktop login.

The [same-port replacement run](https://github.com/tony-cloud/rustdesk/actions/runs/52926277758/job/163858047410) used temporary commit `15fdc94fe` with production code unchanged from `94a0887ff`. In an Ubuntu 24.04 QEMU guest (kernel `6.8.0-163-generic`), `LinuxBackend` and Linux drivers ran with production sessions linked in memory at 80 ms each way. Unplugging `0403:6001` closed the blocked reader in 89 ms. The harness added `0403:fe72` on the same port 650 ms after unplug, using a dynamic ID for `ftdi_sio`. Generation 2 was active with the new descriptor at 1.378 s and returned its first exact echo at 4.262 s after unplug. Both generations echoed distinct payloads of 1, 31, 128, 257 and 512 bytes exactly, with no stale bytes observed. Replacing the adapter with a keyboard triggered `ProtectedInput(Keyboard)` and opened no third data stream. Within 1.177 s, `usbhid` owned the keyboard, `match_busid` was empty and all 16 VHCI ports were free. Kernel taint stayed zero despite speed and endpoint 0 warnings during enumeration and warnings at disconnect. All devices were emulated. No desktop login was involved.

### Encrypted TCP with Linux capture and VHCI

A separate temporary macOS harness ran three independent loopback TCP relays with 80 ms of delay each way. Each pair used the signed `secure_lan` handshake with fresh session keys, verified the host identity and public key, checked `TCP_NODELAY` and used the [encrypted transport adapter](../libs/tcdesk_usb/src/transport.rs). In a paced transport-only run, all six directions delivered 174,326,140 bytes each without a mismatch in 62.68 seconds.

Three fresh pairs measured 164.58 to 168.18 ms RTT. A private virtio channel connected the Mac relays to two production sessions in one QEMU Linux guest. One TCP pair carried control traffic and two carried successive device generations. The viewer exported a synthetic Loopback gadget through `LinuxBackend` and the host imported it through kernel VHCI. This test used no physical device, desktop login, privileged broker or external WAN.

| Generation | Verified Bulk OUT/IN pairs | OUT p95 | IN p95 |
| --- | ---: | ---: | ---: |
| 1 | 89 | 176.18 ms | 171.87 ms |
| 2 | 87 | 198.62 ms | 188.86 ms |

Forced unplug returned `EPROTO` on the pending read, matching the kernel's USB/IP completion status of `-71`. The harness reconnected the gadget after 590 ms. Automatic recapture on the same port took 1.314 seconds from unplug.

Cutting the relays during another pending read returned `ECONNRESET`. At cutoff, 36 bytes of the generation 2 host-to-viewer stream were outstanding. Their contents are unknown. The native USB driver returned, `match_busid` cleared and the VHCI port was free within 1.017 seconds. Kernel taint remained zero.

### Probe macOS export to Linux VHCI

The opt-in [vhci_probe example](../crates/usb-tunnel/usb-tunnel-proxy/examples/vhci_probe/main.rs) tests two one-byte GET_CONFIGURATION reads through the proxy pumps and a real Linux virtual port. It runs outside TcDesk, without desktop login, broker authorization or encrypted transport. Use a trusted, disposable Parallels guest with authenticated `prlctl exec` access. The [relay](../crates/usb-tunnel/usb-tunnel-proxy/examples/vhci_probe/relay.py) simulates WAN delay by adding 80 ms each way over local pipes.

Build as an ordinary user in both checkouts. From each repository root run the following command.

```sh
cargo build --locked --manifest-path crates/usb-tunnel/Cargo.toml \
  --target-dir crates/usb-tunnel/target -p usb-tunnel-proxy --example vhci_probe
```

In the x86_64 or ARM64 guest, load `vhci-hcd` and ensure a free port, writable VHCI controls and usbfs access. Stage the trusted Linux binary in a private root-owned directory. From the Mac, set `vm` to the guest name and `guest` to the guest checkout's absolute path. Use plain paths without spaces or shell metacharacters. The three descriptors must be separate binary-clean FIFOs with no terminal or login banner.

```sh
prlctl exec "$vm" 'stat -Lc "%F" /dev/stdin /dev/stdout /dev/stderr'
guest_dir=$(prlctl exec "$vm" 'umask 077; mktemp -d /tmp/usb-exec.XXXXXXXX')
prlctl exec "$vm" "install -m 700 '${guest:?}/crates/usb-tunnel/target/debug/examples/vhci_probe' '${guest_dir:?}/vhci_probe'"
```

In the first Mac terminal, run the relay as the logged-in desktop user. Start with `mode=--synthetic`. The final argument is one guest command. The relay prints a private socket path after the importer signals readiness.

```sh
mode=--synthetic
python3 crates/usb-tunnel/usb-tunnel-proxy/examples/vhci_probe/relay.py "$mode" -- \
  prlctl exec "$vm" "exec env -i HOME=$guest_dir PATH=/bin:/usr/bin timeout 175 $guest_dir/vhci_probe --import"
```

In a second Mac terminal, set `socket` to the printed absolute path and connect within 120 seconds. Synthetic mode sends a sample descriptor and serves reads without opening a physical USB device.

```sh
probe=crates/usb-tunnel/target/debug/examples/vhci_probe
"$probe" --synthetic "$socket" "$(id -u)"
```

Check `echo $?` immediately in **both terminals**. Both commands must exit 0 before proceeding. The relay requires traffic both ways and a successful guest exit. The guest checks that both replies match, each took at least 150 ms and the port was released. The Mac requires at least two completions and relay EOF.

For a physical run use only an approved, idle `1a86:55d3` CDC-ACM adapter. Close all consoles first. Capture and release can reset it. Set `PORT` to the eight lowercase hexadecimal digits of its macOS location ID, and `VID_HEX` and `PID_HEX` to the expected hexadecimal IDs without `0x`. Inspection checks for a unique match and policy approval without capture.

```sh
"$probe" --inspect "$PORT" "$VID_HEX" "$PID_HEX"
```

After successful inspection, rerun the first terminal's relay with `mode=--export`. Set `socket` to the new path. Only the physical Mac probe needs elevation on the host.

```sh
sudo "$probe" --export "$socket" "$(id -u)" "$PORT" "$VID_HEX" "$PID_HEX"
```

Again require both exits to be 0. Mac lease release must complete within two seconds. Check the native driver and idle serial nodes separately, then remove the staged guest binary and its temporary directory.

The gate accepts one configuration, one ACM control interface, one data interface and a unique Bulk IN endpoint. Local setup may select the sole configuration if needed. Only reconstructed GET_CONFIGURATION requests from the guest reach hardware. USB strings are stripped, but the guest sees the device model and temporary numeric bus route.

On macOS 26.7.2 ARM64 and Ubuntu 22.04.4 ARM64 (kernel `5.15.0-208`) in Parallels, the Mac probe and relay both exited 0 in each run. Synthetic reads took 199 and 219 ms. Physical reads took 207 and 209 ms with two corresponding completions on the Mac. The gate counted one denied control and one denied outbound request, which may describe the same transfer. It forwarded no serial data or line requests.

Guest VHCI release took 17 ms with all 16 ports free. Mac lease release took 49.886 ms. The native ACM driver and idle nodes returned. The lease timing excludes full OS recovery.

### Reproduce the CDC receive probe

Use a dedicated CDC-ACM device that can emit bytes during the test. Close all serial consoles. The [probe](../crates/usb-tunnel/usb-tunnel-proxy/examples/serial_probe.rs) requires policy `Allow`, only CDC control and data interfaces, one configuration, one ACM control interface and a unique Bulk IN endpoint. Capture temporarily displaces the native driver. Run only a trusted local build with the privileges needed for capture.

From the repository root, set `PORT` to the physical topology key, such as the eight lowercase hexadecimal digits of macOS `locationID` or the Linux bus and hub chain. Use hexadecimal `VID_HEX` and `PID_HEX` without a `0x` prefix. Check the match with `--inspect` before running the capture command.

```sh
cargo build --locked --manifest-path crates/usb-tunnel/Cargo.toml \
  --target-dir crates/usb-tunnel/target -p usb-tunnel-proxy --example serial_probe
probe=crates/usb-tunnel/target/debug/examples/serial_probe
"$probe" --inspect "$PORT" "$VID_HEX" "$PID_HEX"
sudo "$probe" --capture "$PORT" "$VID_HEX" "$PID_HEX" --listen-seconds 10
```

Capture preserves line coding by default. Append `--baud 1500000` only for a target using that speed and 8N1. The probe can select the device's sole configuration if needed. It sends no serial payload or DTR/RTS requests. It compares physical and cached descriptors, then waits for the first nonempty Bulk IN completion with read-ahead disabled. An idle timeout reports an error. Check driver reappearance separately after release. This path uses neither a network connection nor VHCI.

### Release qualification

Run ARM64 Parallels guests locally before pushing CI builds. Record OS, architecture, driver versions and whether a physical device was assigned. Test both directions, concurrent devices, one-click sharing, warning confirmation and blocked-device rejection, expired grants, session teardown, bootloader transitions, older peers, sustained video traffic and loss during outstanding I/O. Measure byte integrity, driver restoration and virtual-port removal on each supported OS and CPU. Keep simulation, compile, VM and physical-device evidence separate.
