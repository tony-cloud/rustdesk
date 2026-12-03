# Native QUIC checkpoint, 2026-12-03

The goal is silent UDP recovery of an existing authorized RustDesk session. A recoverable outage must preserve the original session, permissions, focus and last real frame. The prototype proved rebind of its own stream. Native same-session recovery is still open, and replacing a dead connection requires the separately negotiated Session V2. [Design and implementation stages](design-quic-transport.md) · [Referenced proposal](reference-quic-plan-20261203.md)

## Current state

Native initial login and its fixtures are committed and pushed as `63fca3245`; WSS-loss verification is `9ead6a0aa`; the unactivated framed writer is `623ba14f6`; the inert file pump is `6ec8131d3`. Native macOS and Linux route observers are committed and pushed as `e7451474d`. Activation still waits for bounded producer ingress, independent cancellation and revocation, and integration of the recovery supervisor described in the [session I/O handoff](design-quic-session-io.md). The [route-observer design](design-quic-route-observer.md) defines the native worker, route selection and sleep-inclusive deadline. This laptop's routes and power state were not changed.

The [file-activation handoff](design-quic-file-activation.md) keeps one authenticated CM pipe, with reserved receive capacity and independent native abort when a stalled record prevents close or revocation. It replaces the earlier proposed second file lane. This decision was checked with the user-requested 6 Pro consultation and then against the pinned IPC source; no production CM path is activated yet.

| Component | Revision and status |
| --- | --- |
| Client app core and HBB | The initial core is `3cb83693b`. The current pin is published HBB `1bb4d3c` with framed-writer support. The preceding `163d512` passed eight strict WSS tests, including rejection of a frame ready after the receive-idle deadline. |
| Client host core and CI | The branch includes `4522fae75`, which separates host policy snapshots and verifies host control envelopes, and `b617c0380`, which adds opt-in Linux root-package tests. |
| Client viewer and host entry points | This milestone contains the reviewed native entry points and final Commit guard. Before the last viewer guard change, the combined host and viewer candidate passed 12 focused tests, a feature-off check and a `transport-v1,flutter` check. The Flutter retry-timer widget test also passed on an earlier snapshot. The host uses a 45-second receive-idle limit for proven WSS registrations. The final viewer guard passed 11 focused tests, a Flutter-profile compile check and the native file fixture described below. |
| Server | `f34adb8` and its HBB pin `9fc4c24` are pushed. Fresh feature-enabled HBBS and HBBr builds passed with `debug=0`. The strict-only fixture passed loopback TLS, HTTP 101 for WSS and shutdown. |

Before sending Commit, the viewer claims the existing round latch under the mutex shared with reconnect and close. Failure or an ambiguous Commit result leaves that round blocked. The latch clears after Accepted and peer identity verification if the round is still open. The final test and compile logs are `viewer-transport-v1-tests.log` and `viewer-flutter-profile-check.log` under `/private/tmp/rustdesk-wss-v1.oXFx5eqQ`.

The configured route requires two upgraded native endpoints, a dedicated certificate-verified WSS listener and an unmasked QUIC relay. A host proves its operator-enrolled device key on an independent registration. The registration supplies both the grant's signed identity and the writer that receives the invitation. The host checks the actual login purpose before password or MFA. The configured profile withholds classic fallback because the classic selector cannot enforce the required trust policy. An unconfigured client keeps its classic path. Mixed legacy hosts and policies that require attested data-path origin remain gated. There is no published release for this feature.

## Live initial file transfer

The final viewer candidate, including the synchronized Commit claim, passed the native file fixture. Its executable SHA-256 is `5086a733b32aedc2a85b518c2be2badcd4c1ae19242a62cbc389c0ac685c640a`. The fixture correlated both Ready records, one Commit, invitation, Accepted, relay pair, CM login and host authorization. Its close event reported the captured starting round 1, it reported encrypted relayed QUIC, and it completed job 37 with 524,307 matching bytes and SHA-256 `616e843cf35a3b01aa59d963404549e5f3d931712525964bc0912a55b1ea0f7e`. Evidence is under `/private/tmp/native-v1-final-files-20261203-74263934dd2392a4`, with source and dependency provenance in `/private/tmp/native-v1-fixture-client-final-provenance-20261203.txt`.

