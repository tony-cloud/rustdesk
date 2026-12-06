# Native QUIC checkpoint, 2026-12-04

Recovery must keep the original authorized session, stream, round, file jobs and last real image. A temporary UDP disruption must not produce a reconnect prompt, repeat login or request an extra video frame. [Later checkpoint, 2026-12-07](checkpoint-quic-20261207.md) · [Original proposal](reference-quic-plan-20261203.md) · [Earlier evidence and regression surfaces](checkpoint-quic-20261203.md) · [Broader TcDesk backlog](checkpoint-20261202.md)

## Committed milestones

| Repository | Commit | Result |
| --- | --- | --- |
| Client | `6330719fb` | Bounded Files fixture and terminal close drain. Real download/upload, quiet close and idle revocation passed on one original round. |
| Client HBB | `256eedf` | Bounded drain of an already closed private QUIC endpoint before runtime exit. |
| Client | `1f18b55d2` | Inert VP8 collector and per-display staging; source review and three synthetic tests passed. |
| Client | `f8e220d06` | Signed recovery selection, encrypted Ready and original-leg proof. |
| Server | `425b192` | One signed peer-profile intersection, compatible base grant and relay pairing checks. |
| Client/server HBB | `ad3f1a1` / `c8682e8` | Matching schema-only changes on the separate existing lineages. |
| Client | `cb9d6ede9`, `2b8e2f445` | Authority contract and concrete Files recovery integration handoff. |
| Client HBB | `1201ed4`, `4d1eb32` | Settings publisher and guarded QUIC setup adapter. One authority test and 14 transport tests passed with `transport-v1` on the frozen `4d1eb32` source. |
| Client | `f48d4b939`, `cb676fbbd` | Local authority and authenticated Main subscriptions. The final integrated build and focused IPC authority tests passed. |
| Client | `02b441529` | Single-use setup handoff, route continuity and terminal ownership. Included in the final integrated transport suite. |
| Client | `5f871d5fb` | Bounded Main qualification refusal. Both refusal cases passed in the final IPC authority suite. |
| Client | `dfd31e46f` | Files recovery join. The final integrated build and focused Files checks passed. Live recovery during UDP impairment remains pending. |
| Client | `1dbcfd227` | Purpose-bound Desktop admission with immutable permission, direction and recording constraints and static route eligibility. Included in the final integrated Rust build. |
| Client | `cbc032a74` | Vendored texture plugin and bounded macOS frame handoff. The isolated native plugin build and CoreVideo smoke test passed. |
| Client HBB | `55b7679` | Selected `PeerConfig` persistence in HBB `src/config.rs`. The pushed file matches the bytes used in the passing integrated build and targeted HBB tests. |
| Client | `21b00b647` | Guarded Desktop recovery core, native renderer integration, the `55b7679` HBB pin and opt-in CI coverage. Both final Rust profiles passed. |
| Client | `ac2b64f73` | CocoaPods public forwarding header for the native Desktop renderer. The Debug arm64 Runner built with the vendored plugin. |
| Client HBB | `cac1141` | Projects Desktop recording and inactivity options and retains builtin direction presence. The sole changed file, `src/config/authority.rs`, matches the final watched-source test input. |
| Client | `1c26874fe` | Watched macOS Desktop authority, bounded native observations, original-profile grants and shutdown fences. Feature-on tests and feature-off compilation passed. |

All listed commits are pushed. Production recovery advertisement and the Desktop and Files activation guards remain disabled. The Files loop integration below is present only behind those guards. No release was published.

## Validation and unfinished code

The client Rust 1.90 profile passed 43 transport tests and two host file tests, plus a feature-off Flutter check. One native fixture entry was intentionally ignored. The server Rust 1.97 profile passed 11 HBBS library tests, four HBBr relay tests and both feature-on/off binary builds with S3 excluded. The earlier live Files close and revocation scenarios retained exact downloaded and uploaded bytes after CM teardown, round 1 and zero reconnects. These checks do not establish recovery during UDP impairment or desktop frame delivery.

The local-authority publisher has a frozen six-file delta at `/private/tmp/rustdesk-quic-task8-20261203/authority-publisher-source-snapshot-20261203`. The IPC revision has a separate three-file snapshot with a hash manifest at `/private/tmp/rustdesk-quic-ipc-source-20261204-7pyd3jov`. The integrated Rust checks passed the HBB authority case and all five Main IPC duplex cases. Main IPC OS peer authentication and cross-process shutdown still need qualification.

