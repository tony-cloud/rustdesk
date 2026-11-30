# TcDesk implementation goals and status

This is the continuation record for the work started on 2026-12-01. Update it as each milestone is accepted. The [implementation design](design-web-policy-rkmpp.md) specifies the browser, managed settings and RKMPP contracts in more detail. [Server status](https://github.com/tony-cloud/rustdesk-server/blob/tonycloud/runtime-policy-20261201/docs/implementation-status.md) tracks the server work.

## Active goals

1. **Source-built browser client.** Build and deploy an independent open-source Web target that reaches official RustDesk Web V2 feature parity and supports the current TcDesk Flutter/Dart ABI. Build its complete runtime from attributable, pinned sources or official SDK assets. The deployment must work without the opaque historical `web_deps` bundle.
2. **Server-managed advanced settings.** Deploy an authenticated RDGen-style settings editor and deliver settings at runtime to installed native clients. Support defaults and enforced values at global, device-policy-group and device scopes. Show enrollment and applied policy, retain pre-policy preferences, and provide OS-admin recovery with the server offline. Policy changes take effect through the installed client without rebuilding it.
3. **RKMPP on Ubuntu arm64.** Make the RK3588 NanoPi-M6 use Rockchip MPP for actual H.264 and HEVC encoding and decoding. Preserve the generic package and a working software fallback. Verify all four codec/direction combinations and real remote sessions on the physical board.
4. **Agentless KVM host.** On the machine running TcDesk, capture a second PC's display through an MS2130/MS2131-based USB UVC capture device and send keyboard and mouse input through a CH9329 USB HID adapter connected to that PC. The controlled PC must work without a RustDesk/TcDesk agent. Integrate the KVM source and input with existing authenticated remote sessions, permissions and the UI.

Continue the approved work autonomously and commit reviewed milestones. Use 6 Pro at chatgpt.com if a design decision needs consultation. This round has no new release request. Keep published tags fixed.

## Published baseline

- The client and server upstream work was merged into the owned forks in the prior phase. Client `v1.5.3` is the published native release from `e9a66be8a3616950a6afb32869b407f4f86ddf9d`. The client work starts from owned fork default-branch `120867433`, which includes the follow-up test-only fix. Server `v1.1.16-tony.1` is the published release from `a13febeb77289ff1c0356cff57ae49c00c9658e3`, and the server work starts from owned fork default-branch `ed3a76b`. [Client release runbook](client-release.md) · [Server release](https://github.com/tony-cloud/rustdesk-server/releases/tag/v1.1.16-tony.1)
- Preserve the existing TcDesk identity, including `org.tonycloud.tcdesk`, the `#007ACC` blue branding, `tcdesk://`, and distinct app, profile and service identities. The built-in offline `MASTER_PASSWORD` deliberately works immediately after installation through ordinary approval, 2FA and login lockout rules. Preserve the opt-in managed service, OS-admin controls and offline recovery, and the prior server authentication, session, OIDC and UI hardening. [TcDesk managed service and recovery](tcdesk-managed-service.md) · [Client release runbook](client-release.md)
- Source-owned `hbb_common`, FFmpeg and `hwcodec` are the starting dependencies. The provenance record covers the archived Web V1 source and the remaining Windows engine and driver binary inputs. The published client predates the modern Web replacement. [Owned dependencies and provenance](owned-dependencies.md)

## Worktrees and owners

| Worktree | Branch at handoff | Ownership |
| --- | --- | --- |
| `/Users/tonylu/git/rustdesk` | `tonycloud/web-policy-rkmpp-20261201`, design committed as `8dd9a3b15` | `web_replacement` owns browser runtime, Web Dart and source build. `native_policy` owns the canonical catalog, wire contract, native policy and settings UI. `rkmpp_implementation` owns dependency/source overlays, owned hwcodec, scrap and narrow client hooks. `rkmpp_source_review` reviews the FFmpeg import. |
| `/Users/tonylu/git/rustdesk-server` | `tonycloud/runtime-policy-20261201`, based on `ed3a76b` | `server_policy` owns SQLite, API and Vue console policy. The server and native owners coordinate their pinned catalog and signed wire fixtures. |
| `/Users/tonylu/git/tcdesk-deps/{FFmpeg,hwcodec,mpp}` | See the RKMPP handoff below | The RKMPP owner coordinates dependency builds and changes with the FFmpeg reviewer. |

The main chat owns scope, integration, shared build files and milestone commits. `web_policy_mpp_design` delivered the three-feature design. KVM still needs a design owner. `nanopi_inventory` performed the initial board observation. Owner names record live assignments at handoff. After a restart, check which owners and jobs are still active before assigning new work.

## Browser client

The historical open starting point is `3742b51d58ae28c6b05a097912bf5a05811a69e5:flutter/web/js/src`. The December 2024 Web V2 archive with SHA-256 `331f111de15b75b60738084c968ebbb5d351e6154b698d8b8f5736bcfdb40a19` was inspected statically as a behavior reference. It shows binary WebSocket relay traffic. Its source revision and redistribution terms are unresolved. It predates cursor-byte lookup, optional `VideoFrame` delivery, shortcut hooks, account-auth dispatch and terminal operations used by the current Dart UI.

Use the dispatcher and callbacks in `flutter/lib/web/bridge.dart` and `flutter/lib/models/web_model.dart` as the integration contract. Preserve synchronous results, promises, encoded event payloads, typed arrays and one active session. Include direct and dynamic calls from `web_unique.dart` and the terminal clipboard helpers. Generate protocol code from current `libs/base/protos/message.proto` and `libs/hbb_common/protos/rendezvous.proto`. Match native peer identity and encrypted wire vectors. WSS validates the relay and native-compatible verification authenticates the peer. Keep the browser in its controller role. [Browser design and acceptance matrix](design-web-policy-rkmpp.md#browser-controller)

| Milestone | Required evidence | Status at handoff |
| --- | --- | --- |
| W1. Build from source | Fresh checkout with locked tools and dependencies. Start the real Flutter home under root and a custom base path with local engine/font/worker assets. Verify dispatch ABI and protocol vectors. | Implementation in progress. Initial worktree has source allowlisting, bootstrap HTML/JS, manifest and runtime work. Build and startup acceptance pending. |
| W2. Authenticated session | Browser connects to an authorized host through configured hbbs/hbbr. Verify peer identity, login/approval/2FA, live display and input, and disconnect/reconnect. Exercise invalid identity/password/TLS, denied permissions and relay interruption. | Pending a real browser and host session. |
| W3. Media and tools | Verify live codec output, first frame, resolution changes, cursor, display/quality controls and Opus audio. Check text/image clipboard, file/directory transfers with hash comparison and conflict/cancel, chat, shortcuts, terminal and remote camera where offered. Compare supported WebCodecs and source-built fallback paths. | Runtime and interoperability acceptance pending. |
| W4. Accounts and hosting | Verify preferences across reload, device status, account/address-book/group flows and applicable audit. Verify console Connect via `WEB_CLIENT_URL`, WSS, CORS, MIME and subpath assets. Run with external requests blocked and the deployment origin available. Record behavior on Chromium and a second supported engine. | Deployment and browser matrix pending. |

Research is in `/tmp/tcdesk-web-runtime-research/{inventory.md,dart-js-dispatch.md}`. Those files may expire. The pinned source baseline, archive identity, ABI owners and acceptance requirements above allow the inventory to be recreated.

## Managed settings

Keep the versioned catalog in client `libs/base` and pin the same bytes in the server. Match the digest and fixtures across repositories. Inventory the RDGen reference entries with honest availability by mode and platform. Give the editor search, typed controls, inheritance, resolved previews, JSON import/export and delivery status. Validate through the backend for both edits and import. Preserve build/local-admin ownership of branding, installers, credentials, trust anchors/endpoints and service control. [Policy design, RDGen reference and wire contract](design-web-policy-rkmpp.md#managed-settings)

Resolve scopes in device, group, global order for each mode. Apply fixed OS/build settings, enforced policy, explicit local preference, server default, shipped default and built-in behavior in that order. Host restrictions are ceilings on effective permission, including full access, roles and accept-window controls. Read policy at effective consumers and preserve the ordinary writable prefs map. For installed desktop, require OS-admin enrollment to a verified HTTPS authority, device-key proof, revisioned signed snapshots, protected persistence, offline continuity and local admin clear. Authenticate the server console separately. The enrolled path must suppress the legacy unsigned strategy updater. [Catalog and precedence](design-web-policy-rkmpp.md#catalog-and-precedence) · [Enrollment and delivery](design-web-policy-rkmpp.md#enrollment-and-delivery-contract)

| Milestone | Required evidence | Status at handoff |
| --- | --- | --- |
| P1. Catalog and server management | Fresh and migrated SQLite, admin-only manage/publish, all scopes, group reassignment/deletion, resolved preview, typed import/export, revision conflict and rollback. Verify rejection of invalid and forbidden entries. | Owners agreed catalog/wire direction. Implementation in progress and no delivery evidence recorded. |
| P2. Trusted delivery | Enroll a real installed device through OS admin, receive and acknowledge a signed snapshot, retain it offline across restart, reject invalid proofs/response and stale revision, process clear/revocation and recover offline. Validate desktop ACLs under real service/user accounts. | Pending installed-machine checks. |
| P3. Runtime and console | Publish a restrictive permission and editable default in the GUI. Verify real native connection behavior and locked state, default override, restoration of both existing and absent local values, IPC preservation and existing offline login. | Pending integrated native and server runtime validation. |

## RKMPP on Ubuntu arm64

The RK variant is opt-in and keeps separate dependency/build/package identities. Build H.264 and HEVC encoder and decoder registrations into the owned FFmpeg variant, probe each direction by doing actual work and use stride-aware 8-bit NV12 or a tested DRM PRIME transfer. Handle pending frames and resolution changes so a single idle keyframe reaches the display. Keep a working software fallback and record the backend selected for each session. [RKMPP implementation and validation design](design-web-policy-rkmpp.md#rkmpp-on-ubuntu-arm64)

- Owned FFmpeg base is `db69d06eeeab4f46da15030a80d539efb4503ca8` (7.1.1). At handoff the four reference Rockchip port commits `7f11f629`, `75cbf9ca`, `d0dcd26c` and `d33db1c8` are staged on `tonycloud/rkmpp-7.1.1` in the dependency checkout. The source review covered x264 alias, private headers and RGA guards. The decoder ownership fix is in progress and requires review before pinning. The MPP source pin is `9b56348cc61393c84662e6d6dd78feae67773a36` (1.3.10). The RK owner's Ubuntu arm64 cross-build is in progress. Confirm its result through the current owner. Temporary research and build material is under `/tmp/tcdesk-rkmpp-research`.
- The saved NanoPi-M6 entry opened an Ubuntu desktop. Keyboard input did not reach the remote desktop after reconnecting. The exact Ubuntu release, architecture, kernel, MPP driver/device nodes and service permissions are unverified. Treat the observation as connection/display evidence only. Recover interactive access and record the actual OS and driver inventory before claiming hardware validation.

| Milestone | Required evidence | Status at handoff |
| --- | --- | --- |
| R1. Dependency variant | Pinned source build, linked H.264/HEVC encoder and decoder registrations, loader dependency inspection, generic package starts without MPP libraries. | Source import, review and cross-build in progress. |
| R2. Native codecs and fallback | Independently encode/decode both codecs on the board and verify frames, dimensions, colors and key packets. Feature-enabled ordinary arm64 host starts and runs a software session without usable MPP. | Pending. |
| R3. Hardware sessions | Test board as host and controller with an independent peer. Record OS/kernel, kernel devices and permissions, actual backend/wire codec, first idle keyframe, size/quality changes, reconnect and fallback. | Pending board inventory and hardware runs. |

## Agentless KVM

The capture machine receives the controlled PC's display through the MS2130/MS2131 UVC device. The capture machine sends keyboard and mouse events to the CH9329 so the controlled PC receives hardware HID input. Scope access to the target the operator is authorized to control. Use the existing session authentication and display/input permission gates. Expose KVM source and device readiness in the UI. Verify capability before presenting an active capture or input mode. Keep KVM implementation and platform-specific device access in feature-specific modules with narrow hooks.

| Milestone | Required evidence | Status at handoff |
| --- | --- | --- |
| K1. Design and device inventory | Confirm host OS and service access, capture format/capabilities and selection, CH9329 adapter identity/configuration and mode, keyboard/mouse mapping, disconnect handling, session routing, permission boundary and UI entry points. | Goal recorded. Physical wiring, device paths, serial parameters, boards and capture settings are unverified. Use hardware evidence before committing interface choices. |
| K2. Integrated session | Through a real authenticated session, see changing video from the second PC and operate its keyboard and mouse through the adapter, with no target agent. Exercise normal desktop center/edges, modifiers, clicks and scroll. Verify view-only sessions cannot deliver input and authenticated control obeys existing permission changes. | Pending design and implementation. |
| K3. Physical lifecycle | Show missing-device and unsupported-format states. Verify that switching, disconnect, input revocation and unplug/replug stop or recover the affected path as appropriate and release held keys/buttons. Record actual devices, wiring, OS and tested video/input behavior. | Pending physical setup and validation. |

## Resume and accept work

1. Read the current repository instructions, inspect both branches, worktrees and dependency pins, and check with each current owner for their last evidence and active resource ownership. Preserve unrelated changes and avoid restarting an existing job or taking its build directory, port or board.
2. Continue the browser, server/native policy and RKMPP tracks with their existing owners. Dispatch KVM architecture and hardware inventory once ownership is settled. Resolve substantive design questions before editing common interfaces.
3. Follow the repository's minimal regression-surface rules and keep existing feature-off paths. Do not run local Flutter Rust Bridge codegen. Delegate defined builds and checks to `check_runner` before setup. Use `file_search` for independent factual lookups. Review pinned source ranges and document any limitations accurately.
4. For each acceptance claim, record revision, environment, command or runtime scenario and observed result. Distinguish source inspection, build/link, unit/integration tests, deployed sessions and physical hardware runs. Name the unrun cases. A stub, registered codec name, cross-build or desktop screenshot cannot satisfy runtime or hardware acceptance.
5. Commit each bounded, reviewed milestone through the main chat and update this record and the server companion with the next concrete action. Keep release publication separate from implementation milestones.