The baseline close-event field alone does not prove round continuity. The control-loss follow-up below reads the live Session round before transfer and after close.

The final desktop fixture reached host and CM authorization on connection 902. The viewer reported secure relayed QUIC and a fingerprint, then failed with `No displays` before the driver's enrolled-fingerprint comparison. It produced neither a connected callback nor a decoded frame. Evidence is under `/private/tmp/native-v1-final-desktop-20261203-final_desktop_round`. This does not qualify desktop capture or silent recovery. Both final runs cleaned up their fixture processes and private runtime directories.

An earlier viewer snapshot passed native file login and transfer against real HBBS and HBBr. The fixture recorded one Commit, one invitation, one Accepted, one relay pair, one host login and one host authorization. The viewer reported a secure QUIC relay. It received 524,307 bytes with matching SHA-256 `ed2b2386735dfbf115ad8e3087414c35f71201b1943c19ccd9aa2172e62d9d74`. Evidence is under `/private/tmp/native-v1-files-baseline-20261203-wslqfdn7`. This run qualified initial file transfer for that snapshot.

## WSS loss with an authorized QUIC session

The isolated macOS control-loss fixture passed. It cancelled only the real HBBS listener and accepted WSS tasks, observed TCP refusal twice 2.052 seconds apart, and restarted HBBS on the same address with the same identity. The host completed a fresh registration. The original QUIC pair and host connection 642 remained active, the live viewer round stayed 1 with zero reconnects, and the transcript retained one Commit, login and authorization. Job 37 then transferred 524,307 matching bytes with SHA-256 `9d88503348bea6b1254766ed01d1b747358f7412b623a6daf528e5be876b69da`.

Evidence is in `/private/tmp/native-v1-control-loss-evidence-20261203-e2e02/result.json` and its adjacent transcripts. This check observes native UI callbacks, not a rendered Flutter window. It proves control-registration loss and recovery leave an authorized QUIC file session intact. It does not interrupt UDP, test a silent WSS blackhole, qualify desktop frames, or prove physical network migration.

## Unactivated framed writer

Client HBB `1bb4d3c` promotes the original QUIC framed stream into a reader and writer while retaining read-ahead, peer keys, both cipher counters and the stream's close guard. The new application `session.rs` reserves bounded slot and byte credit before serialization, checks an authorization fence before encryption, and uses a one-shot handoff to keep one committed record in flight. Closing before publication releases the record and credit. There are no production activation call sites.

Three real-QUIC loopback tests passed: encrypted partial-frame promotion, reverse traffic and exact ordered delivery through rebind while a write was blocked, and terminal close with buffered input plus close before publication. The feature-off harness and the actual RustDesk `transport-v1,flutter` library check passed. Evidence is under `/private/tmp/quic-record-writer-check.9oJgfY` and `native-v1-root-writer-check.log` in the prepared profile checkout.

The existing runtime change is confined to the QUIC arm in client HBB `src/stream.rs`; its pre-promotion state delegates to the original framed stream. TCP, WebSocket and WebRTC paths are unchanged. The root adds only the new module and its export. A 192 KiB fixture retained 196,608 work bytes, 196,608 plaintext bytes and 196,624 ciphertext bytes. Codec and Quinn buffer retention, production producer admission, native side-effect fencing and roaming remain unqualified. This foundation is not evidence of silent recovery in an authorized native app session.

## Inert ordinary-file producer

The file pump reserves credit before initialization, digest work or reads. A waiting job does not prevent another eligible digest. Completion and job retirement wait for the corresponding writer receipt. An initialization failure that does not advance the file becomes terminal after its error flushes, preventing starvation. Callers must invalidate pending receipts before every job removal or replacement, including peer errors; arbitrary external mutation of the job vector is not safe.

The same-leg budget can now reserve prelogin commands and survive later writer promotion. Promotion rejects a budget for a different leg. The viewer records signed Files purpose only after peer identity and encryption succeed, bound to the exact open round and live leg. These helpers remain unactivated. The ordinary file reader's 128 KiB size is unchanged and now exposed as a shared constant. Signed Files setup rejects an already closed or stale handoff; the public start result and non-Files paths are unchanged.

