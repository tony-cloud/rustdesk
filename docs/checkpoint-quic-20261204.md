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

All listed commits are pushed. Production recovery advertisement and both bounded Files activation guards remain disabled. The session loops do not yet run recovery. No release was published.

## Validation and unfinished code

The client Rust 1.90 profile passed 43 transport tests and two host file tests, plus a feature-off Flutter check. One native fixture entry was intentionally ignored. The server Rust 1.97 profile passed 11 HBBS library tests, four HBBr relay tests and both feature-on/off binary builds with S3 excluded. The earlier live Files close and revocation scenarios retained exact downloaded and uploaded bytes after CM teardown, round 1 and zero reconnects. These checks do not establish recovery during UDP impairment or desktop frame delivery.

The local authority publisher and authenticated Main subscription passed source review but remain unbuilt. They were committed as disabled source milestones so exact revisions survive the validation blocker; this does not mark their acceptance checks complete. The publisher has a frozen six-file delta at `/private/tmp/rustdesk-quic-task8-20261203/authority-publisher-source-snapshot-20261203`. Its check must run HBB `config::authority::`, the three root authority tests and the feature-off Flutter check. The IPC revision has a separate three-file snapshot at `/private/tmp/rustdesk-quic-ipc-source-20261204-7pyd3jov`, including a hash manifest. Its three original duplex cases and the two later refusal cases are synthetic wire tests; OS peer authentication and cross-process shutdown are unqualified.

The setup owner has implemented the setup portion of the [Files join](design-quic-files-recovery-join.md): acquire authority before UDP submission, inspect the installed route before Commit and promotion, and carry both with the original Ready proof in a single-use handoff. A selected but missing, stale or consumed handoff must fail. Source re-review accepted the live-leg check before viewer Commit and transfer of harmless route hints through both host dequeue and the Ready handoff, with loss and observation gaps still rejected. This owner also has the minimal terminal-action hooks in authority and ViewerAuthority. The nine-file setup delta is frozen at `/private/tmp/rustdesk-quic-task8-20261203/recovery-setup-source-snapshot-20261204`, with a hash manifest. It must overlay the separately qualified publisher and IPC slices, not enter their earlier check inputs. The Files loop owner is now implementing the join against this frozen API; actual impairment tests remain pending.

Round retirement invokes its terminal callback while holding the existing round mutex. Review verified that this callback only closes the dedicated Quinn endpoint and denies its route; it cannot reacquire the round or call UI, settings or issuer code. Source, issuer and latch locks are released before callback dispatch. Deferring retirement past round unlock would allow a closed round to submit work, so the current lock contract is retained.

## Active build resources

The current task RAM image is **6 GiB on `/dev/disk16`**, mounted at the unchanged path `/private/tmp/rustdesk-quic-task8-20261203`. The path name retains `task8` to preserve Cargo paths. This is a new device attachment, not the earlier empty 1 GiB image that used the same device number. Always verify the current mount and RAM identity before any cleanup.

The migration owner verified restoration of 79,397 paths, file content, modes, timestamps, symlinks, hardlinks and extended attributes. Client target/source/profile inputs, frozen snapshots and evidence are retained. Only completed server generated cache was excluded; its three final binaries remain at their original paths under `server-negotiation/target/debug`, along with server source and the SQLite build fixture. Migration and exact staging-directory cleanup are complete, and the owner released the volume. Evidence is in `/private/tmp/rustdesk-quic-migration-evidence-20261204`.

Use the existing direct Rust 1.90 binaries, one Cargo job, no incremental compilation or debug information, and the established native flags and FRB inputs. Do not run FRB codegen. Publisher checks precede IPC checks and setup checks. Preserve separate immutable inputs for each slice.

Keep the 15 GiB physical and 1 GiB RAM-volume floors. Establish a fresh two-minute idle baseline with five-second sampling, at least 1.25 GiB physical headroom above the floor and 2 GiB free on the RAM volume. Stop an owned build if swapouts increase or a floor fails; monitor for at least one minute after exit. System swap activity has also occurred while task builds were stopped, so do not attribute it to a particular process without evidence. Record test outcomes separately from resource outcomes.

An exception was approved only for the small HBB authority test: 256 MiB startup headroom above the same physical floor, memory free at least 60%, and the same idle sampling, RAM and swap conditions. Its first sample failed even the hard floor: physical free was 14,560,228 KiB, RAM free 2,511,124 KiB, memory free 63% and swapouts unchanged at 520,676. No publisher overlay or test started. All builds remain stopped pending resource reconciliation; the root tests have no narrowed-gate approval.

A bounded resource investigation found only about 159 MiB in the measured task-named off-RAM directories, including retained evidence and source bundles. This cannot cover the measured 1,179,996 KiB deficit below the hard floor. No further cleanup was performed. The existing Ubuntu native-QUIC workflow is a possible off-host executor, but a fresh browser inspection found the fork's Actions page still disabled due to usage and Edge signed out. No enable control was visible and no settings or dispatch changed. The exact frozen changes would need their own app revision and HBB pin before hosted validation; dispatching the current checkpoint commit would test older code.

## Production activation prerequisites

`PRODUCTION_RECOVERY` remains disabled with no qualified purposes. Ordinary host registration can advertise both Desktop and Files, so a Files-only fixture does not qualify that registration. The authority issuer also rejects host managed-policy and viewer system-route/trust scopes before granting a lease. Main IPC reaches that same issuer.

The settings publisher already covers Config, Config2, custom settings and local identity. Further work must bind the protected managed store, the supported route/trust configuration, selected seat and CM lifetime, and administrative stop to the original attachment. Linux and macOS have route observers; Windows remains unsupported. The [managed-policy source design](design-quic-managed-policy-source.md) specifies installed-macOS Files qualification, watch-before-baseline ordering, signed revision continuity and the existing explicit-false override precedence. It is not implemented.

Main IPC now has a reviewed bounded `Unqualified` response for an authenticated subscription that already owns a watch slot. It carries the exact scope and a finite missing-source reason. The viewer rejects malformed replies, scope mismatches, observable extra bytes and EOF, and uses the existing policy refresh before an allowed Base fallback. Main keeps the existing permit through the response and its bounded wait for viewer close. Main saturation still fails closed; no extra pool was added to make overload fallback succeed. Existing viewer-local `Busy` behavior is unchanged. Production qualification still requires the missing sources and validation, not an enable flag.

Durable evidence remains in `/private/tmp/rustdesk-quic-files-live-qualification-20261203`, `/private/tmp/rustdesk-quic-recovery-profile-qualification-20261203.tar.gz` and `/private/tmp/rustdesk-quic-server-negotiation-qualification-20261204.tar.gz`. Exact obsolete-artifact cleanup ledgers are preserved with the Files evidence. No backups, snapshots, user source or retained VM data were removed.
