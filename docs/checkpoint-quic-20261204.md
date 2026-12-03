# Native QUIC checkpoint, 2026-12-04

Recovery must keep the original authorized session, stream, round, file jobs and last real image. A temporary UDP disruption must not produce a reconnect prompt, repeat login or request an extra video frame. [Original proposal](reference-quic-plan-20261203.md) · [Earlier evidence and regression surfaces](checkpoint-quic-20261203.md) · [Broader TcDesk backlog](checkpoint-20261202.md)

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
| Client HBB | `1201ed4`, `4d1eb32` | Source-reviewed settings publisher and guarded QUIC setup adapter. New checks remain unrun. |
| Client | `f48d4b939`, `cb676fbbd` | Source-reviewed local authority and authenticated Main subscriptions. New checks remain unrun. |
| Client | `02b441529` | Source-reviewed single-use setup handoff, route continuity and terminal ownership. New checks remain unrun. |
| Client | `5f871d5fb` | Source-reviewed bounded Main qualification refusal. Two new duplex tests remain unrun. |
| Client | `dfd31e46f` | Source-reviewed Files recovery join. Static checks found no introduced formatting or parser errors; compilation and runtime checks remain unrun. |
| Client | `1dbcfd227` | Source-reviewed, purpose-bound Desktop admission. Captures immutable permission, direction and recording constraints and checks static route eligibility before selection. Compilation and runtime checks remain unrun. |

All listed commits are pushed. Production recovery advertisement and both bounded Files activation guards remain disabled. The Files loop integration below is present only behind those guards. No release was published.

## Validation and unfinished code

The client Rust 1.90 profile passed 43 transport tests and two host file tests, plus a feature-off Flutter check. One native fixture entry was intentionally ignored. The server Rust 1.97 profile passed 11 HBBS library tests, four HBBr relay tests and both feature-on/off binary builds with S3 excluded. The earlier live Files close and revocation scenarios retained exact downloaded and uploaded bytes after CM teardown, round 1 and zero reconnects. These checks do not establish recovery during UDP impairment or desktop frame delivery.

The local authority publisher and authenticated Main subscription passed source review but remain unbuilt. They were committed as disabled source milestones so exact revisions survive the validation blocker; this does not mark their acceptance checks complete. The publisher has a frozen six-file delta at `/private/tmp/rustdesk-quic-task8-20261203/authority-publisher-source-snapshot-20261203`. Its check must run HBB `config::authority::`, the three root authority tests and the feature-off Flutter check. The IPC revision has a separate three-file snapshot at `/private/tmp/rustdesk-quic-ipc-source-20261204-7pyd3jov`, including a hash manifest. Its three original duplex cases and the two later refusal cases are synthetic wire tests; OS peer authentication and cross-process shutdown are unqualified.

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

Added regression cases cover control partitioning, observer-gap termination and CM version matching. They have not run. Compilation, base/old-CM compatibility, active-transfer recovery with a pending encrypted write, blocked-writer QoS and terminal latency remain pending. Blocking filesystem calls under the guard can delay retirement, and the existing best-effort CM close reason can be lost when its pipe closes. This milestone makes no 250 ms timing or live route-movement claim.

The final static run kept that exact patch and source hashes stable. `git diff --check` passed. Rust 1.90 `rustfmt --check --edition 2021 --config skip_children=true` returned 1, with no parser errors: ten files passed at both HEAD and current, and four failed at both. There were no current-only failures. The pre-existing formatting differences are in `src/client/io_loop.rs`, `src/hbbs_http/sync.rs`, `src/rendezvous_mediator.rs` and `src/server/connection.rs`. Logs and baseline copies are at `/private/tmp/rustdesk-quic-task8-20261203/static-check-quic-files-attempt3`; final source-manifest SHA-256 is `08d5861843f224369cdc59da8ae3063d7e18de65b95c05896d035bb8e08cb697`. These are source checks, not compilation or tests.

