# TcDesk offline policy and release checkpoint

The released TcDesk 1.5.7 build 76 (`8a2d0a5af`) loaded the expected machine policy on initial startup and after three offline reboots. This run used synthetic, locally signed records in a stock Debian 12 arm64 guest under QEMU with HVF. It covered service startup and reported policy values. It did not exercise live enrollment, delivery of updates or revocations, a remote session, or the newer client changes below.

## Repeat the offline check

1. Use a disposable VM with the package dependencies installed. Stage the released arm64 DEB and three locally signed test records matching the revisions below. Disconnect all network adapters. Verify that `ip -br link` shows only loopback and `ip route get 192.0.2.1` fails on every boot.
2. Install the DEB with `dpkg -i` as root. Stop `tcdesk`, install revision 1 at `/etc/tcdesk/managed-policy.json` with mode `0644`, and start the service. Reboot once without changing the record.
3. Before each remaining reboot, stop the service and replace the record with the next revision. Use `systemctl reboot` and verify that `/proc/sys/kernel/random/boot_id` changes each time.
4. At initial startup and after each reboot, check `systemctl is-active tcdesk` and `tcdesk --policy status`. The service stayed active despite the failed HTTPS refresh. The stored signed snapshot matched the staged record, and the reported machine revision and last sync matched that record.

| Boot | Revision | State | allow-hide-cm | allow-auto-update | enable-keyboard |
| --- | --- | --- | --- | --- | --- |
| Initial and first reboot | 1 | Active | On | Off | Off |
| Second reboot | 2 | Active | Off | On | Off |
| Third reboot | 3 | Revoked | Absent | Absent | Absent |

Revision 3 returned an empty settings list. The tester staged that revocation locally before reboot. An offline host cannot receive a new server decision.

## Client changes since 1.5.7

