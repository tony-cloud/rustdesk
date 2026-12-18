# Native QUIC checkpoint, 2026-12-07

See the [December 18 checkpoint](checkpoint-quic-20261218.md) for the current Files opt-in, server requirements and Windows route observer status.

Continuation of [Native QUIC checkpoint, 2026-12-04](checkpoint-quic-20261204.md). Recovery must keep the original authorized session, stream, round, file jobs, and last real image across brief UDP disruptions and route rebinds without reconnect prompts, repeat logins, or extra video refresh requests. [Original proposal](reference-quic-plan-20261203.md) · [Desktop live qualification plan](plan-quic-desktop-live-qualification.md) · [Files managed-policy source design](design-quic-managed-policy-source.md) · [Broader TcDesk backlog](checkpoint-20261202.md)

## Committed milestones

| Repository | Commit | Result |
| --- | --- | --- |
| Client | `cb1657aa4` | Watched macOS `Purpose::Files` authority sources (`ConsoleWatch` + `installed_watch` + `EVFILT_VNODE` + `FilesHostProjection`) before recovery grants, plus unit test `watched_files_policy_status_restriction_builtin_and_gap`. |
| Client | `39eec94da` | Fixed `Recovery` echo superseding (`EchoSlot` within the 1-echo control slot budget), upgraded `tools/native-quic-profile/server-fixture/` to server `425b192` + HBB `c8682e8` with a bounded loopback UDP blackhole/migration forwarder, and qualified live Files silent UDP recovery (`close` and `revoke`). |
| Client | `9653e3072` | Added self-contained live Desktop QUIC recovery, live `LegControl::rebind` port migration, and authority revocation qualification (`desktop_recovery_udp_loss_rebind_and_revoke`). |

Client `libs/hbb_common` stays pinned at `cac1141`. Server stays at `425b192` (`libs/hbb_common` `c8682e8`). `PRODUCTION_RECOVERY` remains disabled (`enabled: false`, `qualified_purposes: &[]`), and no release was published.

## Watched macOS Files authority

`cb1657aa4` completed the watched macOS Files host/viewer authority source defined in [design-quic-managed-policy-source.md](design-quic-managed-policy-source.md):

- Reuses the existing `macos_sources` watchers (`ConsoleWatch`, `installed_watch`, and `EVFILT_VNODE` store watches) with a deterministic `SOURCE_OWNER` bound check in `src/transport_v1/authority/macos_sources.rs`.
- Adds `FilesHostProjection` in `src/transport_v1/authority/desktop.rs` enforcing `enable-file-transfer` denial and `one-way-file-transfer` with `builtin.unwrap_or(signed_one_way)` precedence, plus `DesktopLease::FilesHost` and `subscribe_files()` in `src/transport_v1/authority.rs`.
- Routes macOS `Purpose::Files` host authority (`src/transport_v1/host.rs`) and Main IPC subscriptions (`src/ipc/transport_authority.rs`, with caller UID check) through `subscribe_files()`.

## Recovery echo superseding fix

Live UDP blackhole testing exposed a real protocol bug in `src/transport_v1/recovery.rs`: when an outage exceeded the 5 s response window, a sender transmitted challenge `T1` before `disrupt()` and replacement challenge `T2` immediately after `disrupt()`. On the ordered QUIC stream, `[T1, T2]` arrived back-to-back once UDP resumed. Because `Recovery::handle_test_delay` gated on `self.echo.is_none()`, the peer accepted `T1` and silently dropped `T2`, preventing both sides from clearing disruption until the 30 s grace expired.

`39eec94da` replaced `echo: Option<(RecoveryControl, Phase)>` with `EchoSlot { current, next }`: a newer peer challenge supersedes an uncommitted (`Ready`/`Queued`) echo or stages as the single `next` echo behind an in-flight (`Committed`) echo, keeping strictly within the 1-echo control slot budget. Regression unit test: `transport_v1::recovery::tests::latest_peer_challenge_supersedes_earlier_echo_within_one_slot`.

## Live Files silent UDP recovery qualification

Executed on arm64 macOS against real `native_v1_strict_fixture --udp-proxy` (server `425b192`, HBB `c8682e8`), real macOS watched authority, and real Connection Manager Probe v2. Evidence: `/private/tmp/rustdesk-quic-files-recovery-udp-loss-20261207/result.json`.

