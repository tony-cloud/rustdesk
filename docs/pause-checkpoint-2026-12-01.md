# TcDesk pause checkpoint, 2026-12-01

**PAUSED.** Resume only when requested. This checkpoint is current where it differs from the earlier milestone tables. [Client implementation status](implementation-status.md) · [Server implementation status](https://github.com/tony-cloud/rustdesk-server/blob/tonycloud/runtime-policy-20261201/docs/implementation-status.md)

## Source commits at the pause

| Checkout | Branch | Last source commit at the pause |
| --- | --- | --- |
| `/Users/tonylu/git/rustdesk` | `tonycloud/web-policy-rkmpp-20261201` | `3f61424b5b04d1ae3f4ddc488dbaf730be9426e2`, W4 scoped Web accounts, address books and hosting configuration |
| `/Users/tonylu/git/rustdesk-server` | `tonycloud/runtime-policy-20261201` | `66086de420afbe8468d90d3652f2b0636d9eb5f2`, 23-key catalog and predecessor revocations |
| `rustdesk/libs/hbb_common` | `tonycloud/policy-explicit-options-20261201` | `1e4d5ffb0dca4c6cffbd122f8c702402104eb2ec`, explicit display defaults |

Each HEAD matched its local upstream tracking ref, and all three indexes were empty when this checkpoint was prepared. The client history includes `18887e9b4` for the 23-key upgrade, `cb0069135` for native KVM, `6cecc0aa9` for Web absolute mouse movement, `85aa7a219` for W3 media and tools, `deefbd71c` for signed policies and `62d3d5a9e` for RKMPP. Release tags remain at their published revisions.

## Validation recorded before the pause

- **W4 Web accounts.** The exact revision passed 25 tests and a Flutter 3.44.9 build. The runtime check delayed account A's requests, signed in as B, and verified that A's late group and address-book responses and A's `401` left B's data and session intact. Deployed console handoff, external request isolation and a second browser engine remain open.
- **W3 with the released native host.** Chromium authenticated to the released native 1.5.3 host over WSS using signed identity and a password. It showed the changing 1440×900 desktop and verified absolute pointer movement, clicks, wheel input and ASCII typing in Mousepad. Modifier and Unicode input and the remaining live tools matrix are unverified.
- **Native KVM.** The Ubuntu arm64 Flutter/RKMPP app build, 13 Linux module and PTY tests and six native Rust tests passed. An authenticated hardware KVM session, real UVC capture, CH9329 input and physical disconnect and recovery remain open.
- **RKMPP package and fallback.** Exact `62d3d5a9e` built on Ubuntu arm64 with Flutter eLinux 3.24.5 and static MPP and FFmpeg. The actual Debian package ran a Web-controlled 1440×900 session on an ordinary arm64 machine. It selected the software VP9 encoder and accepted a remote click. The package is `/tmp/rkmpp-package-validation-m2/tcdesk-1.5.3-arm64-rkmpp.deb`, SHA-256 `b8b4464172d15efb1961050923d4f7d3115bda12c9bc62807b83dacf50da4470`. The report, screenshots and guest log are under `/tmp/tcdesk-native-w2-20261201/`, with `rkmpp-vp9-session-evidence.json` as the report. Reliable NanoPi-M6 access is still needed. The scoped SSH config lookup found no matching entry. The board's MPP H.264 and HEVC encoder and decoder, UVC and CH9329 behavior are unverified. [RKMPP package instructions](rkmpp-ubuntu-arm64.md)

## Uncommitted work to preserve

### Desktop policy catalog, 33 keys

The candidate adds theme, language, peer card layout, peer sorting, TCP, UDP, IPv6 and WebRTC preferences, relay fallback delay and main-window always-on-top to the 23-key catalog. Client and server copies match. The catalog SHA-256 is `95051e0567fe1b654caeb0cdc62c9e8303ccc66772e43b56c42a1de37ac4cba1`. The shared wire fixture SHA-256 is `f24357af643dff801d44be29d275822021d5dbb068e6a5f9529e4fdd922ac36f`.

The candidate passed four `base` tests, nine client root tests with default features, nine with Flutter, six server tests, the 999 valid relay-delay tenths, one relay parser test and the Vue editor build. Raw preference checks used an isolated `APP_NAME`. Pinned Flutter 3.44.9 / Dart 3.12.2 analysis had 27 baseline diagnostics and zero new errors. These are candidate results from before review follow-ups.

Three findings remain open in the paused source.

1. The Windows system service cannot resolve the active user's explicit UI preferences. Use the existing `SessionDependent` enum when the source depends on that profile and document this telemetry limit. Preserve the distinction between fixed or enforced values and profile-dependent defaults.
2. The TCP backstop helper still blocks on a fixed `N` when the configured policy is a shadowed default `true`. Suppress the legacy backstop only for an actual managed off rule that governs the setting.
3. The relay-delay consumer trims its string before parsing. Apply the same trim when reporting a raw value so the source report agrees with the runtime delay.

`/tmp/tcdesk-desktop-policy-33/` holds `client-files.txt`, `server-files.txt`, `peer-tab.patch`, `hbb-common.patch` and `locales-after-w4.patch`. The client manifest covers `docs/policy-expansion-plan.md`, `flutter/lib/{consts.dart,main.dart}`, `flutter/lib/desktop/pages/desktop_setting_page.dart`, `libs/base/policy/{catalog-v1.json,catalog-v1-23.json,wire-v1.json}`, `libs/base/src/managed_policy.rs`, `src/{client.rs,common.rs,lang.rs,ui_cm_interface.rs,ui_interface.rs}` and `src/managed_policy/{desktop.rs,mod.rs}`. The peer-tab patch identifies the managed-policy hunk in `flutter/lib/common/widgets/peer_tab_page.dart`. The `hbb_common` submodule has pending raw API edits in `src/config.rs` and `src/lib.rs`. The server manifest covers `crates/api-state/policy/{catalog-v1.json,wire-v1.json}`, `crates/api-state/src/policy/{mod.rs,protocol.rs,protocol/tests.rs}` and `web/console/src/components/policy/{PolicyCard.vue,PolicyEditor.vue,policy.ts}`. [Policy expansion plan](policy-expansion-plan.md)

### Windows CI fixes

The pending client changes are `.gitattributes`, `Cargo.toml`, `src/managed_policy/delivery.rs`, the new `src/managed_policy/delivery/windows_console.rs` and `docs/tcdesk-managed-service.md`. The server has its own `.gitattributes` change. LF catalog checkout simulations and the Windows arm64 console reader and dependency graph cross-check passed with Rust 1.75. Ctrl+C during hidden input can leave console echo disabled, as documented in the runbook. The reader adds no global console handler. [Managed service runbook](tcdesk-managed-service.md)

For exact client `85aa7a219`, native policy CI passed on Linux. Full Flutter CI with `upload=false` failed the Windows x64 catalog test and hit an old `winapi` 0.2.8 dependency on Windows arm64. The macOS arm64 job was cancelled twice without obtaining a runner. Remaining targets passed. Rerun the affected CI after the fixes land. The Web workflow is absent from the default branch, which prevents manual dispatch from this branch. [Native policy CI](https://github.com/tony-cloud/rustdesk/actions/runs/46497396308) · [Full Flutter CI](https://github.com/tony-cloud/rustdesk/actions/runs/46497407920)

### Web KVM

The latest 12-path patch against `3f61424b5` is `/tmp/tcdesk-web-kvm-reviewed-20261201/web-kvm.patch`, SHA-256 `3ec3791d008f4421aa2095100bdb58eaa7f59b6ad330c07157809d102d0290da`. The directory retains the source overlay and `source-hashes.sha256`. The patch includes fixes for deferred presses after focus moves, stale frame queue generations and RGBA geometry. Those changes still need review and checks. The revised build stopped during `flutter pub get`, before Dart compilation or output.

The earlier revision passed 28 core tests and a full Flutter browser build. A synthetic v1 session authenticated, acknowledged 64×48 video and decoded eight frames. The earlier screenshot at `/tmp/tcdesk-web-kvm-browser-20261201/runtime-positive-r4/logs/paint-failure.png` shows the rendered pattern and status. One post-run CDP query saw one receipt in round one. The corrected run did not capture the Dart callback. Trace the JS-to-Dart frame receipt and visible paint in a scoped follow-up. Typed KVM input, release, capture loss and browser rejection of the legacy path remain unverified.

### Documentation and local files

- Both `docs/implementation-status.md` files had pending handoff edits before this notice. The new `docs/web-parity-followups.md` is ready to include as the plan for keyboard modes and pointer input, peer controls and administrator terminal and session selection, and recent address-book sync, settings and clipboard. Review the Web KVM patch before assigning those workstreams. [Web parity follow-ups](web-parity-followups.md)
- Keep the worktree and index intact when resuming. Use the exact manifests and patches to identify mixed hunks in shared files and to keep the Web KVM and 33-key changes independently reviewable. Leave `oauth2.toml`, `secret_key.txt` and private validation artifacts local. The `/tmp` paths are retained working evidence and may expire.

## Cleanup and restart

The Web and RK fallback VM (PID `58248`) powered off and its SSH port `22447` closed. The task hbbs/hbbr, WSS and HTTP services and private Chrome exited. The owner verified closure of ports `23114`, `23116` through `23119`, `23443`, `24444` and `24445` and retained the VM disk, configuration, logs and artifacts. The separate Web KVM check owner removed its private Chrome profiles and TLS keys and stopped its build, Node processes and listeners. That owner retained logs, source and previous output. The final process and port audit also confirmed that the task arm64 VM (PID `10692`) is no longer running and SSH port `22339` is closed. No task-owned VM, build, test, server, proxy or Chrome process remains. The task `seed.iso` was gracefully detached from `/dev/disk11`; the image and VM disks remain on disk. Neither task GitHub branch has an active or queued workflow run. User applications and RustDesk on UDP `21119` were left untouched.

On resume, inspect the branches, submodule, pending diffs and artifact paths. Check resource ownership and availability before starting a build, VM, relay, proxy or hardware session. Resolve the three policy review findings and re-review and check the exact Web KVM patch. Resume physical tests when reliable NanoPi-M6 access is available. [Implementation goals and acceptance](implementation-status.md)