- `783d9af9b` updates `flutter/lib/common/widgets/quality_monitor_settings.dart` and `quality_monitor_bar.dart` so the preview and session overlay use independent horizontal and vertical offsets. The labels live in `src/lang/*.rs`. See `flutter/test/quality_monitor_test.dart` and the [release guide](client-release.md#remote-desktop-connections-and-quality-monitor).
- `04d9a0f23` hides packaged API, ID and relay hosts in custom client diagnostics. The display paths span `flutter/lib/common.dart`, `flutter/lib/web/bridge.dart`, `src/{flutter_ffi,ui,ui_interface,ui_session_interface}.rs` and `src/ui/{ab,common,index}.tis`. See `flutter/test/account_password_login_test.dart`. Check display text separately from the addresses used to connect.

Flutter reported 255 passed and 2 skipped. The 16 focused Rust tests passed. Sciter coverage was compile-only.

## Production enrollment on 1.5.8 build 77

### Mac enrollment

The installed, signed TcDesk 1.5.8 build 77 (`285b0dd8d`) enrolled successfully without a client update. Three enabled registrations shared one UUID. Two belonged to the same team and one was unassigned. The original server rejected all duplicate UUIDs. Server `242ae3c` added verification and exposed the mixed assignment. For a mix of assigned and unassigned registrations, `5a1ea09` allows enrollment only if all assigned registrations belong to one team. All three registrations remained enabled. No peers or team assignments changed.

After the automatic request arrived, the operator independently matched the local TcDesk ID, the host public key fingerprint in **About** and the policy SHA-256 fingerprint before approving the request interactively. The server showed one active macOS enrollment with target, delivered and applied revisions of `10/10/10`. Two machine policy checks 40 seconds apart both reported active status, no errors, zero settings and zero unsupported settings. The Mac was not rebooted.

### Debian offline reboot and revocation

An isolated Debian 12 ARM64 VM with user approval ran the ARM64 DEB from CI run `50615981348`. After registration, an automatic request appeared under **Managed settings > Devices and groups > Known device > Load status**. The tester independently compared the full fingerprint on Linux with the pending request and [approved only the matching guest](tcdesk-managed-service.md#approve-automatic-enrollment).

Revision 5 was active with no overrides. Revision 6 enforced `show-monitors-toolbar=false` for the guest alone. The target, delivered and applied revisions all matched (`6/6/6`). After a full OS reboot with no network adapter, the effective value remained `false`. The signed snapshot, enrollment and `last_sync` were unchanged. The HTTPS refresh failed as expected. The guest reconnected successfully when networking returned.

The guest acknowledged revision 7 after the setting returned to **Inherit** with zero overrides, then acknowledged revocation at revision 8. The tester destroyed the VM, deleted only its peer record and verified its absence. The server retained the revocation and audit history.

## Server deployment and rollback

Both Linux amd64 production deployments used signed self-updates on the Development channel. Before each update, an isolated readiness check passed on the previous binary, the new binary and the previous binary again using the same SQLite database.

| Server build | Release run | CI run |
| --- | --- | --- |
| `242ae3cae192` | `50648986740` | `50648926313` |
| `v1.1.16-tony.3-dev.20261220171146.g5a1ea0910435` | `50655020301` | `50654975156` |

The final ZIP SHA-256 was `d132de490b0c7df4f0c7ccff28559b9bdcbbffbc498dd6987138efd6c42bd1a0`. At 128 seconds after the update, HTTPS readiness and version checks passed and TCP ports `21116` and `21117` accepted connections. The updater had `g242ae3cae192` ready for rollback.

On server build `5a1ea09`, the browser check for `227607a` confirmed that the default `Asia/Shanghai` zone displayed December 20 at 16:23:13 UTC as December 21 at 00:23:13 GMT+8. Users can select a time zone per browser. Exports and filters use UTC.

### Earlier deployment and database compatibility check

Production installed Linux amd64 `v1.1.16-tony.3-dev.20261220091203.g5fff10412634` through the existing Development channel's signed self-update. Release run `50606056785` built server commit `5fff104`. The ZIP SHA-256 was `984c53e41c142f5c16219fa550c9d58f9cda34162ab2998530db964d5fd34f4b`. All six server CI jobs passed in run `50606716725` on `d21ee94`, which only reformatted imports in `crates/api-server/src/policy.rs`.

After 135 seconds, the HTTPS readiness and version endpoints returned HTTP 200. Both `hbbs` and `hbbr` accepted TCP connections. The updater was idle with `v1.1.16-tony.2` available for rollback. The server still advertised client version 1.5.5.

Server startup now initializes `crates/api-server/db_v2/create/policy_bootstrap.sql` transactionally from `crates/api-state/src/database.rs`, outside SQLx migration history so the previous release can reopen the database. Initialization failure stops startup. Triggers clear stale approvals on peer deletion and manual ticket issuance or renewal. Regression tests live in `crates/api-state/src/policy/protocol/tests.rs`.

In an isolated x86_64 VM, `/readyz` passed on `v1.1.16-tony.2`, `g5fff10412634` and then `v1.1.16-tony.2` again using the same SQLite database. This tested manual binary replacement in the VM only.

## Mac upgrade from 1.5.8 to 1.5.9 build 78

Release run `50666165377` built `v1.5.9+78` from `12de8f774`. After promotion run `50676844195`, all 34 public packages matched `SHA256SUMS`. Both Intel and Apple silicon Mac builds carried G2 signatures and passed notarization. On the upgraded Apple silicon Mac, the installed app, service and CLI signatures matched the same G2 leaf certificate. The launchd jobs and GUI were running.

A comparison with the private pre-upgrade baseline confirmed that machine scope, authority, GUID, policy fingerprint, revision 10 and eight GUI preferences were unchanged. Two automatic refreshes completed 30 seconds apart without intervention. Production showed one active macOS enrollment at target, delivered and applied revisions `10/10/10`, with no pending enrollment request, restart or error.

Both versions had zero managed settings. This check did not test whether nonempty overrides survive an upgrade or whether policy persists through an offline Mac reboot.

## ID-only enrollment approval

Production deployed Linux amd64 server `v1.1.16-tony.3-dev.20261221063856.gbcd6de371f53` from `bcd6de3` (CI run `50744514382`, update build `50744608984`). The update SHA-256 was `0a43fcdeb44e4db573cd690f8bda904dca0083a694f940dfd1ce4c2c51997cb1`. Rolling back to `5a1ea09` may require fresh approval for new pending requests where multiple IDs share a GUID.

An isolated Rocket server over HTTPS exercised four approval flows. The new client (`eefd498a6`, `9d7bcd83e`) and 1.5.9 each enrolled with a single registration and with multiple IDs sharing a GUID. The server rejected an incorrect ID. All four approved clients applied `hide-tray=Y`. The test used a generated host identity in place of desktop IPC.

At 150 seconds after deployment, production passed HTTPS readiness and TCP checks and served the ID-only approval UI. The enrolled Mac running 1.5.9 synced normally three times. Its target, delivered and applied revisions remained `10/10/10`. No client was installed or newly enrolled in production.

## Mac upgrade to 1.5.10 build 79 on 2026-12-21

Candidate run `50784563951` (attempt 4) built `d09c05421`. Run `50817335021` promoted it to [TcDesk 1.5.10](https://github.com/tony-cloud/rustdesk/releases/tag/v1.5.10). All 34 package checksums matched GitHub's digests. G2 signature and notarization checks passed for the ARM64 and Intel apps, DMGs and CLIs.

On the Apple silicon Mac, the native updater installed the CI DMG over 1.5.9 build 78. The CLI also upgraded. The installed app passed Gatekeeper, stapled ticket validation and deep code signature verification.

With 1.5.9 simulated as the installed version, the 1.5.10 Rust updater queried the live API. The test captured the Flutter event containing the direct ARM64 DMG URL without running the Flutter UI. A GET returned HTTP 200 with a 32,281,585-byte binary attachment. Its SHA-256 matched the installed CI image (`6c359c868c1dfeeec501b9f47d132c454cec718010ef9e2bd0d20a7c6d3412f3`). Simulating 1.5.10 returned no update. The 1.5.9 client's update behavior remains unchanged.

Three automatic syncs completed without errors or renewed approval. The host GUID, enrollment, authority, policy fingerprint and revision 10 stayed unchanged. Production showed one device with target, delivered and acknowledged revisions of `10/10/10`. This upgrade tested an existing enrollment only.