| Case | Negotiated profile | Host UDP outage | Dropped datagrams (H→R / R→H) | Disrupted / recovered (host & viewer) | SHA-256 download (524,307 B) & upload (393,247 B) | Teardown |
| --- | --- | --- | --- | --- | --- | --- |
| `close` | `Recovery` (`0x11`) | 10.980 s | 19 / 17 | 1/1 & 1/1 (round 1, 0 reconnects) | Exact match (`3eacd697...`, `1df26ebd...`) | Quiet close 107.6 ms (CM 107.8 ms) |
| `revoke` | `Recovery` (`0x11`) | 10.977 s | 19 / 19 | 1/1 & 1/1 (round 1, 0 reconnects) | Exact match (`67ba9fdf...`, `58ce162f...`) | Probe v2 revoke 163.9 ms (CM 164.1 ms, `< 250 ms` bound), 0 reconnects |

## Live Desktop recovery, rebind, and revocation qualification

Executed on clean `9653e3072` via `transport_v1::integration_tests::desktop_recovery_udp_loss_rebind_and_revoke --ignored --exact` against real `native_v1_strict_fixture --udp-proxy`, real Darwin `RouteLease`, real NaCl directional KX + encrypted `TransportSessionReady` (`Purpose::Desktop`), real 1280×720 libvpx VP8 `RecoveryEncoder` (GOP=4), and real `VpxDecoder` (29.05 s total, exit 0). Evidence: `/private/tmp/rustdesk-quic-desktop-recovery-evidence-20261207.json`.

- **Session continuity**: Negotiated `Recovery` (`0x11` = 17), same QUIC legs throughout (`host_leg_id: 34612264976`, `viewer_leg_id: 34619899920`), `refresh_requests: 0`, zero reconnects.
- **Phase 1 (healthy)**: Pattern A `[48, 192]` decoded `[49, 193]`; healthy challenge proofs on both endpoints.
- **Phase 2 (11.008 s bidirectional host UDP blackhole)**: 22 host→relay and 18 relay→host datagrams dropped; Pattern A remained retained throughout while Pattern B `[192, 48]` encoded across GOP=4 and settled static; after restore, Pattern B decoded `[192, 48]` on the same leg/stream/decoder with `phase2_host_proven_total: 2`, `phase2_viewer_proven_total: 2`.
- **Phase 3 (live `LegControl::rebind`)**: Host migrated live from UDP port `53079` → `61995`; the UDP forwarder observed the migrated tuple and allocated upstream `127.0.0.1:52315` to real HBBr; Pattern C `[80, 220]` decoded `[80, 220]` on the same stream.
- **Phase 4 (authority revocation)**: Host authority retirement closed `DesktopIo` and the QUIC leg in **0.15 ms** (`< 250 ms` bound), refused subsequent `try_video`, and viewer observed close in **2.37 ms**.

## Full macOS arm64 `TcDesk.app` build and ABI verification

Built in a disposable staging copy (`/private/tmp/tcdesk-macos-app-20261207`, cleaned after verification) using arm64 Flutter 3.44.9, Dart 3.12.2, `.github/patches/apply_flutter_3.44_source_patches.sh`, offline locked `flutter pub get`, Freezed `build_runner` (183 outputs), candidate `liblibrustdesk.dylib` (`flutter,transport-v1`), and Xcode 27 (`MACOSX_DEPLOYMENT_TARGET=12.0`).

- **Output**: `TcDesk.app` (121.4 MB, Mach-O 64-bit arm64), `CFBundleIdentifier = org.tonycloud.tcdesk`, `CFBundleName = TcDesk`, `CFBundleURLSchemes = ["tcdesk"]`.
- **SHA-256 digests**:
  - `TcDesk`: `66a9ab7f8344c2325f9e93e8d32ff51b3d8ec21c17ace5b88d01ae602b10f74a`
  - `liblibrustdesk.dylib`: `c769421c08fcc68428ee044602fd803e88cf6fe882582b0095d0fca1da05951f`
  - `texture_rgba_renderer`: `c87c95b65483f3c4cc5a9d314d575320bd9bec255c82e10a2f7d8c8a4a83d8b3`
