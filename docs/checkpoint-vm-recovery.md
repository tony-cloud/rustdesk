# TcDesk VM recovery checkpoint, 2026-12-21 UTC

Production received the server update. The client changes stayed on the development branch. The installed Mac remained on 1.5.9. No production VM was cloned and no production enrollment changed.

## Production rollout and rollback

The signed Linux amd64 self-update installed `v1.1.16-tony.3-dev.20261221090852.g0aa9e764add1`. Its SHA-256 was `7babd0bebfa62e98c9b42bd7f190ff9e89909ec74cbc2fc86138f5b5727e4f10`. The rollback revision was `e21990af6edd`. Server run `50766597326` passed six checks. Release run `50766761517` produced the update.

An offline QEMU rehearsal opened the same database with the old server, the update and the old server again. Readiness returned HTTP 200 at each step. This established that the old version could reopen the database. Reconcile any later enrollment decisions before rolling back.

All 14 production samples from 09:40:42 to 09:42:57 UTC passed readiness, version and port checks on 21116 and 21117. The installed Mac client (1.5.9) advanced its last sync and kept revision 10. Browser fixtures in zh-CN and en-US covered the request ID, role restrictions, actions and expiry. The public JavaScript matched the normalized hashes. The main stylesheet differed, so the fixture checks do not establish an exact production UI match.

## Isolated VM results

All three runs passed with the Debian x86_64 client from build `50769175811` (`8f1bf1e8e`) in QEMU. The first prepared VM had failed its initial identity handshake. That commit bound host IPC before service authentication. The tests used an isolated Rocket API with matching server source and schemas. The harness simulated an active seat through `loginctl` and copied real guest hbbs peer rows into the disposable API database.

- Losing only the policy key triggered automatic recovery. Losing both keys required administrator approval even after the previous lease expired. The device kept its UUID.
- Running copies together triggered a conflict. Running `--register-as-new` on the isolated copy gave it an independent ID.
- Two guests from one `--prepare-image` template shared the OS machine ID. Their TcDesk IDs, UUIDs and keys differed and survived reboot. Approving A left B pending. Separate policies for `hide-help-cards` and `enable-confirm-closing-tabs` took effect only on their respective guests. A powered-off move and restoration of an earlier snapshot each preserved enrollment.

Only redacted guest logs were retained. The test credentials and VM disks were removed.

## Automated and platform checks

The server passed 33 policy and database reopen tests and seven socket tests. On macOS, 42 policy tests, four Unix tests and the Flutter library check passed. Six widget tests passed. Existing Dart formatting differences were outside this change.

Ubuntu 24.04 run `50770695463` passed on attempt 2 at unchanged revision `8f1bf1e8e` with `native_quic=false`. An `hbb_common` namespace test failed on the first attempt and passed on retry. Across the four configurations, 1,066 test executions passed and three were ignored. The passing counts were 611 workspace, 413 DRM and DRM wake, 21 scrap DRM and 21 Unix clipboard.

Windows Server 2022 x64 run `50771809606` passed 50 policy tests with Rust 1.75 at `adb29f077`. On a disposable installation, the executable's `--prepare-image` and `--register-as-new` commands cleaned profiles, retained deployment options and wrote the preparation marker. Startup was blocked before service initialization. The test did not start the service. The subsequent IPC fix in `8f1bf1e8e` affected Unix only.

## Operating limits

Keep the original powered off during a move. Recovery requires the same guest GUID and platform. A changed GUID needs a new identity. Copies can share keys, and leases cannot distinguish offline copies. Check VM power states and compare the requesting VM's recovery ID with the console. Allow 90 seconds and another poll after restart. A confirmed conflict requires an administrator decision. Replacement revokes old password grants. Console decisions cannot erase a remote copy.

Keep the requesting service running until it collects the approved replacement. If it restarts after approval but before collection, it can lose access to that approval and need operator assistance.

Both [image commands](tcdesk-managed-service.md#prepare-an-image-or-register-a-copy) erase local identity and settings. Use a backed-up, stopped, isolated installation with default local profiles and no preset password. Capture before the first service restart. Fresh identity creation depends on the preparation marker. Unmarked installations keep the existing UUID fallback. Cleanup covers only the documented profile paths.

[Upgrade hbbs, API and console together](client-release.md#vm-images-and-recovery) and preserve the authority and signing key. An older server can continue legacy sync without advertising instance tracking in its signed challenge. Older clients and manual sync cannot establish instance ownership. Older builds may ignore the marker or reject newer records. Keep old snapshots offline until enrollment decisions have been reconciled.

## Regression surface

Client `a3d107014..8f1bf1e8e` (76 files) changed these paths.

- `src/{cli_admin,core_main,lib}.rs` expose the administrator commands and connect startup to preparation. `src/managed_policy/{image,image/unix,image/windows}.rs` reset supported profiles and seed fresh identities. `src/server.rs` initializes the prepared host and binds IPC before the first identity sync.
- `src/{common,hbbs_http/sync,rendezvous_mediator,server/connection,ui_interface}.rs` use the same prepared UUID for registration, sync, connections and display while preserving the fallback for existing hosts.
- `libs/base/src/managed_policy.rs` defines the shared protocol fields. Under `src/managed_policy/`, `{mod,store,delivery}.rs` and `delivery/{bootstrap,bootstrap/host,recovery}.rs` persist recovery state, negotiate tracking and prove host ownership during enrollment and sync.
- `flutter/lib/desktop/widgets/managed_enrollment.dart` and `src/lang/*.rs` show recovery progress, decisions and a copyable request ID. `flutter/test/managed_enrollment_test.dart` checks that UI.
- `docs/{client-release,tcdesk-managed-service}.md` document deployment order, rollback and destructive local operations.

Server `e21990a..0aa9e76` (18 files) changed these paths.

- `crates/api-server/db_v2/create/policy_bootstrap.sql` stores recovery records. `crates/api-server/src/policy.rs` exposes recovery and decision routes. Under `crates/api-state/src/policy/`, `{mod,protocol,store}.rs` and `protocol/{bootstrap,recovery}.rs` verify host bindings and arbitrate instance leases. `protocol/{tests,recovery_tests}.rs` cover those decisions and database reopen behavior.
- `src/{database,peer,rendezvous_server}.rs` protect registration and active routes during conflicts and approved replacements. `tests/rendezvous_signaling/mod.rs` covers socket behavior.
- Under `web/console/src/`, `components/policy/{PolicyCard.vue,policy.ts}` and `i18n/locales/{en-US,zh-CN}/policy.ts` let administrators identify the requesting VM and resolve conflicts. `docs/deployment.md` describes the server rollout and operator checks.