The root transport test run passed 20 tests; its native observer test initially failed inside the sandbox. That exact test executable then passed the single failing test with the required PF_ROUTE access, completing all 21 nonignored checks. One fixture subprocess is intentionally ignored. The final `transport-v1,flutter` library check passed against the exact six producer, budget and binding files plus the native observer sources. Logs include `native-v1-file-pump-focused-rerun-20261203.log`, `native-v1-flutter-profile-final.log` and its provenance under the prepared profile, plus `/private/tmp/native-v1-route-observer-exact-rerun-20261203.log`. File-purpose classifiers, bounded live ingress, CM credit and activation remain separate work.

## Native route observer qualification

The feature-gated macOS and Linux observers select and inspect a UDP candidate through the operating system's route lookup. Their boot clocks include suspend time. The observer API retains the first loss or observation gap until consumed and rejects stale policy, lease and route revisions. A bounded query executor keeps a delayed native route query from blocking event and alarm handling. These observers do not yet drive production session recovery.

The exact macOS source passed three focused tests, including native IPv4/IPv6 loopback lookup, boot alarms, runtime replacement and teardown. The actual root Flutter profile compiled, and its native observer test passed with PF_ROUTE access. Evidence is under `/private/tmp/rustdesk-macos-route-harness-20261203` and `/private/tmp/native-v1-route-observer-exact-rerun-20261203.log`.

The exact Linux source passed three focused tests twice on Ubuntu 24.04.5 arm64, kernel 6.8.0-139 and Rust 1.75. They exercise reply parsing, removal and overrun hints, direct IPv4/IPv6 loopback lookup and candidate inspection, cancellation, wake/drain, the BOOTTIME timerfd alarm and native observer descriptor teardown. An isolated Linux-target compile also passed. The native harness does not exercise the outer RouteLease lifecycle. Full source hashes and commands are in `/private/tmp/rustdesk-quic-linux-route-check-20261203/manifest.txt`; the runtime log is `guest-linux-tests-final.log` beside it.

Subsequent source review found that a local IPv4 address can have different effective egress and FIB interfaces. The narrow fix retains both identities for two direct RTN_LOCAL replies and keeps unicast interface agreement unchanged. Source review passed. All four native tests passed twice on the revised Linux source hash `fbfb3aa02b6cd8c6ea7c713c27f2c1b9946673d0808e9f13e58580d0c0b38a45`. A separate disposable harness probe also queried the guest's own `10.0.2.15` address on `enp0s1` and observed effective loopback index 1 with FIB index 2. That probe changed no production source or routes. It validates local-address lookup, not live route-transition delivery.

Neither platform has qualified actual egress, live route transitions or suspend. Linux application linkage and unsupported policy-routing contexts remain open. QEMU was shut down and its new RAM overlay and copied EFI variables removed; the retained VM disk was left unchanged. The temporary RAM mount remains available for the next coordinated build.

The existing regression surface is limited to the feature-gated platform module export and macOS build hook. The new modules contain route observation, clocks and candidate validation. No existing transport is rebound by these additions.

## Recovery supervisor awaiting integration

The inert supervisor is implemented in `src/transport_v1/recovery.rs`. It owns the original encrypted leg and route lease, uses a sleep-inclusive 30-second recovery grace, and requires a current committed encrypted challenge response before clearing validation. Generic route hints request inspection; they cannot backdate a newly confirmed route change. Explicit loss, observation gaps and missed expected responses retain their earliest deadline. The final source review accepted hash `8bfc0195bab0326d56237554521aa3dea4918af35c4649f804903773ac9daca5`. Its three focused tests have not yet run.

Activation requires bilateral recovery capability negotiation, separate from the QUIC leg-format bit. Older peers must not have negative TestDelay values intercepted as recovery messages. Both application loops must independently poll recovery, close and policy controls, fence protected effects with the current round and policy, and retire the original round once on terminal failure. No production path invokes the supervisor yet.

The writer owner added priority for reserved controls at record boundaries after review found that an ordinary FIFO could strand recovery probes. Already committed bytes remain ordered. The fixed recovery grace must still be qualified against supported maximum record sizes and minimum throughput; moving the only deadline to probe commit would hide a blackhole behind a permanently stalled writer.