The setup owner implemented the setup portion of the [Files join](design-quic-files-recovery-join.md): acquire authority before UDP submission, inspect the installed route before Commit and promotion, and carry both with the original Ready proof in a single-use handoff. A selected but missing, stale or consumed handoff must fail. Source re-review accepted the live-leg check before viewer Commit and transfer of harmless route hints through both host dequeue and the Ready handoff, with loss and observation gaps still rejected. This owner also supplied the minimal terminal-action hooks in authority and ViewerAuthority. The nine-file setup delta is frozen at `/private/tmp/rustdesk-quic-task8-20261203/recovery-setup-source-snapshot-20261204`, with a hash manifest. Keep it separate from the earlier publisher and IPC check inputs when reproducing those slices. The Files join is now committed against that API; actual impairment tests remain pending.

Round retirement invokes its terminal callback while holding the existing round mutex. Review verified that this callback only closes the dedicated Quinn endpoint and denies its route; it cannot reacquire the round or call UI, settings or issuer code. Source, issuer and latch locks are released before callback dispatch. Deferring retirement past round unlock would allow a closed round to submit work, so the current lock contract is retained.

## Files recovery source milestone

The 14-file join passed independent source review after four local fixes: persistent selected-state QoS accounting, a guarded initial host path lookup, one atomic console ID/lifetime snapshot, and late-result cancellation that drops one job's result without closing the session. After formatting only the six files that were clean at HEAD, the final scoped patch against `6d9cba9c2` has Git object hash `2a36ee452d920a80fb444c2f22f0eef7b76c44f1`.

The viewer promotes the original writer on accepted PeerInfo. The host reserves its successful login response before authorization and arms recovery only on its flush receipt. The supervisor retains the original leg, stream, cipher state, jobs and CM pipe. Two proof-control slots fit inside the existing control budget. Only the exact echo of the current committed challenge proves recovery; selected negative TestDelay messages bypass ordinary QoS. Recovery emits no UI event or frame request.

Selected local CM uses Probe version 2 and requires the exact matching Ready echo before authorization. Base keeps version 1 and its existing Narrow acknowledgment/re-enable behavior. An older CM rejects the selected version. Actual compatibility remains untested.

| Existing files changed | Necessary behavior change |
| --- | --- |
| `src/client/io_loop.rs`; `src/transport_v1/file_ingress.rs`; `src/transport_v1/viewer_file_io.rs`; `src/transport_v1/viewer_file_loop.rs`; `src/transport_v1/viewer_file_work.rs` | Consume the original viewer handoff, promote once and fence selected file submissions and callbacks. |
| `src/server/connection.rs`; `src/server/connection/file_v1.rs` | Bind host authorization, CM identity and login flush to the original recovery attachment. |
| `src/transport_v1/recovery.rs`; `src/transport_v1/session.rs` | Reserve bounded proof controls, track their commit/flush receipts and guard socket rebind and ciphertext submission. |
| `src/transport_v1/file_ipc.rs`; `src/transport_v1/file_cm/jobs.rs` | Apply selected-profile effect fencing through authenticated local IPC version 2. |
| `src/hbbs_http/sync.rs`; `src/platform/mod.rs`; `src/rendezvous_mediator.rs` | Retire the exact selected Files lifetime at console disconnect, installation and service-stop sources. |

The integrated transport suite passed the regression cases for control partitioning, observer-gap termination and CM version matching. Live base/old-CM compatibility, active-transfer recovery with a pending encrypted write, blocked-writer QoS and terminal latency still need qualification. Blocking filesystem calls under the guard can delay retirement, and the existing best-effort CM close reason can be lost when its pipe closes.

The final static run kept that exact patch and source hashes stable. `git diff --check` passed. Rust 1.90 `rustfmt --check --edition 2021 --config skip_children=true` returned 1, with no parser errors: ten files passed at both HEAD and current, and four failed at both. There were no current-only failures. The pre-existing formatting differences are in `src/client/io_loop.rs`, `src/hbbs_http/sync.rs`, `src/rendezvous_mediator.rs` and `src/server/connection.rs`. Logs and baseline copies are at `/private/tmp/rustdesk-quic-task8-20261203/static-check-quic-files-attempt3`; final source-manifest SHA-256 is `08d5861843f224369cdc59da8ae3063d7e18de65b95c05896d035bb8e08cb697`. These are source checks, not compilation or tests.

## Desktop recovery core

Desktop setup now binds the original purpose and the host's permission, direction and incoming recording constraints before dial. Unsupported Desktop routes stay on Base before selection. A selected handoff must match the original purpose. [Concrete Desktop join plan](design-quic-desktop-recovery-join.md)

