# Native QUIC checkpoint, 2026-12-18

Files recovery is opt-in. Desktop stays on Base. The [December 7 results](checkpoint-quic-20261207.md) describe earlier loopback tests and an app build. They do not establish which features a deployed service runs or whether an installed app recovered a session.

## Enabling Files recovery

1. Build the native macOS Flutter client with `flutter,transport-v1`. Install the app and set `TCDESK_QUIC_RECOVERY=files` in both the host and viewer process environments before launch. Restart both after changing the setting. Each process caches the decision.
2. Provision the Transport V1 profile with a valid CA. Both peers need an eligible native route to the relay and live authority watches covering the installed app, console and applicable settings. The viewer also needs its Files sender ready.
3. Run HBBS and HBBR with valid listener profiles selected by `HBBS_TRANSPORT_V1_CONFIG` and `HBBR_TRANSPORT_V1_CONFIG`, respectively. Server builds include Transport V1 starting with `bfe3b77`. Unset variables leave the listeners off. Invalid configured profiles can prevent startup. Scoped selection requires `967c385` or equivalent support.

HBBS advertises `0x0f` including selection and purpose scoping. The host signs one registration for Desktop and Files with `0x21`. HBBS verifies those bytes, then applies the requested purpose before comparing the host and viewer offers. Only Files can select Recovery on this registration. Tickets represent Base (`0x01`, selection omitted) or Recovery (`0x11`). The host-only value `0x21` is invalid in a ticket or viewer offer.

An older `0x07` service, a Base peer or an unavailable recovery route leaves an otherwise eligible session on Base. Base still requires valid policy and authentication. A policy change can leave an old host advertisement visible until registration refreshes. The host checks authority again at redemption. An expired grant or failed authorization stops admission. A signed Recovery ticket cannot be downgraded in place.

Windows now has a [native route observer](../src/platform/transport_v1/windows.rs). The installed Files opt-in remains macOS-only. Desktop recovery, physical network roaming and on-screen recovery in a signed installation remain unqualified for general use.

## Verification

