# Managed access checkpoint

Upgrade every host built with the shared offline password. Client commit
`dbb5c058a` removed `MASTER_PASSWORD` from login and release builds. Older
binaries still accept the password they shipped with, even after a server upgrade.

## Select the ID once (2026-12-21)

Production now serves the updated enrollment console. In **Device assignment
and enrollment**, choose the device, select its **TcDesk ID** once and review
the **Approve enrollment** confirmation. A verified request offers only the
verified ID. For a legacy request, check the ID and both fingerprint excerpts
against the same desktop through a trusted channel. Nothing needs to be typed
or pasted. We left the pending Windows request untouched because we could
not identify the desktop.

Client `7268a4515` supports a separate fleet password only when a device
administrator [authorizes it before the first automatic request](tcdesk-managed-service.md#authorize-a-fleet-password-before-enrollment)
and a system administrator confirms the password request during verified enrollment.
Legacy approval grants no password. The manual grant below remains available.

With client `1b34fdf00`, later signed settings apply without another
confirmation or manual sync. The service normally polls every 30 seconds.
Running desktop processes check the local record every five seconds.
Permissions apply on the next connection and settings marked `next-app-start`
take effect after restart. A status-only change may need a page refresh to
appear. A concurrent edit can still land between a fresh read and a save.
A separate bulk save that writes the entire settings map from a stale copy
can overwrite intervening edits.

### Deployment and checks

Production installed `v1.1.16-tony.3-dev.20261221073052.ge21990af6edd` via
signed self-update with `gbcd6de371f53` available for rollback. Server runs
were `50751745838` and `50751872901`. No newer client was installed or
published. The production Mac stayed active on 1.5.9 at revision 10 and its
last sync advanced five times.

- After one transient HTTP failure, ten production checks passed over 140
  seconds (07:49:51 to 07:52:11 UTC, December 21). The checks allowed one
  curl retry. TCP ports `21116` and `21117` also accepted connections.
- All 25 server policy tests passed. In an offline Linux QEMU guest, the
  previous build, updated build and previous build again each returned
  HTTP 200 against the same database. Production served byte-identical copies
  of all tested web assets. Ten Chrome fixture cases in zh-CN and en-US
  exercised selection without typing.
- Seven isolated macOS cases used a real Rocket server over loopback HTTPS,
  temporary credentials and simulated MDM, host IPC, storage and installation.
  A system administrator could read a preauthorized password. Wrong, missing
  or late policy and unauthorized roles did not grant access. Legacy requests
  with single and duplicate registrations enrolled without passwords. The
  cases also covered opt-out and withdrawal. Polling applied `hide-help-cards`
  in 29.9 seconds and a fresh process loaded the setting offline.
- On macOS, 35 policy tests, seven trusted-device tests, one IPC test and
  five widget tests passed. The Rust check with the Flutter feature and
  targeted widget analysis passed. An unrelated keyboard suite could not
  load the bridge and `google_fonts`. The fixtures left the Mac unchanged.
  Real MDM, a Mac reboot and the live client UI remain untested.

### Client CI on `1b34fdf00`

- Windows Server 2022 run `50753404681` passed all 33 `managed_policy::`
  tests. The temporary workflow branch was removed. The run did not enroll
  a real Windows host.
- Ubuntu 24.04 run `50753129934` used `native_quic=false`. The root package
  passed 368 tests with default features and 405 with DRM, with one DRM
  test ignored. Two additional feature suites each passed 21 tests.
- Web run `50753075635` passed 109 tests across 13 suites.

### Regression surface for this rollout

Client `b61a6bf5b..1b34fdf00` includes `7268a4515`.

- Under `src/managed_policy/`, `mod.rs`, `fleet.rs`, `delivery.rs`,
  `delivery/bootstrap.rs`, `delivery/bootstrap/host.rs` and
  `delivery/device_password.rs` check machine authorization, bind it to the
  first request and handle password delivery and withdrawal. The desktop
  shows the grant state in `flutter/lib/desktop/widgets/managed_enrollment.dart`
  using `src/lang/*.rs` (except `en.rs`).
- `src/managed_policy/{host,overlay}.rs` apply verified settings to running
  processes. `src/ipc.rs` routes enrollment to the user session and reads
  current host options before edits. `src/ui_interface.rs` and
  `src/trusted_devices/config.rs` preserve stored preferences during writes.
  `flutter/lib/desktop/pages/desktop_setting_page.dart` reflects policy
  changes in the open settings page.
- `flutter/test/managed_enrollment_test.dart` covers enrollment display.
  `docs/{client-release,tcdesk-managed-service}.md` describe rollout and consent.

Server `bcd6de3..e21990a` changed enrollment and the console.

- Under `crates/api-state/src/policy/`, `protocol/bootstrap.rs`,
  `protocol/legacy_selection.rs`, `protocol/password.rs` and `store.rs`
  validate the selected registration and restrict fleet password issuance
  to verified requests with matching authorization. `protocol/tests.rs`
  covers these rules.
- Under `web/console/src/`, `components/policy/{PolicyCard.vue,policy.ts}`
  and `i18n/locales/{en-US,zh-CN}/policy.ts` provide the ID picker and
  confirmation details. `docs/deployment.md` describes the approval procedure.

## Enable access on one enrolled host

Serve the updated API and console over HTTPS. Back up the SQLite database,
`policy_ed25519` and `policy_device_password_key` together on protected storage.
Restore the original permissions (0600 for Unix keys). Console exports omit both
keys. Losing the password key blocks issuance, renewal and reveal.

For an explicit manual grant, start the installed host in the intended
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