| Existing files changed by Desktop admission | Necessary behavior change |
| --- | --- |
| `src/transport_v1/admission.rs`, `src/transport_v1/authority.rs`, `src/transport_v1/host.rs`, `src/managed_policy/mod.rs` | Bind the effective host permissions and recording constraint to the original purpose and authority source. |
| `src/platform/transport_v1/mod.rs`, `src/transport_v1/policy.rs`, `src/transport_v1/viewer.rs` | Check Desktop route support before selecting recovery and scope viewer authority to the negotiated purpose. |
| `src/ui_session_interface.rs`, `src/server/connection/file_v1.rs` | Carry the purpose through the original round and check it at handoff consumption, including the existing selected Files entry point. |

The credited writer, authenticated Desktop CM, host loop, fenced input, capture, renderer handoff and selected `PeerInfo` credential commit are in `21b00b647`, pushed to `origin/tonycloud/web-policy-rkmpp-20261201`. The final feature-on Rust rerun passed, and targeted Dart analysis reported zero errors. Live GUI qualification remains open. The display barrier design specifies capture-set acknowledgment, retention of the last real pixels and no unsolicited display switch. [Display barriers](design-quic-desktop-display-barriers.md) · [Native render handoff](design-quic-native-render-handoff.md) · [Peer credential commit](design-quic-peer-commit.md)

### Core integration regression surface

The existing-file inventory is against `cbc032a74`, with a row for that prior dependency change. `VIEWER_DESKTOP_IO_ENABLED` remains false.

| Runtime path | Existing files | Why the change is needed |
| --- | --- | --- |
| Prior texture dependency | `flutter/pubspec.yaml`, `flutter/pubspec.lock` | Resolve the vendored renderer at runtime. The implementation lives in the new `flutter/vendor/texture_rgba_renderer` tree. |
| Viewer and QUIC writer | `src/client.rs`, `src/client/io_loop.rs`, `src/transport_v1/viewer.rs`, `src/transport_v1/host.rs`, `src/transport_v1/recovery.rs`, `src/transport_v1/session.rs`, `src/transport_v1/mod.rs` | Gate selection on the existing login path, join the original attachment and bounded writer, and route selected decoded frames to the renderer owner. |
| Shared sender and Files | `src/transport_v1/file_ingress.rs`, `src/transport_v1/viewer_file_loop.rs`, `src/transport_v1/file_ipc.rs` | Carry the selected Desktop sender and its closed state through the shared sender while keeping Files effect submission scoped. The Files IPC change makes the test fixture wait for its listener. |
| Host connection and input | `src/server/connection.rs`, `src/server/connection/file_v1.rs`, `src/server/input_service.rs` | Install connection-owned Desktop egress, route selected login and input through that attachment, and preserve distinct Files dispatch. |
| Capture and static refresh | `src/server/service.rs`, `src/server/video_service.rs`, `src/server/video_service/static_refresh.rs`, `src/transport_v1/vp8.rs` | Track selected display and capture membership, keep baseline delivery for ordinary subscribers, and submit shared VP8 output and static refresh through the checked source. |
| Renderer and view lifecycle | `src/flutter.rs`, `src/ui_session_interface.rs`, `flutter/lib/models/desktop_render_texture.dart`, `flutter/lib/models/model.dart`, `flutter/lib/models/native_model.dart`, `flutter/lib/models/web_model.dart` | Bind the native texture lifecycle and first-image receipt to the original selected view. Guard stale asynchronous view updates and provide inert web bindings for the shared interface. |
| CM, privacy and peer authority | `src/ipc.rs`, `src/ui_cm_interface.rs`, `src/privacy_mode.rs`, `src/trusted_devices/client.rs`, `src/transport_v1/authority.rs` | Carry the authenticated Desktop probe, retire the selected attachment on privacy close, and check the original lease for trusted-device and peer authority effects. |
| macOS input backend | `libs/enigo/Cargo.toml`, `libs/enigo/src/lib.rs`, `libs/enigo/src/macos/macos_impl.rs` | Expose the opt-in fenced input path to the existing Quartz event source and dispatch. |
| HBB peer-file replacement | `libs/hbb_common` pin and `libs/hbb_common/src/config.rs` at `55b7679` | Stage selected peer-file replacement under the existing exclusive writer lock and check the original authority at submission. |

Source review confirmed that the classic `new_video_thread(display)` constructor and its three classic call sites are byte-identical to `cbc032a74`. The selected video setup now uses a separate `desktop_loop` helper.