- All 17 changed Rust source files at client `664703a5c` matched the macOS arm64 test profile. The profile and checked-in native lock shared SHA-256 `d8bd3e6458f9d4d632001caa0374a8807e8dca876986928f13298e9aab975bf1`. With Rust 1.90 and `flutter,transport-v1`, 130 tests passed, none failed and two were ignored. The Flutter-only `cargo check` also passed.
- Server checks passed for 17 transport tests and four update builder tests. Linux amd64 and arm64 smoke checks passed for the version-override CI build at `bfe3b77`. That build predates scoped selection.
- At server `17666a0` the production console built, 24 updater tests passed and both admin API tests passed, including the unavailable updater response (HTTP 503). The standalone TypeScript 7 checker rejected the existing tsconfig before checking source files.
- At client `6a770422f` the [strict fixture](../tools/native-quic-profile/server-fixture/README.md) built against server `967c385` and its HBB submodule `c8682e8`. The [session driver](../tools/native-quic-profile/native-session.md) substitutes a disposable executable for installed identity. Its UDP interruption cases check the negotiated profile, session continuity, matching transfers and close or revocation.
- The separately invoked Desktop test passed in 26.22 s. It used a Desktop-only `0x11` test registration on the `0x0f` service and encoded synthetic frames with VP8. During a 10.979 s host UDP outage the proxy dropped 21 outgoing and 16 incoming datagrams. Both original legs survived with zero refresh requests. The source port migrated from 60655 to 55849. Revocation closed the host in 0.10 ms and the viewer observed closure in 2.09 ms. The test captured no personal desktop and did not verify on-screen presentation.
- [Server CI run 50210382593](https://github.com/tony-cloud/rustdesk-server/actions/runs/50210382593) passed for Linux amd64 and arm64 with version override `v1.1.16-tony.2-dev.20261218023349.g17666a0b5401`. The Linux amd64 bundle measured 17,325,753 bytes with SHA-256 `369ee76a9056b344ad6a23a5e710c5e8c8941c314c8fbdf6928f1d10d5ff7177`. Its Ed25519 signature verified against the shipped trust key and all file sizes and hashes matched.

### Production deployment

The operator uploaded the verified Linux amd64 Development ZIP once through self-update. After a full reload the console showed `v1.1.16-tony.2-dev.20261218023349.g17666a0b5401` running, the updater idle and `gd7a34f78c5fa` available for rollback. The reported platform was `linux / x86_64`, target `linux-amd64`, package `rustdesk-server-update-linux-amd64.zip`. No settings changed.

The public version endpoint still reported the new build over verified TLS at 159 seconds, past the 120-second watchdog window. `/readyz` returned HTTP 200 with `ok`. The standard TCP rendezvous and relay ports both accepted connections. These checks confirm deployment and legacy TCP reachability. Live Transport V1 WSS, QUIC listener profiles, enrollment and an installed client session remain unverified.

### Files recovery over loopback QUIC

Both runs used a mixed Desktop and Files registration. Each required both endpoints to prove recovery within the same deadline. Each endpoint recorded one disruption and one recovery in round 1, with zero reconnects. Contents and SHA-256 matched for each 524,307-byte download and 393,247-byte upload.

| Case | Host UDP outage | Dropped outbound / inbound | Viewer / connection manager teardown | Viewer message |
| --- | --- | --- | --- | --- |
| Normal close | 10.997 s | 19 / 17 | 162.50 / 162.66 ms | None |
| Permission revoked | 10.979 s | 19 / 19 | 108.37 / 108.52 ms | One non-retryable connection loss |

The disposable identity substitution limits these results to the fixture. A signed, installed app still needs separate validation.

## Regression surface

Paths below are relative to each repository. The client comparison starts at `1ce1129f` and the server comparison at `d7a34f7`.

### Client

- `src/flutter.rs` limits the desktop window's optional close-other-sessions action to matching non-desktop `SessionKey::Peer` entries, excluding hardware KVM. Its test uses the current sender and session key types. `src/managed_policy/overlay.rs` supplies the missing `restart_nonce` in a test snapshot.
- Under `src/transport_v1/`, `policy.rs` and `admission.rs` gate the opt-in, scoped service support, CA and route checks. `host.rs` signs the mixed registration and bounds invitations by purpose. `viewer.rs` checks the sender, route and authority before offering recovery.
- `src/ui_session_interface.rs`, `src/client/io_loop.rs`, `src/transport_v1/file_ingress.rs` and `src/transport_v1/viewer_file_loop.rs` prepare the Files sender and activate bounded I/O only for negotiated recovery. Base keeps queued commands in order. `src/transport_v1/authority.rs` and `src/transport_v1/authority/desktop.rs` update tests for session ownership and policy.
- `src/server/connection.rs` adapts preparation, error returns and final sends to the borrowed stream. Under `src/server/connection/`, `file_v1.rs` requires an opted-in recovery grant for the bounded writer. `desktop_v1.rs`, `hardware_kvm.rs` and `windowed_read.rs` match the borrowed `Connection` lifetime.
- Under `tools/native-quic-profile/`, `Cargo.lock` matches the 1.5.5 workspace at `7a6337e0a`. `instrument-native-session.py`, `native_session.py` and `native-session.md` exercise the opt-in. In `server-fixture/`, `README.md`, `server.patch`, `strict_fixture.py` and `strict_fixture_events.rs` pin the server and expose negotiation evidence. The link in `docs/checkpoint-quic-20261207.md` preserves the historical results.

### Server

- `.github/workflows/binaries.yml`, `.github/workflows/packages.yml` and `scripts/build_update_zip.py` add `--features transport-v1` to release and local builds. `--bin-dir` still packages supplied binaries unchanged. `scripts/test_build_update_zip.py` checks the build arguments and `docs/self-update.md` covers listener configuration.
- `src/transport_v1/rendezvous.rs` verifies scoped host capabilities and selects the ticket profile. `docs/rendezvous-signaling.md` documents the wire values.
- `crates/self-update/src/service.rs` and `crates/api-server/src/server_update.rs` report server OS, architecture and matching update package, including when the updater is unavailable. Under `web/console/src/`, `components/settings/ServerUpdatePanel.vue`, `i18n/locales/en-US/core.ts` and `i18n/locales/zh-CN/core.ts` identify the server target so administrators can choose the correct archive.
