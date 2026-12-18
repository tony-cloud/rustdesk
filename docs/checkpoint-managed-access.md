# Managed access checkpoint

Upgrade every host built with the shared offline password. Client commit
`dbb5c058a` removed `MASTER_PASSWORD` from login and release builds. Older
binaries still accept the password they shipped with, even after a server upgrade.

## Enable access on one enrolled host

Serve the updated API and console over HTTPS. Back up the SQLite database,
`policy_ed25519` and `policy_device_password_key` together on protected storage.
Restore the original permissions (0600 for Unix keys). Console exports omit both
keys. Losing the password key blocks issuance, renewal and reveal.

Managed passwords start disabled. Start the installed host in the intended
desktop session, verify its ID and run one command as a local OS administrator.

- `TcDesk --policy enable-device-password` allows server administrators to reveal the password.
- `TcDesk --policy enable-device-password <tenant-guid>` also delegates reveal to administrators of that matching tenant. Supply its lowercase, hyphenated UUID.

Each enable rotates the password. The server derives a device-specific password,
seals it to the host key and signs the delivery. Sign in interactively and open
**Devices** over HTTPS to reveal it. The server audits successful reveals.
API keys and tenant membership alone grant no access.

The host accepts this password alongside its local password when permanent
passwords are allowed. Click-only approval still requires a click. Configured
2FA requires a fresh code even for trusted devices. Policy sync renews the
credential. An offline host may accept it after server revocation until the
next sync or signed expiry. The client caps validity at seven days. The server
issues leases for seven days minus five minutes to allow for clock differences.

Run `TcDesk --policy disable-device-password` before downgrading. It removes
local access even offline, then requests server removal. If delivery fails,
the server may retain the credential until expiry. See the
[managed service guide](tcdesk-managed-service.md) for identity changes.

## Interactive terminal

Build with `cargo build --release --bin rustdesk-cli`. In a terminal run
`target/release/rustdesk-cli terminal <RustDesk-ID>`. Enter the password or
press Enter for host approval. Type `exit` to disconnect. Use a desktop host
on 1.4.1 or later with terminal access enabled. The CLI opens a fresh shell
as the logged-in user. Use the app for persistent terminals. Configure custom
servers in the app first. ID connections require verified encryption. Direct
IP works only on confirmed, unencrypted loopback connections.

## Local verification and limits

On macOS, the encrypted tunnel regression reproduced a stall with 32 concurrent
HTTP clients. With `9213fdf02`, each completed two 64 KiB upload and reply
rounds. A TCP half-close still closes the entire channel. Keep the write side
open while awaiting replies.

Local checks covered client `c8e9fd681`, API `5c571fe` and console `b8cd5a0`.

- On macOS, 210 distinct library tests passed, including a route observer
  rerun outside the sandbox. Two strict server integration tests were ignored.
- All 17 server policy tests, the production console build and simulated
  dialog tests passed. Five synthetic proof and lease exchanges passed using
  private files instead of HTTP. They checked that the administrator and host
  got the same password, tenant restrictions, expiry, disable and replay.
- The test CLI connected to the RustDesk terminal service over loopback with
  simulated authentication. A temporary shell PTY passed resize, zstd output,
  exit status 27 and TTY restoration checks. Eleven mock PTY scenarios passed.

These checks did not include real enrollment, remote login or deployment.

## Regression surface

Compared with client `d34910623` and sibling server `17666a0`:

- Client `libs/base/src/managed_policy.rs`, `src/managed_policy/{mod,delivery}.rs`
  and `src/ipc.rs` carry consent, sync and host identity. `src/server/connection.rs`
  enforces login and 2FA. `src/port_forward_mux.rs` keeps tunnel reads moving
  during writes. `src/{client,lib}.rs` exposes the new terminal CLI.
- Client `.github/workflows/flutter-{build,tag}.yml` and
  `.github/scripts/promote_client_release.py` remove shared password handling.
  README and release, design, status and service docs describe these changes.
- Server `crates/api-server/src/policy.rs`, `crates/api-state/src/policy/{mod,protocol}.rs`,
  their tests and the database migration cover issuance, storage and reveal.
  Under `web/console/src`, `components/DevicesCard.vue`, `utilities/http.ts`
  and English and Chinese locales support the reveal dialog. Server
  `.gitignore` and `docs/deployment.md` cover local files and key handling.