The isolated macOS renderer plugin compiled and linked its Swift and Objective-C sources with Swift 6.4 and Clang 21 against cached arm64 Flutter 3.47.7. The linked library exported both the new selected-frame ABI and the legacy ABI. A native CoreVideo smoke test passed padded-row copies, retained-buffer lifetime, invalid-input rejection, the eight-buffer allocation threshold, a per-buffer limit of 4 MiB and pool reuse. The observed stride was 5,120 bytes, with 3,686,400 bytes of CoreVideo data and a 3,686,464-byte IOSurface allocation.

In the exec sandbox, direct and pooled CoreVideo allocation both returned `-6662` and `NULL` before plugin assertions could run. The same compiled smoke test passed outside the sandbox without a source change. Temporary disk usage peaked at 123,372 KiB. The 30-second post-run monitor recorded 50% memory availability and unchanged swapouts. Logs are at `/private/tmp/texture_rgba_validation.1dojcA`.

The standalone arm64 ABI check and CoreVideo smoke test also passed against the pinned Flutter 3.44.9 SDK at `6b182d2c7585eba26d4edce0f97630effd256c33`. The plugin source hashes match `cbc032a74`. Temporary disk usage peaked at approximately 119 MiB, and no check processes remained. The logs are `build.log` and `native-smoke.log` under `/private/tmp/texture_rgba_validation.3.44.9`.

The first CocoaPods Runner build exited 65 because the framework module header was missing. The plugin fix adds `flutter/vendor/texture_rgba_renderer/macos/Classes/texture_rgba_renderer.h` to forward CocoaPods imports to the existing public ABI header. CocoaPods copied the forwarding header into the public headers, and the existing `Classes` sources matched their prior bytes. After `pod install`, the Debug arm64 Runner `xcodebuild` exited zero and compiled the plugin's Swift and Objective-C sources. The Runner debug dylib links the plugin and FlutterMacOS. The app embeds the FlutterMacOS, App and plugin frameworks. The plugin exports `_FlutterRgbaRendererPluginOnRgba` and `_rd_rgba_desktop_get_v1`.

The Runner build used Flutter 3.44.9 at `6b182d2`, Xcode 27 with Swift 6.4 and Clang 21, and CocoaPods 1.16.2. The disposable harness used macOS 12.0 to meet Xcode 27's minimum and widened the plugin SDK constraint for Dart 3.12. The build stayed within its resource budget with 643,104,768 bytes peak RSS, 68% memory availability and no swap activity. The log is `/private/tmp/texture_rgba_cocoapods/xcodebuild-cocoapods-header-fix.log`, with `DerivedData-cocoapods-header-fix` alongside it. The Runner was used for build and artifact inspection with signing settings untouched. Actual Flutter raster callbacks, on-screen presentation and live UDP recovery remain unverified.

The Flutter 3.44 and 3.22 dependency patches both applied to the current vendored-path lockfile, SHA-256 `15500312d40b90560d9d5aaf41371624b3f640a81695b2eed3fb61765d246954`. The standalone plugin log directory contains `lockpatch-current-check.log`, `check_344_current/result.log` and `check_322_current/result.log`.

The first live fixture targets a restricted macOS keyboard and software VP8 configuration. Ordinary Desktop qualification must cover every capability the deployment lets a user enable. The restricted fixture, live UDP impairment, genuine native frame delivery, same-session continuity and bounded terminal behavior all remain pending. Production recovery remains disabled.

## Watched macOS Desktop authority

The restricted Desktop issuer uses ordered Config and a matching explicitly provisioned CA. The host also requires a verified protected-store receipt. Main IPC owns the source workers for its listener lifetime, including when a caller cancels or its runtime exits. The native sources arm primary-console and installed-identity observations before baselining. Console reads and callback cleanup are asynchronous. A source gap retires the dependent latches before asynchronous teardown. [Desktop source design](design-quic-desktop-sources.md)

A possible write against an active store record blocks new grants during verification. Existing leases can submit under the last verified rules until the local latch retires. An equal revision with identical signed content preserves the lease, and a restrictive exact successor retires affected leases. Verification failure, a continuity gap or timeout retires the dependent host leases. The 250 ms budget starts at the first observed event. External commit-to-latch timing remains unmeasured.

The host reserves an existing authority slot before awaiting readiness. At grant, ordered Config and the verified store receipt produce the exact Desktop scope and profile in one step. Startup uses its captured permission ceiling, recording veto, seat and idle limit. Selected input checks the original lease. Main and host readiness probes leave time in the existing deadlines for an IPC reply or Base registration. When `Data::Close` is accepted, the local Desktop issuer latches shutdown before cleanup and refuses late grants.

### Watched-source regression surface