## Remaining acceptance

The bounded base filesystem helpers passed source review and three focused macOS tests in the isolated Rust 1.90 profile. Scans preserve ordering while charging output, traversal and native directory workspace; compressed writes accept exactly one modern zstd frame before bounded decoding. Legacy helpers remain unchanged. The GNU directory charge follows the opened filesystem's block-size estimate, assuming stable path and mount metadata through open. Ordinary macOS mounts are supported with a pre-open union-mount rejection under the same stability assumption. Windows-managed search state remains opaque and bounded only by handle count. GNU runtime tests remain pending. A formatting check found one new test assertion wrap, which was fixed without changing semantics, and a pre-existing legacy line, which was left untouched. The exact test input and logs are in the RAM project's `logs/provenance.txt`.

The filesystem, IPC, viewer and host adapters have passed the final macOS source and profile checks below, with production file-writer activation disabled. GNU-specific iterator accounting and the cross-UID Linux IPC fixture retain separate platform qualification. Desktop producer coverage, bilateral recovery capability negotiation and live recovery remain unfinished.

The first coherent root build exposed a non-Send CM borrow and two non-exhaustive protobuf matches. After those fixes, the offline locked transport-v1 test build succeeded. Its executable SHA-256 was `db4323c08f5473674dd869e20e8c27f2c23fbd2840d969fe81acb30c1be02d72`. The transport filter passed 36 tests with one ignored fixture entry, and both host file_v1 tests passed. The macOS observer needed same-user sandbox elevation for PF_ROUTE access. The report is `logs/root-transport-v1-rerun-report-20261203.txt` in the RAM project. That snapshot predates the final staged-Done failure cleanup, throughput accounting and shared 2 MiB decoder-workspace reservation. Its 38 passes do not qualify those later edits or the Flutter-only viewer loop tests; the final rerun is queued separately.

The source-reviewed IPC authority rule now explicitly allows a nonroot Linux CM to trust a kernel-identified root host. Same-UID executable checks and privileged host verification of the selected CM remain mandatory. A real root-to-user Linux fixture is still unrun. Pre-Ready negotiation failures can show a generic peer closure, with the specific cause retained in the host log. Linux logout retry and a Windows handoff to a different SID remain unqualified because this profile never creates a replacement signed round automatically.

The final transport-v1 test build passed all 36 transport tests and both host tests, with one ignored native-session fixture entry. The Flutter test build also passed its transport and host filters. Both Flutter viewer-loop cases ran: an encrypted login followed by a queued request and three-block download ending in exact bytes `abc`, and persisted checked-out write metadata followed by explicit cancel, late completion and cleanup. Those two tests are included in the Flutter transport filter, not additional unique tests. The Flutter binary SHA-256 is `d8613e7b473be2c6a6021de12cb6d10446fa0ec539620b27266fc74d3121cb08`. Default Sciter and Flutter library checks also passed without transport-v1. These are Rust 1.90 checks, not an old-toolchain/MSRV claim, and they retain pre-existing compiler warnings.

Durable reports, source/profile/FRB hashes and the compressed full logs are under `/private/tmp/rustdesk-quic-io-qualification-20261203` on the physical filesystem. The RAM build remains available for the separate end-to-end native file fixture. Windows pipe behavior, Linux cross-UID operation, actual desktop capture, mixed viewers, physical roaming, suspend and allocator/codec/Quinn high-water measurements are not qualified by these results.

The file-I/O milestone changes these existing paths:

| Existing files | Required behavior change |
| --- | --- |
| `src/client.rs`, `src/client/file_trait.rs`, `src/ui_session_interface.rs` | Publish bounded round-bound file senders, retain raw job type until validation and keep verified identity distinct from a live round. Classic senders retain their original dispatch. |
| `src/client/io_loop.rs` | Enter the guarded Files loop, preserve a checked-out job's persistence, and defer bounded file work while controls remain selectable. A normal local close exits quietly. |
| `src/ipc.rs`, `src/ipc/windows.rs` | Add the gated probe, authenticated endpoint handoff and native peer checks for the single CM pipe. Ordinary IPC framing remains in place. |
| `src/ui_cm_interface.rs` | Hand off an initial file probe and send file-attachment close/permission decisions directly to its control handle. Ordinary CM messages use the existing sender and loop. |
| `src/server/connection.rs`, `src/transport_v1/host.rs` | Expose signed purpose and add guarded file admission, dispatch, independent worker/control polling and teardown hooks. Desktop and classic receive-buffer lifetimes remain unchanged. |
| `src/transport_v1/session.rs`, `file_pump.rs`, `viewer.rs`, `mod.rs` | Reserve production workspace, prioritize controls before encryption, settle read receipts, bind the verified leg and export the feature-local implementation. |

An already-started block write may finish its entire high-level operation, including internal filesystem calls, after cancellation or revocation. Its result cannot install a job or publish new work after the fence. Explicit cancel removes its pending resume metadata. Cleanup waits for that operation on the same live round; if the round retires, it leaves the partial artifact rather than risking deletion of a replacement round's file. Ordered peer controls behind earlier file bytes must wait for those bytes to drain; local controls remain independently selectable.

Two earlier IPC build attempts executed zero tests. The first used the wrong Cargo source home and selected the FF dependency's Rust 1.56 toolchain through a bare rustc invocation. It invalidated the shared warm target. The corrected attempt rebuilt dependencies until the disk-floor guard stopped it. Logs and fingerprint evidence are preserved in the prepared native profile under `/private/tmp/rustdesk-native-quic-profile-c718cff48028d9db152b9d51e0a9aad02eb7ea3a-20261203`. Do not reuse that target as evidence of a current app check or reconstruct compiler commands from incomplete logs.

The replacement checker owns an 8 GiB RAM volume mounted at `/private/tmp/rustdesk-quic-task8-20261203` (currently `/dev/disk17`), with source, target, writable Cargo metadata, temporary files and logs on RAM. It uses the approved modern lock plus the base zstd edge, Rust 1.90, two jobs, no incremental compilation and no debug information. Preserve that workspace for the queued app checks, then detach only its verified task-owned device after all users finish. The separate old 1 GiB route-test RAM mount at `/private/tmp/rustdesk-quic-ram-20261203` (currently `/dev/disk16`) is empty and has no VM user. Device identities must be reverified before cleanup. The 15 GiB physical disk floor remains in force.

The file adapter under construction fences each logical file action and every asynchronous boundary it owns. Existing `TransferJob` methods can perform several syscalls inside one admitted operation. An operation already dispatched to those methods may finish that sequence after permission revocation; a late result cannot authorize new work or be published. Per-syscall cancellation is not implemented or claimed. Review and activation checks must retain this distinction.

1. Qualify desktop login and actual decoded frames on a host with an available display. Initial native file transfer and WSS-only loss passed; pending authorization, MFA and silent control-blackhole cases retain their separate acceptance gates. [Native implementation brief](design-quic-native-handoff.md)
2. Add the bounded writer and producer credit before serialization or file advancement, and the native route observer and recovery supervisor for the original authorized leg. Prove that reverse traffic, cancellation and revocation still work while a write is blocked. Verify one terminal failure on expiry or loss of the original stream. [Native adapter and recovery](design-quic-native-adapter.md)
3. Qualify silent recovery under impairment and on physical network changes for the viewer, host and both endpoints. Verify the same stream, viewer round, host connection, permissions, last real frame and file job, with no reconnect prompt. Hosted CI and platform qualification remain open. [Recovery acceptance](design-quic-native-adapter.md)

## Initial-login regression surface

The new implementation is in `src/transport_v1/host.rs` and `viewer.rs`. Existing runtime changes are limited to the entry points needed to admit that transport:

| Existing files | Required behavior change |
| --- | --- |
| `src/client.rs`, `src/client/io_loop.rs` | Select V1 before classic probes, carry its setup context, and report terminal setup without an automatic new round. |
| `src/ui_session_interface.rs`, `src/flutter.rs` | Serialize Commit with round replacement and Close; retain the existing legacy allocation path. |
| `src/ipc.rs`, `src/ipc/windows.rs` | Read authoritative service settings and classify definite IPC absence before allowing an unconfigured portable classic launch. |
| `src/rendezvous_mediator.rs` | Start one independent V1 registration owner and reject protected fields at classic ingress before decoding. Classic restarts do not restart V1. |
| `src/server.rs`, `src/server/connection.rs` | Carry the signed admission into existing peer login, fence purpose and current permissions before authentication side effects, and record the control address provenance. |
| `flutter/lib/models/model.dart`, `src/ui/common.tis`, `src/ui/remote.rs` | Clear old retry timers for terminal V1 errors and deliver Close cancellation without losing ordinary close delivery. |
| `src/transport_v1/mod.rs` | Export the feature modules and the ignored macOS fixture test. |
| Client HBB `src/transport_v1/control.rs` | Bound proven-registration silence and automatic replies with an opt-in deadline. Other control callers retain the disabled default. |

The ordinary Cargo manifest and lock are unchanged. Source review and feature-off compilation covered the preserved legacy path. Runtime qualification on other platforms remains open. Test instrumentation lives only in disposable overlays; it does not add observation hooks to the production application or server.

## Prior evidence

| Checkout | Design baseline |
| --- | --- |
| RustDesk | `e96bd354a1478fb27814326180061cf0f1a649bb` |
| Client hbb_common | `204766a354154a4045ced6241a7bc8154734afca` |
| RustDesk server | `62c00534b0657583c9ca8c2638a7e557c897f263` |
| Server hbb_common | `dd6f4bd3bc1402b3912603fb95702bbe837af1f1` |

The archived proposal (`c04a50584`), reviewed preference policy (`562868c61`) and reviewed isolated prototype (`5c9dec9f6`) were pushed to the client feature branch. Four config tests passed on Rust 1.90. Three loopback tests passed on both Rust 1.85 and 1.90 against the same prototype sources, covering same-stream client rebind, wrong-hostname refusal and cancellation of a blocked writer. The prototype locks Quinn 0.11.12, quinn-proto 0.11.19 and quinn-udp 0.5.16.

The matching schemas are committed and pushed in client hbb_common `99e8e1a` and server hbb_common `f32ff2e`. Descriptor checks preserved every legacy field and enum value. Four wire round-trip checks passed, including an old descriptor ignoring the new Prepare envelope. Locked offline compilation passed for both shared-library checkouts. Evidence is under `/private/tmp/quic-rendezvous-schema-check`.

The default-off server foundation is committed and pushed as `86c204a`. It supplies strict configuration, TLS 1.3 and signed admission verification. Four focused tests and feature-on/off library and binary checks passed on Rust 1.97. The optional-feature CI step is committed and pushed as `145d6a0`; hosted Actions remains disabled. The protected HBBS listener is committed as `8f861bd`. Four loopback tests passed, followed by feature-on/off compilation after restoring the unchanged legacy login-token request path. These checks do not cover QUIC relay pairing, native login or live UI recovery.

The listener's regression surface is limited to opt-in startup and shutdown, a new feature-gated token request helper, and classic UDP/TCP/WSS rejection of V1 envelopes and fields. The rejection prevents protected invitations from entering ordinary forwarding. V1 startup requires an existing valid signing key and never creates one; disabled startup retains its original key loader. Successful insertion in the proven host's queue commits an invitation. Replacing that host registration invalidates uncommitted grants, while already committed invitations may finish delivery. Real legacy database replacement and login-token revocation between Prepare and Commit remain unverified.

The integration backend is released Quinn 0.11.12, quinn-proto 0.11.19 and quinn-udp 0.5.16, with rustls 0.23.47 and webpki at least 0.103.16. The advisory reassessment treated the old QUIC `read_hs` call's lack of packet-number-space alignment checking as a conformance gap for this verified TLS 1.3 profile, which disables early data. Track upstream adoption. The attempted private TLS patch was stopped by an automated safety check before source edits or builds.

The isolated strict WSS adapters were committed on the two shared-library lineages as client `96f55fd` and server `61ccb5c`, on `tonycloud/strict-wss-client-20261203` and `tonycloud/strict-wss-server-20261203`. Three focused loopback tests passed in each copy on Rust 1.90, rustls 0.23.47 and webpki 0.103.16. They covered trusted binary exchange and control frames, invalid hostname and CA with legacy insecure fallback enabled, and text, frame and reassembled-message limits. Source review passed. The isolated run left platform trust, absent WSS ALPN and deadline exhaustion open. Test logs and manifests are retained in `/private/tmp/rustdesk-wss-v1-check`.