## Desktop recovery in progress

Desktop setup now binds the original purpose and the host's permission, direction and incoming recording constraints before dial. Unsupported Desktop routes stay on Base before selection. A selected handoff must match the original purpose. [Concrete Desktop join plan](design-quic-desktop-recovery-join.md)

| Existing files changed by Desktop admission | Necessary behavior change |
| --- | --- |
| `src/transport_v1/admission.rs`, `src/transport_v1/authority.rs`, `src/transport_v1/host.rs`, `src/managed_policy/mod.rs` | Bind the effective host permissions and recording constraint to the original purpose and authority source. |
| `src/platform/transport_v1/mod.rs`, `src/transport_v1/policy.rs`, `src/transport_v1/viewer.rs` | Check Desktop route support before selecting recovery and scope viewer authority to the negotiated purpose. |
| `src/ui_session_interface.rs`, `src/server/connection/file_v1.rs` | Carry the purpose through the original round and check it at handoff consumption, including the existing selected Files entry point. |

The worktree contains the credited writer, authenticated Desktop CM, host loop, fenced input, capture and viewer code, including review fixes. The integration remains uncommitted and unbuilt. Acceptance still requires the decoded frame to reach the actual native renderer under the original attachment's fence and the initial successful `PeerInfo` to commit the credentials for that login. The display barrier design specifies capture-set acknowledgment, retention of the last real pixels and no unsolicited display switch. Implementation of the documented native renderer handoff has begun in the client and plugin. The credential commit design is in progress. [Display barriers](design-quic-desktop-display-barriers.md) · [Native render handoff](design-quic-native-render-handoff.md)

The first live fixture targets a restricted macOS keyboard and software VP8 configuration. Ordinary Desktop qualification must cover every capability the deployment lets a user enable. The restricted fixture, live UDP impairment, genuine native frame delivery, same-session continuity and bounded terminal behavior all remain pending. Production recovery remains disabled.

## Active build resources

The two scoped cleanups reclaimed about 8.43 GiB of physical disk space.

- The obsolete `/private/tmp/rustdesk-wss-v1.oXFx5eqQ/target-client` reclaimed 5,109,120 KiB (about 4.87 GiB), measured with `df`. The no-follow ledger records 45,404 entries at `/private/tmp/rustdesk-quic-task8-20261203/project/logs/cleanup-wss-target-client-20261204.jsonl`. The parent source and adjacent evidence were preserved.
- The workspace `target/debug/deps` cleanup removed 26,989 regular artifact paths across 13,044 inodes and reclaimed 3,734,252 KiB (about 3.56 GiB). It removed 25,441 `.o`, 773 `.rmeta` and 775 `.rlib` paths. The candidate set contained no executables or external hardlinks. The ledger is `/private/tmp/rustdesk-quic-debug-cache-cleanup-20261204-lw6d510n/candidate-path-metadata.jsonl`, SHA-256 `78f22b797b396ffd70e6d5c41a46eadcd7c6b0c80a9391545b65babd61fdfca2`.

Both cleanups preserved source, retained build caches, executables, release outputs, evidence, snapshots and VM data. Installed apps were untouched.

The 6 GiB RAM image on `/dev/disk16` was detached. The build cache is now on APFS `/dev/disk3s1` at the same path, `/private/tmp/rustdesk-quic-task8-20261203`, with the client target at `project/target-client`. The staging copy and final physical path both matched the source inventory. Verification covered content and metadata for 80,113 retained paths and 3,851,637,782 regular-file bytes, with zero mismatches and zero ACL entries. The final APFS tree used 3,931,520 KiB compared with 3,973,332 KiB on the HFS RAM image. The empty staging directory was the only cleanup during migration. The earlier migration into the RAM image verified 79,397 paths and retained the three server binaries under `server-negotiation/target/debug` with the server source and SQLite fixture. Its evidence is at `/private/tmp/rustdesk-quic-migration-evidence-20261204`.