The existing-file inventory is against `ac2b64f73`, with the HBB projection against `55b7679`. Source review accepted the minimized paths. The legacy policy parser and file reader use their existing implementations, and the classic connection timer still uses its original path.

| Existing file | Why its runtime path changes |
| --- | --- |
| [`build.rs`](../build.rs) | Compile the macOS source shim and link its frameworks when native Transport V1 is enabled. |
| [`libs/hbb_common/src/config/authority.rs`](../libs/hbb_common/src/config/authority.rs) and its submodule pin | Publish recording and inactivity from the ordered Config batch and distinguish absent builtin directions from explicit false. |
| [`src/ipc.rs`](../src/ipc.rs) | Bind workers to the Main listener lifetime and fence selected Desktop on the accepted close path. |
| [`src/ipc/transport_authority.rs`](../src/ipc/transport_authority.rs) | Await qualified Desktop receipts in local and authenticated Main subscriptions within the existing IPC exchange. |
| [`src/managed_policy/host.rs`](../src/managed_policy/host.rs) | Resolve Desktop restrictions from supplied verified inputs and project the existing idle policy precedence. |
| [`src/managed_policy/mod.rs`](../src/managed_policy/mod.rs) | Expose the gated verifier and turn the captured Desktop ceiling into connection denials. |
| [`src/managed_policy/store.rs`](../src/managed_policy/store.rs) | Register descriptor-relative watches during the new protected Desktop read, including a parent watch for verified absence. |
| [`src/platform/transport_v1/mod.rs`](../src/platform/transport_v1/mod.rs) | Expose the macOS observers to the Desktop source worker. |
| [`src/server/connection.rs`](../src/server/connection.rs) | Use the watched restrictions and idle limit at selected startup, and consult the original lease for selected permission checks. |
| [`src/server/connection/desktop_v1.rs`](../src/server/connection/desktop_v1.rs) | Check the captured seat through CM setup and promotion and fence selected keyboard input on the original lease. |
| [`src/transport_v1/admission.rs`](../src/transport_v1/admission.rs) | Carry the setup deadline to viewer authority and expose the granted facts to the selected host. |
| [`src/transport_v1/authority.rs`](../src/transport_v1/authority.rs) | Order the Desktop grant and revocation with Config, slot ownership and original latches. |
| [`src/transport_v1/host.rs`](../src/transport_v1/host.rs) | Use the private host candidate for advertisement and redemption, and leave time for Base registration when the optional probe fails. |
| [`src/transport_v1/viewer.rs`](../src/transport_v1/viewer.rs) | Pass the negotiation deadline to the watched authority request before selecting recovery. |

The new modules hold [store verification](../src/managed_policy/desktop_source.rs), [native console observation](../src/platform/transport_v1/macos_sources.c), [installation identity](../src/platform/transport_v1/macos_sources/mod.rs), [vnode observation](../src/platform/transport_v1/macos_sources/vnode.rs), [Desktop issuer state](../src/transport_v1/authority/desktop.rs) and [source workers](../src/transport_v1/authority/macos_sources.rs).

### Watched-source validation

Rust 1.90 compiled the final feature-on root and HBB test binaries on arm64 macOS in 35.41 seconds. The root transport suite passed 69 tests with one intentionally ignored native fixture entry. Root IPC passed 26 tests and managed host passed six. HBB passed one authority test and 14 transport tests. The frozen 60-path source manifest and `watched-desktop-feature-on-final-report-20261204.txt` are in `/private/tmp/rustdesk-quic-task8-20261203/project/logs`.

The owned temporary-directory vnode test exercises real kernel event delivery. Its first native run exposed `EINVAL` from the default Tokio `AsyncFd` read-and-write interest. A shared read-only registration fixed it, and the exact test and full suite passed. The installed policy path, actual SystemConfiguration console transition and installed-app startup still need live qualification. The console predicate and latch test covers modeled transitions.

The exact Darwin route-observer test returned `ObserverUnavailable` in the exec sandbox on the baseline and candidate binaries. Both passed with authorized native execution outside the sandbox. This isolates the failure to the execution permissions for that check. The watcher change uses the existing Darwin route observer.

The final feature-off `cargo check --offline --locked -j1 -p rustdesk --lib --features flutter` on arm64 macOS passed in 17.57 seconds with 95 warnings and zero errors. The frozen app paths and HBB projection matched the feature-on test inputs. Across pre-run and post-run sampling, free disk ranged from 92.86 to 92.89 GiB, memory availability from 65% to 66%, and swapouts and target size stayed stable. All assigned processes exited. The sandbox denied RSS sampling. Logs are `watched-desktop-feature-off-cargo-check-20261204.log` and `watched-desktop-feature-off-resource-monitor-20261204.tsv` in the same directory.

