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

TcDesk 1.5.8 build 77 (`285b0dd8d`) was tested against the production `v1.1.16-tony.3-dev` server. On the Mac, the signed client was installed and the background service was running, but enrollment kept retrying. The **Devices** page showed four records with the same hostname, while **Known device** showed two. The picker groups records with identical UUIDs. The interface does not show which records share a UUID, so a collision remains an unconfirmed explanation for the retries. No Mac request was approved.

An isolated Debian 12 ARM64 VM with user approval ran the ARM64 DEB from CI run `50615981348`. After registration, an automatic request appeared under **Managed settings > Devices and groups > Known device > Load status**. The tester independently compared the full fingerprint on Linux with the pending request and [approved only the matching guest](tcdesk-managed-service.md#approve-automatic-enrollment).

Revision 5 was active with no overrides. Revision 6 enforced `show-monitors-toolbar=false` for the guest alone. The target, delivered and applied revisions all matched (`6/6/6`). After a full OS reboot with no network adapter, the effective value remained `false`. The signed snapshot, enrollment and `last_sync` were unchanged. The HTTPS refresh failed as expected. The guest reconnected successfully when networking returned.

The guest acknowledged revision 7 after the setting returned to **Inherit** with zero overrides, then acknowledged revocation at revision 8. The tester destroyed the VM, deleted only its peer record and verified its absence. The server retained the revocation and audit history.

## Server deployment and rollback

Production installed Linux amd64 `v1.1.16-tony.3-dev.20261220091203.g5fff10412634` through the existing Development channel's signed self-update. Release run `50606056785` built server commit `5fff104`. The ZIP SHA-256 was `984c53e41c142f5c16219fa550c9d58f9cda34162ab2998530db964d5fd34f4b`. All six server CI jobs passed in run `50606716725` on `d21ee94`, which only reformatted imports in `crates/api-server/src/policy.rs`.

After 135 seconds, the HTTPS readiness and version endpoints returned HTTP 200. Both `hbbs` and `hbbr` accepted TCP connections. The updater was idle with `v1.1.16-tony.2` available for rollback. The server still advertised client version 1.5.5.

Server startup now initializes `crates/api-server/db_v2/create/policy_bootstrap.sql` transactionally from `crates/api-state/src/database.rs`, outside SQLx migration history so the previous release can reopen the database. Initialization failure stops startup. Triggers clear stale approvals on peer deletion and manual ticket issuance or renewal. Regression tests live in `crates/api-state/src/policy/protocol/tests.rs`.

In an isolated x86_64 VM, `/readyz` passed on `v1.1.16-tony.2`, the deployed build and then `v1.1.16-tony.2` again using the same SQLite database. This tested manual binary replacement. Production stayed on the new build.