Immediately after migration, physical free space was 16,737,808 KiB (15.96 GiB), 327,092 KiB less than at staging verification. The cause of that change is unverified. Across 25 post-migration samples over two minutes, physical free space ranged from 16,198,704 to 16,648,580 KiB and ended at 16,517,268 KiB. Memory availability ranged from 47% to 52%. Swapouts stayed at 679,360 and swapins rose from 190,699 to 190,851.

The next small HBB run has a 15.75 GiB disk startup threshold and a 15 GiB runtime floor, with 45% memory availability to start and 40% to continue. It still requires a flat-swap baseline. The latest samples dipped below its disk startup threshold, so the run is on hold while the remaining workspace-generated cache is assessed for safe headroom. Root compilation still requires a 16.25 GiB startup threshold and a separate grant.

The first HBB invocation omitted `--features transport-v1`. Cargo ran zero matching tests and reported 119 filtered out, so the authority and transport checks remain pending. The correct feature-enabled runs use `config::authority::` first and `transport_v1::` second. The pre-migration baseline measured 38 to 42% memory availability and swapouts rising from 520,676 to 532,528. That blocked the feature-enabled runs even with the small-HBB exception of 40% availability to start and 35% to stop. The HBB baseline log (`hbb-resource-baseline-20261204.tsv`) and validation report are under the task directory. Swapouts have also risen while task builds were stopped.

Use the existing Rust 1.90 binaries, one Cargo job, no incremental compilation or debug information, and the established native flags and FRB inputs. Do not run FRB codegen. Before compiling, establish a new two-minute baseline with five-second samples. Stop an owned build if swapouts increase or the physical floor fails, and monitor for at least one minute after it exits. Keep the frozen source inputs for attribution and use one integrated native build for the root authority, IPC, setup and Files filters once resources permit. The feature-off Flutter check remains required.

Earlier inspection found the fork's GitHub Actions page disabled due to usage, with Edge signed out. Hosted validation through the Ubuntu native-QUIC workflow would require an enabled runner, the exact client revision and its HBB pin.

## Production activation prerequisites

`PRODUCTION_RECOVERY` remains disabled with no qualified purposes. Ordinary host registration can advertise both Desktop and Files, so a Files-only fixture does not qualify that registration. The authority issuer also rejects host managed-policy and viewer system-route/trust scopes before granting a lease. Main IPC reaches that same issuer.

The settings publisher already covers Config, Config2, custom settings and local identity. Further work must bind the protected managed store, the supported route/trust configuration, selected seat and CM lifetime, and administrative stop to the original attachment. Linux and macOS have route observers; Windows remains unsupported. The [managed-policy source design](design-quic-managed-policy-source.md) specifies installed-macOS Files qualification, watch-before-baseline ordering, signed revision continuity and the existing explicit-false override precedence. It is not implemented.

Main IPC now has a reviewed bounded `Unqualified` response for an authenticated subscription that already owns a watch slot. It carries the exact scope and a finite missing-source reason. The viewer rejects malformed replies, scope mismatches, observable extra bytes and EOF, and uses the existing policy refresh before an allowed Base fallback. Main keeps the existing permit through the response and its bounded wait for viewer close. Main saturation still fails closed; no extra pool was added to make overload fallback succeed. Existing viewer-local `Busy` behavior is unchanged. Production qualification still requires the missing sources and validation, not an enable flag.

Durable evidence remains in `/private/tmp/rustdesk-quic-files-live-qualification-20261203`, `/private/tmp/rustdesk-quic-recovery-profile-qualification-20261203.tar.gz` and `/private/tmp/rustdesk-quic-server-negotiation-qualification-20261204.tar.gz`. Exact obsolete-artifact cleanup ledgers are preserved with the Files evidence. No backups, snapshots, user source or retained VM data were removed.