## Integrated Rust validation

Rust 1.90 on arm64 macOS completed `cargo test --offline --locked -j1 -p rustdesk -p hbb_common --lib --features rustdesk/flutter,rustdesk/transport-v1,hbb_common/transport-v1 --no-run --message-format=json` in 40.79 seconds. The initial integrated build reported 122 compiler warnings and zero errors. The real Unix-socket CM fixture passed on its exact-name rerun and is included in the full transport suite.

The focused root checks passed five IPC authority cases, three selected host cases, two `file_v1` cases, one classic receiver case, 18 static refresh cases, one native input timeout case, one first-image renderer receipt case and one legacy recording selector case. HBB passed one authority test, 14 transport tests and one selected peer-file replacement test. The warm profile used HBB `4d1eb32` plus the `src/config.rs` delta. The tested file matches pushed HBB `55b7679`, Git blob `08adbce68390f2c932f3fb1a13b82c3c1a1d7925`, SHA-256 `1e7eef59e60e4df6bb1fcf7081755e096b12d396f9f5354a2b36d29bec9abf40`.

After the two-file classic-path minimization, the same feature-on build exited zero in 39.59 seconds and retained the artifact names `librustdesk-0955212092580b85` and `hbb_common-243cb74187d1af83`. The final `transport_v1::` suite passed 64 tests, failed zero and intentionally ignored one native fixture entry. The classic receiver, legacy recording selector and first-image receipt each passed their focused rerun. The 60-second post-run monitor stayed stable and found no remaining assigned processes. Logs are `root-io-loop-final-tests-20261204.log` and `io-loop-final-post-run-monitor-20261204.tsv` in the profile log directory.

The feature-off Flutter Rust check passed on the final `io_loop.rs` and `desktop_loop.rs` blobs (`f778d7c` and `de1feb1`). Rust 1.90 ran `cargo check --offline --locked -j1 -p rustdesk --lib --features flutter` with default `use_dasp` and native `transport-v1` disabled, reporting 95 RustDesk warnings and zero errors. Across the 30-second baseline and post-run monitor, memory availability stayed at 59% to 61% with 96.4 GiB disk free and unchanged swapouts. Target growth was 16 KiB and peak RSS was 959,104 KiB. No assigned processes remained. Logs are `root-feature-off-final-io-loop-check-20261204.log` and `root-feature-off-final-io-loop-resource-monitor-20261204.tsv` in the profile log directory.

The integration fixes addressed feature-gating syntax, the Files generic, access to the existing auto-login credential, a mutable borrow, rejection of unknown login variants and test arguments. Two test fixture fixes corrected HBB and VP8 inputs. The real Unix CM test had a bind/listen startup race. Its test-only fix retries within the existing deadline and observes child exit. The exact CM test and the full transport filter passed afterward.

The arm64 macOS native profile is opt-in through manual workflow dispatch. It requires the named root regression tests. The existing native QUIC CI job adds a separate exact-name HBB peer-file test. The workflow changes passed source review and static checks. The pushed core pins HBB `55b7679`. Hosted execution is pending.

The final report and evidence are under `/private/tmp/rustdesk-quic-task8-20261203/project/logs`. The report is `final-native-quic-desktop-check-20261204.txt`. The freeze in `root-integrated-full-source-freeze-20261204.tsv` records `cbc032a74` plus the tested core changes in `21b00b647`. The artifact inventory is `root-integrated-test-artifacts-20261204.tsv`. Logs for the earlier integrated runs are `root-feature-off-flutter-check-20261204.log` and `final-feature-on-post-run-monitor-20261204.tsv`.

## Dart and Flutter checks

The isolated candidate used arm64 Flutter 3.44.9 at `6b182d2c7585eba26d4edce0f97630effd256c33` and Dart 3.12.2, with the existing CI Flutter 3.44 patches and a locked offline dependency resolution. Freezed `build_runner` completed. Targeted analysis of the four modified Dart files exited zero with zero errors and 19 informational diagnostics. The earlier mixed 3.47/3.44 attempt used an invalid dependency context. The test results below use the pinned SDK.

Both canvas suites passed, with 11 tests total. The focused cursor size, floating mouse cursor offset and shortcut model batch passed 22 tests and failed one. `shortcut_model_test` also failed at HEAD in “following the cursor preserves a managed cursor default” after restoring all four Dart files to their baseline bytes. `_ChatBinding.sessionGetCommonSync` throws `UnimplementedError` through `setting_widgets` when `_peerDisplayFlag` reads `toolbarCursor`. The candidate files were restored afterward and matched the source hashes. The existing failure remains open.