- **Native `dlopen` + CoreVideo smoke test** against the embedded frameworks inside `TcDesk.app`:
  - `liblibrustdesk.dylib` resolved all 8 required symbols (`rustdesk_core_main`, `handle_applicationShouldOpenUntitledFile`, `session_get_rgba`, `rd_desktop_begin_view`, `rd_desktop_view_ready`, `rd_desktop_view_size`, `rd_desktop_end_view`, `rd_desktop_view_receipt`).
  - `texture_rgba_renderer.framework` resolved `FlutterRgbaRendererPluginOnRgba` and `rd_rgba_desktop_get_v1` (`abi_version=1`, `struct_size=48`, all 5 function pointers non-null), and `prepare_bgra` allocated and retained/released a real 1280×720 BGRA CoreVideo pixel buffer (`rc=0`).
- **Xcode 27 local linker note**: `ld-27037.1` rejected `liblibrustdesk.dylib` with `mis-aligned LINKEDIT string pool` whenever `nindirectsyms` was odd (`1357`/`1361`) because it emitted a 4-byte-aligned `stroff`. Linking the staging dylib with `-mmacosx-version-min=12.0 -Wl,-install_name,@rpath/liblibrustdesk.dylib -Wl,-x` and one extra `libSystem` GOT reference (`optind`) made `nindirectsyms` even (`1358`) and 8-byte-aligned `stroff` (`88090912`). No repository files were modified for this Xcode 27 beta quirk.

## Final verification matrix

- **Rust feature-on (`flutter,transport-v1`, Rust 1.90 warm profile)**:
  - `transport_v1::` + `ipc::`: **96 passed, 0 failed, 2 ignored** (`subprocess`, `desktop_recovery_udp_loss_rebind_and_revoke`).
  - `managed_policy::host::`: **6 passed, 0 failed**.
  - `desktop_recovery_udp_loss_rebind_and_revoke --ignored --exact`: **1 passed, 0 failed** (29.05 s).
- **Rust feature-off (`flutter`, Rust 1.90)**:
  - `cargo check --offline --locked -j1 -p rustdesk --lib --features flutter`: **exit 0** (95 baseline warnings, 0 errors).
- **Flutter 3.44.9 unit tests**:
  - `transport_v1_terminal_failure_test.dart`, `quality_monitor_transport_test.dart`, `file_model_test.dart`, `cursor_size_test.dart`, `floating_mouse_cursor_offset_test.dart`: **26 passed, 0 failed**.

## Regression surface (`44c7c901d..9653e3072`)

- **Feature-off (`flutter` without `transport-v1`)**: Zero runtime behavior changes; every modified Rust path is behind `#[cfg(feature = "transport-v1")]`.
- **Non-macOS targets**: `Recovery` echo superseding (`src/transport_v1/recovery.rs`) applies to recovery-mode sessions on all platforms (strictly within the existing 1-echo slot budget); watched Files authority changes are `#[cfg(target_os = "macos")]` gated with fallbacks unchanged on Linux/Windows.
- **macOS `transport-v1` paths**:
  - `src/transport_v1/authority.rs`, `src/transport_v1/authority/desktop.rs`, `src/transport_v1/authority/macos_sources.rs`, `src/transport_v1/host.rs`, `src/ipc/transport_authority.rs`: route `Purpose::Files` host/viewer grants through `subscribe_files()` and enforce `FilesHostProjection` + caller UID checks.
  - `src/transport_v1/desktop_io.rs`, `src/transport_v1/integration_tests.rs`: `#[cfg(test)]`-only helpers and the `#[ignore]` live Desktop qualification test.
  - `tools/native-quic-profile/`: test harness and strict loopback server fixture only.

## Remaining production-activation prerequisites

`PRODUCTION_RECOVERY` remains disabled (`enabled: false`, `qualified_purposes: &[]`) until the following out-of-scope prerequisites are completed:

1. **Installed `/Applications/TcDesk.app` GUI qualification** on a dedicated test Mac or virtual display (never targeting the maintainer's personal desktop): verify on-screen Flutter presentation, TCC permissions, signed-bundle `installed_watch` under `/Applications`, real SystemConfiguration console transitions, and physical Wi-Fi/interface roaming.
2. **Ordinary Desktop capabilities**: current Desktop `transport-v1` admission covers keyboard-only VP8; mouse, audio, clipboard, multi-monitor, and hardware codecs remain to be wired if Desktop recovery is enabled for general sessions.
3. **Windows route observer**: macOS and Linux have native route observers; Windows remains unsupported.