The shared Quinn adapters extend those branches as client `6460542` and server `d0a77db`. Each passed six focused transport tests and a feature-off library check on Rust 1.90/macOS arm64. The final three QUIC tests passed again after tightening the first-stream FIN acknowledgment assertion. Checks cover wrong CA or name, missing and mismatched QUIC ALPN, exact bytes through a blocked-write rebind, close waking blocked reads and writes, and no replacement credit after stream 0 closes. The initial adapter changed the optional dependency graph, the gated module export and the strict WSS TLS builder's ALPN argument. The WSS tests covered HTTP/1.1.

The relay milestone is committed and pushed as server `f34adb8`, using HBB `9fc4c24` with the additive original-stream-half API. Both binaries and the library compiled with the feature off and on using Rust 1.97 and `--no-default-features`; four focused HBBr tests passed. The default S3 profile was not part of that check. The relay verifies tickets and live viewer reservations, bounds pending and active pairs, preserves admission read-ahead, and wakes blocked forwarding on close, reset or incompatible address-policy activation. Existing paths changed at configured startup, aggregate limiter sharing and address-list command hooks; TLS identity parsing was added without rerouting the protected HBBS builder. Shared rate caps may delay reverse peer traffic, while local administrative and close controls remain independent.

Relay EOF remains terminal. The FIN regression test proves the current chunk reaches the write call and an open peer in isolation. It does not guarantee final queued bytes survive pair teardown. Application acknowledgments remain the completion authority, and terminal close can discard queued traffic. No graceful half-close protocol or Session V2 is implemented.

The real client graph exposed a Cargo 1.75/1.81 incompatibility even with QUIC off because those loaders inspect edition-2024 manifests in the optional dependency chain. Client HBB `b2b72e3` retained the transport source and restored the ordinary manifest exactly to `99e8e1a`, with narrowly version-gated cfg registration. The default, Flutter and all-features legacy dependency trees matched baseline on both old toolchains. QUIC now uses a separate modern manifest overlay and lock. The ordinary root Cargo manifest and lock retain the legacy profile.

The modern profile passed exact-revision preparation, locked effective app graph checks and all nine HBB transport tests on Rust 1.90 at pushed app `c718cff48028d9db152b9d51e0a9aad02eb7ea3a` with HBB `7ec43e0`. That profile's lock SHA-256 is `88b79a55bfaa0e4df5dad4eaf792526870685b6012f47e508548385f82b457c2`. Its helper checks pins, confines manifest edits to a new checkout, excludes source working changes and credentials, rejects stale patches and symlinked locks, and separates workspace metadata from the effective app dependency tree.

HBB `7ec43e0` adds the gated native `Stream::Quic`, raw control-envelope receive and offline profile validators. The nine focused tests also cover coalesced admission and peer records, peer key split and close ownership. An early application build stopped at the 15 GiB space floor before compiling the root package.

The alternative quiche-only proof is committed as `203b0475b`. It passed certificate rejection, held-gate same-stream migration and cancellation under backpressure. Combined linkage with the application's OpenSSL dependencies failed. Renamed OpenSSL library inputs allowed linking, but `openssl::version()` returned `BoringSSL`, demonstrating runtime symbol interposition. This configuration is not qualified for production. A partially accepted write spanning migration remains unverified; an expanded test could not run within the space limit, so the exact previously tested source was restored. The user-authorized 6 Pro consultation in the referenced QUIC conversation prompted the advisory reassessment above.

## Earlier backlog

The previous transfer-permission retry and W4 console handoff remain unverified. Their scripts and logs were retained. The cleanup checker reported that the earlier API process (PID 61544) and VM SSH listener (port 23559) stopped, with no active workers from those fixtures. It retained the VM disk. Keep at least 15 GiB of host free space for large builds and network fixtures. Resume the outstanding checks from their own evidence when that work continues. [Previous checkpoint](checkpoint-20261202.md)
