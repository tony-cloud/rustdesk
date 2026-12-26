# tcdesk-host

`tcdesk-host` accepts up to two concurrent encrypted sessions on Linux,
including connections still logging in. New hosts allow direct UDP connections
and relay connections. Direct connections expose the host's IP address to
peers. Add `--relay-only` to `init` to disable direct connections.
You choose which services to enable at initialization. There is no GUI,
remote desktop, direct IP listener or local approval prompt.

The Debian package runs the systemd service as root by default. Running the
binary directly keeps the current user. **Enabling `--terminal` as root
gives anyone who can log in to the terminal a full root shell.**

## Install the Debian package

Keep an existing standalone host when installing the separate CLI. If the
1.5.12 CLI package owns the host, follow the [bundle migration](../docs/cli.md#upgrade-the-1512-debian-bundle) first.

Download `tcdesk-host-<version>-linux-<arch>.deb` for `x86_64`, `aarch64`,
`armv7` or `x86`. Run this command in a directory with just that host package.

```sh
sudo apt install ./tcdesk-host-*-linux-*.deb
```

For the standalone debhelper build, install the downloaded
`tcdesk-host_<version>_<architecture>.deb` or [KVM variant](../docs/cli.md#set-up-a-headless-linux-gateway)
instead.

A fresh installation enables `tcdesk-host.service` at boot and starts it
on systemd if `/etc/tcdesk-host/host.toml` already exists. Otherwise initialize
the host and start it as shown below.
For an unprivileged host, skip the root setup and follow
[Run as a regular user](#run-as-a-regular-user).

## Initialize the system service

Obtain the base64 public key from the administrator of your rendezvous server
(`hbbs`). Verify it through a trusted channel and save the public key alone
in `id_ed25519.pub`. The host pins this key to verify the server's signed
key exchange. Both the server and controller must support KX v1.

This example enables only file transfer. Replace the example server address.
Choose at least one of `--file-root DIR`, `--terminal`, `--forward IP:PORT`
or `--forward-udp IP:PORT` in the same `init` command.

```sh
sudo mkdir -m 700 /srv/tcdesk-transfers
sudo env XDG_CONFIG_HOME=/etc tcdesk-host init --server desk.example.org:21116 \
  --key "$(cat id_ed25519.pub)" --file-root /srv/tcdesk-transfers
sudo env XDG_CONFIG_HOME=/etc tcdesk-host id
sudo systemctl start tcdesk-host
sudo journalctl -u tcdesk-host -n 20
```

By default the host looks for the relay (`hbbr`) on the same hostname
and the next TCP port, here `21117`. If your deployment uses another relay,
pass `--relay HOST:PORT` to `init`. Use the endpoint advertised to controllers.
Allow outbound TCP to both servers.

`init` prompts for a unique random password of 16 to 128 bytes and prints
the new ID. It refuses to overwrite an existing configuration. Keep the
configuration file and its parent directory private to the account running
the host. The file contains the private identity key and password verifier.

`id` prints the saved ID. Wait for `Registered with the rendezvous server`
in the journal before connecting. To change the password, run the following
commands. Both `init` and `password` hide interactive input and also accept
one line on stdin.

```sh
sudo env XDG_CONFIG_HOME=/etc tcdesk-host password
sudo systemctl restart tcdesk-host
```

## Run as a regular user

Use the verified `id_ed25519.pub` described above and replace the example
server address. Run these commands without `sudo` as the account that should
own the host.
This creates a separate identity in
`${XDG_CONFIG_HOME:-$HOME/.config}/tcdesk-host/host.toml`.

```sh
mkdir -m 700 "$HOME/transfers"
tcdesk-host init --server desk.example.org:21116 \
  --key "$(cat id_ed25519.pub)" --file-root "$HOME/transfers"
tcdesk-host id
tcdesk-host run
```

`run` stays in the foreground. Stop it with Ctrl+C or SIGTERM. Run
`tcdesk-host password` under the same account and restart the host to
change its password.

## Connect from a controller

See the [CLI guide](https://github.com/tony-cloud/rustdesk/blob/tonycloud/web-policy-rkmpp-20261201/docs/cli.md) for controller examples and the
[optional KVM package](https://github.com/tony-cloud/rustdesk/blob/tonycloud/web-policy-rkmpp-20261201/docs/cli.md#set-up-a-headless-linux-gateway).

Configure the current desktop client with the same rendezvous server and
public key. Select the host by ID, choose a service from the peer menu and
enter the host password. OS login and managed credentials are unsupported.
Server permissions can further restrict enabled services.

- **Transfer file** requires `--file-root DIR`. The controller sees this
  directory as `/`. Use an existing directory owned by the host account,
  with mode `0700` and a canonical absolute path. It cannot be `/`, contain
  the configuration directory or sit inside it. For the root service,
  choose a path with root-owned parents protected against other users'
  writes. File access requires `/proc/self/fd`. You can list files, download
  regular files, create directories and upload under new names.
  Symlinks, multiply linked files, overwrites, renames and deletion are
  unsupported.
- **Terminal** requires `--terminal` and Linux 4.13 or newer. It starts
  `/bin/sh` as the service user. Anyone with terminal access can read the
  host configuration and use the account's filesystem and network access.
  The file root and tunnel allowlist do not restrict shell commands.
  Detached jobs can keep running after you close the terminal.
  From an interactive terminal on the configured controller, you can also
  run `tcdesk-cli terminal <ID>`, enter the password and type `exit` to
  disconnect.
- **TCP/UDP tunneling** requires a separate grant for each protocol and
  destination. Multiplexing is required. Raw forwarding and RDP are unsupported.

## Allow TCP and UDP services

At initialization, repeat `--forward IP:PORT` for TCP services and
`--forward-udp IP:PORT` for UDP services. Each grant requires an exact
loopback IP and a nonzero port, for example `127.0.0.1:8080` or
`[::1]:8080`. A blank remote host or `localhost` on the controller selects
`127.0.0.1`. A TCP grant alone cannot authorize UDP on the same port.

For a fresh gateway running a DNS service on loopback, use this command
instead of the file transfer example. `init` refuses to replace an existing
configuration.

```sh
sudo env XDG_CONFIG_HOME=/etc tcdesk-host init --server desk.example.org:21116 \
  --key "$(cat id_ed25519.pub)" --forward 127.0.0.1:53 --forward-udp 127.0.0.1:53
sudo systemctl start tcdesk-host
```

Build both peers from this revision for UDP. On the controller, replace
`123456789` with the gateway ID and choose a free local port.

```sh
tcdesk-cli forward 123456789 1053/tcp 127.0.0.1 53 1053/udp 127.0.0.1 53
```

Each forwarding window or `forward` command opens its own authenticated
session, separate from file transfer and remote desktop sessions. All
mappings in that window or command share the session. The gateway checks
each requested destination against its grants. A tunnel supports up to 32
active channels across TCP connections and UDP sources. Each UDP source
has its own channel per mapping, which closes after 60 seconds of inactivity.
UDP payloads can contain 0 to 65,507 bytes. Older TCP controllers such as
1.5.5 share a connection only within each mapping.

## Direct connections and relay

The gateway uses KCP over UDP for direct connections to all enabled services.
It opens a temporary UDP socket and needs UDP access to the rendezvous server
on its configured port and to the controller. The registration address and
peer address must both use IPv4 or both use IPv6. The gateway does not run
the desktop ICE negotiation. Both TCP and UDP services work over the relay.

Existing configurations keep their saved `direct_udp` setting. If the field
is absent, the host stays relay-only. Older scripts can still pass
`--direct-udp` to `init`. Do not combine it with `--relay-only` or repeat either flag.

For forwarding on private servers, the controller's Auto setting skips UDP
punching by default and allows relay. When `enable-udp-punch` is unset, `--transport udp`
opts in to punching for that forwarding session only and requires a direct
connection. An explicit disable, managed restriction, `disable-udp=Y`, proxy,
WebSocket or forced relay still blocks direct UDP.

## Build on Linux

Use Rust 1.90 and Cargo. From the repository root on Debian or Ubuntu,
install the native build dependencies and build the standalone workspace.

```sh
sudo apt-get install build-essential clang libclang-dev pkg-config libsodium-dev libzstd-dev libssl-dev
git submodule update --init libs/hbb_common
export SODIUM_USE_PKG_CONFIG=1 ZSTD_SYS_USE_PKG_CONFIG=1
cargo build --release --locked --manifest-path tcdesk-host/Cargo.toml
tcdesk-host/target/release/tcdesk-host --help
```

Put the release binary on your `PATH` for direct use. To build the systemd
package on amd64 or arm64, run the following from the same directory.

```sh
sudo apt-get install dpkg-dev binutils debhelper
tcdesk-host/packaging/build-deb.sh
```

The package is written to `tcdesk-host/target/debian/`.

## Check a 128 MB deployment

Treat 128 MB as a runtime test target. Build on a larger machine and test
the release binary on the intended system. Measure idle usage after
registration, then exercise two simultaneous sessions with representative
files, commands or tunnel traffic. Include shell children and leave room for
the OS and other services. Check peak memory and kernel OOM events before
deciding whether the workload fits. A process memory limit alone does not
simulate a whole machine with 128 MB of RAM.