The logs are `/private/tmp/rustdesk-quic-dart-candidate-analysis.log`, `/private/tmp/rustdesk-quic-dart-candidate-focused-tests.log`, `/private/tmp/rustdesk-quic-dart-candidate-canvas-tests.log`, `/private/tmp/rustdesk-quic-dart-candidate-baseline-test.log`, `/private/tmp/rustdesk-quic-dart-candidate-pubget.log` and `/private/tmp/rustdesk-quic-dart-candidate-build-runner.log`.

## Apple Developer registration

With user authorization, the explicit App ID `org.tonycloud.tcdesk` (`TcDesk`) was registered and verified in Apple Developer team `43FN6K7B4C`. The registration form includes macOS and iOS. The registration kept the default capabilities and created no certificates or provisioning profiles. [Apple Developer identifiers](https://developer.apple.com/account/resources/identifiers/list)

The repository already uses `org.tonycloud.tcdesk` for the macOS and iOS bundle IDs. Supply `TONYCLOUD_DEVELOPMENT_TEAM=43FN6K7B4C` when configuring signing for the team. The repository leaves that build setting unset.

## Active build resources

The four scoped cleanups account for roughly 11.4 GiB, including the third cleanup's directory-size estimate. The first two reclaimed about 8.43 GiB of measured physical disk space.

- The obsolete `/private/tmp/rustdesk-wss-v1.oXFx5eqQ/target-client` reclaimed 5,109,120 KiB (about 4.87 GiB), measured with `df`. The no-follow ledger records 45,404 entries at `/private/tmp/rustdesk-quic-task8-20261203/project/logs/cleanup-wss-target-client-20261204.jsonl`. The parent source and adjacent evidence were preserved.
- The workspace `target/debug/deps` cleanup removed 26,989 regular artifact paths across 13,044 inodes and reclaimed 3,734,252 KiB (about 3.56 GiB). It removed 25,441 `.o`, 773 `.rmeta` and 775 `.rlib` paths. The candidate set contained no executables or external hardlinks. The ledger is `/private/tmp/rustdesk-quic-debug-cache-cleanup-20261204-lw6d510n/candidate-path-metadata.jsonl`, SHA-256 `78f22b797b396ffd70e6d5c41a46eadcd7c6b0c80a9391545b65babd61fdfca2`.

These cleanups preserved source, retained build caches, executables, release outputs, evidence, snapshots and VM data. Installed apps were untouched.

The 6 GiB RAM image on `/dev/disk16` was detached. The build cache is now on APFS `/dev/disk3s1` at the same path, `/private/tmp/rustdesk-quic-task8-20261203`, with the client target at `project/target-client`. The staging copy and final physical path both matched the source inventory. Verification covered content and metadata for 80,113 retained paths and 3,851,637,782 regular-file bytes, with zero mismatches and zero ACL entries. The final APFS tree used 3,931,520 KiB compared with 3,973,332 KiB on the HFS RAM image. The empty staging directory was the only cleanup during migration. The earlier migration into the RAM image verified 79,397 paths and retained the three server binaries under `server-negotiation/target/debug` with the server source and SQLite fixture. Its evidence is at `/private/tmp/rustdesk-quic-migration-evidence-20261204`.

Immediately after migration, physical free space was 16,737,808 KiB (15.96 GiB), 327,092 KiB less than at staging verification. The cause of that change is unverified. Across 25 post-migration samples over two minutes, physical free space ranged from 16,198,704 to 16,648,580 KiB and ended at 16,517,268 KiB. Memory availability ranged from 47% to 52%. Swapouts stayed at 679,360 and swapins rose from 190,699 to 190,851.

The post-migration samples dipped below the small HBB disk startup threshold. The third approved cleanup removed only the workspace `target/release` and `target/debug/build` trees. Their `du` sizes were about 1.6 GiB and 542 MiB, respectively, or about 2.1 GiB total. Physical free space after cleanup was 18,072,428 KiB. The precise physical space reclaimed is unmeasured.

Fresh canonical-path, open-file and process checks passed before removal. All 32 nested symlinks resolved within the two target trees, and regular files had no hardlinks. The pre-removal ledger has 17,321 entries at `/private/tmp/rustdesk-target-cleanup-ledger-20261204.txt`, SHA-256 `8026028ddd275b9b06f8cf58f976c27fe2cfec955bada65005349d78660bb2c6`. The third cleanup left about 942 MiB in workspace `target`, including 287 MiB under `target/debug/deps` and the runtime and test binaries. It preserved the active warm profile and source.

The final cleanup removed the remaining obsolete workspace `target` after checking for active consumers and confirming that the tree contained generated artifacts. The ledger records 5,962 entries, including 4,897 regular files, with no symlinks or hardlinks. The files accounted for 969,668,104 logical bytes and 987,353,088 allocated bytes. Free space rose from 15,105,240 to 16,072,384 KiB, an observed gain of 967,144 KiB (about 944.5 MiB). The separate 2.7 GiB warm target at `/private/tmp/rustdesk-quic-task8-20261203/project/target-client` was preserved. The ledger is `/private/tmp/rustdesk-target-final-cleanup-ledger-20261204.tsv`, SHA-256 `e132b18eefac40bf17f3847a9f42a841f11097cd5165a1bb45c4bd870df27376`.

The small HBB run used a 15.75 GiB disk startup threshold and a 15 GiB runtime floor, with 45% memory availability to start and 40% to continue. In the fresh baseline of 24 samples at five-second intervals, memory availability ranged from 49% to 52%, physical free space from 18,067,132 to 18,289,700 KiB, and swapouts stayed at 679,360. The 60-second monitor after testing recorded 51% to 52% memory availability, at least 18,208,556 KiB physical free and unchanged swapouts. No resource guard triggered.

The first HBB invocation omitted `--features transport-v1`, ran zero matching tests and reported 119 filtered out. The corrected Rust 1.90 run used `cargo test --offline --locked -j1 -p hbb_common --features transport-v1 --lib` on frozen HBB `4d1eb32`. The `config::authority::` filter passed one test and `transport_v1::` passed 14. Both used `hbb_common-e9e1009263812b6b`, SHA-256 `19d69b3b3dace91c0d713a1ab537d6f60b5e06e0f199773d4201f81d286d5ea9`. The only warning was Cargo ignoring a patch in a non-root manifest. The report is `/private/tmp/rustdesk-quic-task8-20261203/hbb-shared-library-validation-success-20261204.txt`.

The host has 48 GiB of RAM. The revised limits for bounded local runs supersede the earlier HBB thresholds. A small probe starts at 13 GiB physical free, with a 12 GiB runtime floor, a 256 MiB temporary disk budget and a 1 GiB RSS limit. The integrated root run starts at 14.5 GiB free, with the same physical floor, at most 2 GiB of warm profile growth and a 3 GiB RSS limit. Both require 30% memory availability to start and 25% to continue. The disk, RSS and memory limits govern whether a run can continue. Record background swap activity for context.

For a repeat root run, take a fresh 30-second baseline with five-second sampling. Reuse the existing Rust 1.90 binaries, warm profile, native flags and FRB inputs with one Cargo job and no incremental compilation or debug information. Do not run FRB codegen. Use one integrated build for the root authority, IPC, setup, Files and Desktop filters.

Earlier inspection found the fork's GitHub Actions page disabled due to usage, with Edge signed out. Hosted validation through the Ubuntu native-QUIC workflow would require an enabled runner, the exact client revision and its HBB pin.

## Production activation prerequisites

`PRODUCTION_RECOVERY` has an empty qualified-purpose set. The host and viewer Desktop I/O gates and both Files activation guards are false. Ordinary host registration can advertise both Desktop and Files, so qualifying just one fixture does not qualify that registration.

The watched sources cover the restricted macOS Desktop scope. Files still needs its own installed-host source integration and impairment qualification. Linux and macOS have route observers. Windows remains unsupported. [Files managed-policy source design](design-quic-managed-policy-source.md)

Live Desktop qualification still requires an installed candidate and authenticated Main, actual Flutter raster and on-screen presentation, controlled UDP impairment, and retention of the original session and last real image. Actual console transitions, external commit-to-latch timing and physical path rebind need separate verdicts. [Live Desktop qualification plan](plan-quic-desktop-live-qualification.md)

Main IPC sends a bounded `Unqualified` response for an authenticated subscription that already owns a watch slot. The response carries the exact scope and a finite missing-source reason. The viewer rejects malformed replies, scope mismatches, observable extra bytes and EOF, and refreshes policy before an allowed Base fallback. Main keeps the permit through the response and the bounded wait for viewer close. Main saturation fails closed.

Durable evidence remains in `/private/tmp/rustdesk-quic-files-live-qualification-20261203`, `/private/tmp/rustdesk-quic-recovery-profile-qualification-20261203.tar.gz` and `/private/tmp/rustdesk-quic-server-negotiation-qualification-20261204.tar.gz`. Exact obsolete-artifact cleanup ledgers are preserved with the Files evidence. No backups, snapshots, user source or retained VM data were removed.
