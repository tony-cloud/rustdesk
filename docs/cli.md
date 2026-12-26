# TcDesk command line

Use a native `tcdesk-cli` build from this revision on macOS, Windows or Linux.
See [release packaging](client-release.md#interactive-terminal) for archive names
and dependencies. Check `--help` before using these examples. Published 1.5.5
binaries predate the expanded command set.

On macOS or Linux, run `./tcdesk-cli --help` in a terminal. On Windows, run
`.\tcdesk-cli.exe --help` in PowerShell. The examples assume the executable
is on PATH. Use Command Prompt for binary redirection on Windows to avoid text
conversion. Replace `123456789` with the remote ID.

## Migrate from rustdesk-cli

Use `cargo build --release --bin tcdesk-cli` and update scripts to call
`tcdesk-cli` with the same arguments. Cargo still accepts `--bin rustdesk-cli`.
The Linux DEB, Linux tarball and macOS ZIP also provide a `rustdesk-cli` alias.
On Windows, rename the downloaded EXE to `rustdesk-cli.exe` if a script still
expects that name.

## Upgrade the 1.5.12 Debian bundle

Check ownership with `dpkg-query -S /usr/bin/tcdesk-host`. If a standalone
`tcdesk-host` package owns the binary, keep that package, including any KVM
variant. Install the new CLI independently.

If the installed `tcdesk-cli` owns the host binary or service unit, the new
CLI package refuses the upgrade before unpacking. Use `./tcdesk-cli` from
the Linux tarball until you can schedule downtime. Removing the old bundle
can disconnect you. Arrange and test another way to reach the machine first.

If you never initialized the bundled host and only need the CLI, run
`sudo apt remove tcdesk-cli` without purging it, then go to step 5.
You can skip host installation and configuration.

1. Record `systemctl is-enabled tcdesk-host` and `systemctl is-active tcdesk-host`.
   Back up `/etc/tcdesk-host/` in a root-only location, preserving ownership
   and permissions. The configuration holds the host identity and secrets.
2. During maintenance, stop the service with `sudo systemctl stop tcdesk-host`.
   Move `/etc/tcdesk-host/host.toml` to a separate root-only location. Keep
   it out of the live path during installation because a fresh host package
   can start a configured service immediately.
3. Run `sudo apt remove tcdesk-cli` without purging it. If you still need
   the host, install **one** [host package](#set-up-a-headless-linux-gateway),
   standard or KVM. Otherwise go to step 5.
4. Restore the previous boot setting with `sudo systemctl enable tcdesk-host`
   or `sudo systemctl disable tcdesk-host`. Restore `/etc/tcdesk-host/host.toml`
   with its original ownership and permissions. Skip `init` to keep the host
   identity. Run `sudo systemctl start tcdesk-host` only if it was running.
   Recheck both states and verify access if the host was running.
5. Install the [CLI DEB](client-release.md#interactive-terminal) and run
   `tcdesk-cli --help`.

## Choose a profile

By default the CLI uses the desktop configuration. Put `--profile NAME` first
on every command to keep settings and account data separate. Names accept 1 to
32 ASCII letters or digits and ignore case. For a private server, verify its
base64 public key with the administrator and replace `PUBLIC_KEY` below.
Keep `host` first. Named profiles require an explicit `api=https://HOST` for
account login. You can omit it for host connections. The relay is optional.
Only named profiles accept `--config`. Once set, the host and public key
are fixed. Choose a new profile name to change either. To update the API or
relay, log out and repeat `--config` with the same host and key. Omitting
the API or relay clears that field.

```sh
tcdesk-cli --version
tcdesk-cli --build-date
tcdesk-cli --profile lab --config 'host=desk.example.org:21116,key=PUBLIC_KEY,api=https://api.example.org,relay=desk.example.org:21117'
tcdesk-cli --profile lab --option custom-rendezvous-server
tcdesk-cli --profile lab --option api-server
tcdesk-cli --profile lab --option relay-server
tcdesk-cli --profile lab --get-id
```

`--get-id` reports the local ID. The three `--option` examples read the
named profile. Use the installed desktop application as an administrator to
inspect desktop settings. Managed settings can restrict these commands.

## Sign in and find a host

```sh
tcdesk-cli --profile lab account login
tcdesk-cli --profile lab account status
tcdesk-cli --profile lab discover
tcdesk-cli --profile lab wol 123456789
tcdesk-cli --profile lab account logout
```

Account login requires an interactive terminal and HTTPS. Check the displayed
server before entering your username, password and any requested email or
authenticator code. Status checks only for a locally saved session. If an
older named profile lacks a verified account issuer, run `account logout`
in that profile and sign in again. Logout clears the local account session
and cached address book and group data even when it reports that server
revocation could not be confirmed.

Signed-in CLI sessions, including `terminal`, require verified WebSocket TLS
or a v1 rendezvous key exchange to send the account token. TCP servers that
support only v0 cannot handle these sessions.

Run `discover` while the peer is online to print LAN IDs and cache addresses.
`wol` uses a cached MAC address in the same profile. Enable Wake-on-LAN on the
target. Successful transmission does not confirm the target woke up.

## Choose how to sign in to a host

Without a credential flag, the CLI tries [automatic managed login](managed-access-operations.md#connect-with-a-signed-in-account)
for a supported peer ID when signed in to the matching server. This requires
online authorization as a system administrator, an approved tenant administrator
or a verified device owner. It creates no remembered credential. If unavailable,
enter the host password or press Enter to request desktop approval. A headless
gateway requires its password.

Both flags below skip automatic managed login. Put one before `files`,
`terminal`, `forward`, `camera` or `kvm`. Use a plain ID and a verified
encrypted connection. Configure a named profile’s host and public key first.

```sh
tcdesk-cli --remember files 123456789 list
tcdesk-cli --saved files 123456789 list
tcdesk-cli --profile lab --remember terminal 123456789
tcdesk-cli --profile lab --saved terminal 123456789
```

- `--remember` prompts for a nonempty password and any required 2FA code.
  It requests a token after an eligible password login. Check the destination
  and keep the [forget reference](managed-access-operations.md#cli) printed
  on standard error. A successful login alone does not confirm saving.
- `--saved` uses only a remembered token for the matching destination and
  connection mode. It stops without prompting if the token is unavailable
  or rejected, or if approval or 2FA is required. To reuse a desktop device
  token, use the same OS user and application identity and omit `--profile`.

Keep a controlling terminal for interactive prompts, including 2FA.
When stdin is redirected, prompts read from `/dev/tty` or `CONIN$`.

## Connect over an encrypted LAN

On the installed desktop host, an OS administrator can enable a separate TCP
listener by setting `secure-direct-access-port` to an unused port different
from the legacy direct port. For example, run the installed application with
`tcdesk --option secure-direct-access-port 21128`. Clear the option to turn
it off. This leaves legacy direct access unchanged. Restrict the port to
trusted networks.

Enter `lan:192.168.1.8:21128` in the desktop ID field or use a LAN target
with any of the five CLI commands above. Substitute the host’s LAN address
and configured port. Quote bracketed IPv6 addresses in the shell.

```sh
tcdesk-cli terminal lan:192.168.1.8:21128
tcdesk-cli files 'lan:[fd00::8]:21128' list
```

On first use, check the endpoint, host ID and fingerprint. Compare them with
a trusted record if available. As with SSH, trusting an unknown key on first
use cannot detect an impostor already on the connection. Type `yes` at the
console or choose **Trust and connect** to save the identity for that endpoint.
Enter the password manually or request approval. LAN connections skip automatic
account login and saved credentials, reject both credential flags and never
fall back to plaintext.

A changed ID or key stops the connection. Investigate before resetting trust.
After confirming the change, run `tcdesk-cli forget lan:192.168.1.8:21128`
in the same profile or choose **Forget fingerprint** in the desktop warning.
Reconnect and check the new fingerprint.

## Connect to a shell

Run the desktop host on macOS or Windows with terminal access enabled
(version 1.4.1 or later). Windows hosts require ConPTY (Windows 10 version
1809 or newer) and a signed-in console user for this session. The CLI opens
a fresh shell without requesting administrator access, OS login or persistence.

```sh
tcdesk-cli --profile lab terminal 123456789
tcdesk-cli --profile lab terminal 127.0.0.1:21118
```

Keep stdin and stdout attached to the terminal. Type `exit` to disconnect.
The second example requires direct access on a local host, no proxy and
explicit confirmation of unencrypted loopback traffic. For remote connections
use a plain ID or an encrypted LAN target.

## Transfer files

Enable file transfer on the host. Relative remote paths
start at the directory returned by `list`. On a gateway this is the configured
file root. Use a new destination for each file or directory transfer.

```sh
tcdesk-cli --profile lab files 123456789 list
tcdesk-cli --profile lab files 123456789 mkdir incoming
tcdesk-cli --profile lab files 123456789 put report.txt incoming/report.txt
tcdesk-cli --profile lab files 123456789 list incoming
tcdesk-cli --profile lab files 123456789 get incoming/report.txt copy.txt
tcdesk-cli --profile lab files 123456789 rename incoming/report.txt old.txt
tcdesk-cli --profile lab files 123456789 remove incoming/old.txt
```

Listings are JSON on stdout. Progress goes to stderr. Transfers reject links
and overwrites. On supporting desktop hosts, `rename` takes a new basename
and `remove` deletes a file or empty directory. The gateway rejects both.

## Forward TCP and UDP ports

Enable tunneling on the host. Use a host from this revision for UDP.
Repeat the three mapping arguments for up to 256 services. For more than
one mapping, the host must support multiple targets per session.

```text
tcdesk-cli forward ID [--transport auto|tcp|udp] LOCAL[/tcp|/udp] HOST PORT ...
```

```sh
tcdesk-cli --profile lab forward 123456789 18080 127.0.0.1 8080 18443 127.0.0.1 8443
tcdesk-cli --profile lab --saved forward 123456789 --transport tcp 1053/tcp 127.0.0.1 53 1053/udp 127.0.0.1 53
```

The first command listens on TCP ports 18080 and 18443 on the controller's
`127.0.0.1`. TCP is the default when you omit the suffix. The second command
uses a remembered token and listens on port 1053 for both TCP and UDP.
Each protocol can use a local port once. Both mappings reach port 53 on
the host's loopback interface. Stop the command with Ctrl+C.

Each forwarding window or `forward` command opens its own authenticated,
encrypted session, separate from file transfer and remote desktop sessions.
All mappings in that window or command share the session. The host must
support multiplexing and authorize each requested protocol, host and port.
Each UDP source address and port pair gets a separate channel per mapping.
UDP channels expire after 60 seconds of inactivity. Datagram boundaries are
preserved, including empty datagrams. The maximum payload is 65,507 bytes.

`--transport` chooses how the session travels between peers. Either transport
can carry both TCP and UDP services. Omit it to use the peer's saved setting.

- `auto` uses the desktop client's usual connection race and relay fallback.
- `tcp` allows direct TCP and TCP relay connections.
- `udp` requires a direct connection using KCP, the desktop client's
  standard transport over UDP. Use a peer ID. If punching fails, the command
  stops without falling back to TCP or relay. IPv6 punching also requires
  `enable-ipv6-punch` and peer support. Rendezvous signaling still uses TCP.
  QUIC is not used.

On private servers, `auto` skips UDP punching by default. If
`enable-udp-punch` is unset, choosing `--transport udp` or selecting UDP
for the peer enables punching for that forwarding session only. An explicit
disable, managed restriction, `disable-udp=Y`, proxy, WebSocket or forced
relay still blocks direct UDP.

In the desktop tunneling window, select TCP or UDP for each mapping.
The separate **Next connection** setting chooses the session transport.
Reopen the window to apply it or request authorization for a changed set
of destinations.

## Stream a camera or hardware KVM

Enable camera access on the host. For hardware KVM, connect to the gateway's
ID. Redirect stdout to a fresh file or a binary-safe player pipe.

```sh
tcdesk-cli --profile lab camera 123456789 > camera.bin
tcdesk-cli --profile lab kvm 123456789 > view.bin
tcdesk-cli --profile lab kvm 123456789 --input > control.bin
```

The CLI writes encoded video only, in IVF for VP8/VP9 or Annex B for
H.264/H.265. Read the codec, dimensions and status on stderr. If the codec
changes, reconnect and start a new file. Stop a view-only stream with Ctrl+C.

KVM defaults to viewing. Control requires `--input`, host keyboard/mouse
permission, live capture, a ready serial adapter and the exclusive control
lease. If control is unavailable, reconnect without `--input` to watch.
Wait for `KVM input ready`, then send one newline-terminated command per line
on stdin (128 bytes maximum including the newline). For example, these commands
move the pointer, click, type the USB A key, scroll and disconnect.

```text
move 100 80
button down left 100 80
button up left 100 80
relative 10 -5
key down 0x04
key up 0x04
wheel 1
release
quit
```

Use zero-based video pixels inside the frame and `left`, `middle` or `right`.
Relative deltas range from -1016 to 1016 per axis. Wheel steps range from
-127 to 127 excluding zero. Keys take USB HID keyboard usage IDs in decimal
or hexadecimal (0x04 through 0xA4, 0xB0 through 0xDD, 0xE0 through 0xE7).
`release` releases held input. Both `quit` and stdin EOF end a control session.
View-only streams ignore stdin.

## Set up a headless Linux gateway

Debian and Ubuntu releases provide two independent packages for `x86_64`,
`aarch64`, `armv7` and `x86`. Neither requires a GUI.

- `tcdesk-cli-<version>-linux-<arch>.deb` installs the controller only.
  It leaves standalone hosts and their services alone.
- `tcdesk-host-<version>-linux-<arch>.deb` installs the headless service for
  file transfer, console access and optional port forwarding. For hardware
  KVM, use the separate KVM build below instead.

Follow the [gateway setup](../tcdesk-host/README.md) for initialization,
password setup and server key pinning. Choose services together at initialization.
For example, add `--terminal --forward 127.0.0.1:8080 --forward 127.0.0.1:8443`
to the file service example only if you need those privileges. A terminal
runs as the service account, root by default, outside file and tunnel limits.

For the port 1053 example above, include both `--forward 127.0.0.1:53` and
`--forward-udp 127.0.0.1:53` at initialization. New hosts allow direct KCP
connections over UDP, which expose the gateway's IP address to peers.
Add `--relay-only` to `init` to disable direct connections. UDP services
also work over the relay. Existing configurations keep their transport settings.

For KVM, follow the [Linux build prerequisites](../tcdesk-host/README.md#build-on-linux)
including packaging tools and environment variables. From the repository root,
build the separate amd64 or arm64 package on the matching architecture.

```sh
sudo apt-get install libavcodec-dev libavutil-dev libswscale-dev
cargo build --release --locked --manifest-path tcdesk-host/Cargo.toml --features kvm
tcdesk-host/packaging/build-deb.sh
sudo apt install --reinstall ./tcdesk-host/target/debian/tcdesk-host-kvm_*_"$(dpkg --print-architecture)".deb
```

Select exactly one file. Both variants use the same Debian package name
and version. Use `--reinstall` to switch variants at the same version.
Configure the [hardware profile](design-hardware-kvm.md) at
`/etc/tcdesk/hardware-kvm.toml`. Verify the capture device, serial pairing
and CH9329 protocol mode before enabling it. Give the service account access
to both devices. No desktop or `DISPLAY` is required.

For a fresh system service, use the verified public key file from gateway setup.

```sh
sudo env XDG_CONFIG_HOME=/etc tcdesk-host init --server desk.example.org:21116 --key "$(cat id_ed25519.pub)" --kvm
sudo systemctl start tcdesk-host
```

Add `--kvm-input` alongside `--kvm` at initialization to permit control.
Installing the KVM binary alone leaves access disabled. `init` refuses to
replace an existing identity.

CPU encoding requires FFmpeg with `libvpx-vp9`. Rockchip acceleration requires
board FFmpeg libraries with RKMPP encoders, compatible drivers and device
access. The gateway tries permitted H.264 and HEVC RKMPP encoders, V4L2 M2M
H.264, then software VP9. Check the service log for the encoder actually used.
The first viewer's decoder capabilities constrain the shared encoder. Later
viewers must decode the active stream. Support VP9 for software fallback.
Verify capture, input and memory on the target board. Regular host measurements
at 128 MiB do not cover KVM.

## Manage desktop policy

`tcdesk-cli --policy status` prints a JSON summary for the CLI's own scope
only. It also works with a named profile.

For machine policy on Windows or Linux, run the installed desktop executable
(`TcDesk.exe` on Windows, `tcdesk` on Linux) as an OS administrator. These
are individual examples. Enrollment and device password actions change
machine settings. Use your own authority and supply a tenant GUID after
`enable-device-password` if required. See the [managed service guide](tcdesk-managed-service.md).

```sh
tcdesk --policy status
tcdesk --policy identity
tcdesk --policy enroll https://policy.example.org
tcdesk --policy sync
tcdesk --policy enable-device-password
tcdesk --policy disable-device-password
tcdesk --policy unenroll
```
