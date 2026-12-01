# TcDesk checkpoint, 2026-12-02

The owned-source Web media runtime, Web input preferences, View Mode clipboard controls, browser trust and the 59-key policy are pushed. Combined validation for the 72-key policy candidate is in progress. The published tags remain client `v1.5.3` and server `v1.1.16-tony.1`. [Client implementation status](implementation-status.md) · [Server implementation status](https://github.com/tony-cloud/rustdesk-server/blob/tonycloud/runtime-policy-20261201/docs/implementation-status.md)

| Checkout | Branch | Pushed source at this checkpoint |
| --- | --- | --- |
| `rustdesk` | `tonycloud/web-policy-rkmpp-20261201` | `f88a51c64671260a8be99f46d95d593e7c159e05` |
| `rustdesk-server` | `tonycloud/runtime-policy-20261201` | `3c246b25d2c29b001b8cf1e56c77337d4ec835de` |
| `rustdesk/libs/hbb_common` | `tonycloud/policy-explicit-options-20261201` | `204766a354154a4045ced6241a7bc8154734afca` |

Check the worktree and current owners before restarting a build or fixture. The paths below refer to local artifacts. Retain the revisions and observations if temporary storage is reclaimed.

## 59-key startup backend policy

Client `e9931e059` and server `fc9d5bc` add `use-texture-render`, `enable-directx-capture`, `allow-d3d-render`, `allow-always-software-render` and `enable-hwcodec`. The current catalog SHA-256 is `ea70e1e952d4740f2342a49417650b8d2f833996643fbd1ba50e0634c0707b9f`. The shared wire fixture SHA-256 is `25aa6b70f2df7275546ff27d113efcfcffc4207397bba7d43be6ef730c87d580`. Both match across repositories. The 54-key predecessor remains supported for offline startup and revocation. The exact patch and input manifest is `/tmp/rustdesk-backend-policy-59.gpfsg2ge/manifest.txt`. [Startup backend contract and acceptance](policy-expansion-plan.md#6-video-negotiation-and-startup-backends)

Passive sync preserves saved DirectX, software GL and hardware codec choices or omissions in the receiving `Config2` profile. Coverage includes never-enrolled installs and offline unenrollment. An explicit edit writes a single leaf, with host acknowledgment when the host owns the setting. If D3D was disabled at startup, an allowed edit needs an app restart before GPU textures become eligible.

- On Rust 1.81.0, the root `managed_` selection passed 24 tests, including six older policy tests outside the narrower module-prefix filter. Eight `base` tests, two `hbb_common` tests, eleven focused server tests and one separate direct profile and hardware-cache probe test passed.
- The Rust 1.81.0 and Flutter 3.44.9 build produced `/private/tmp/rustdesk-backend-policy-59-final2/flutter/build/macos/Build/Products/Release/TcDesk.app`. Its app and service are arm64, with bundle ID `org.tonycloud.tcdesk` and minimum macOS 12.3. The frozen checkout used matching ignored native bridge files. The logs are in `/private/tmp/rustdesk-backend-policy-59-final2/logs/`.
- Flutter 3.44.9 built the Web distribution for `/webui/`. The output and log are `/private/tmp/rustdesk-backend-59-webbuild/web-bundle` and `/private/tmp/rustdesk-backend-59-webbuild/build.log`.
- The native Linux root library and standalone `scrap` release Cargo checks passed on Ubuntu 24.04.5 arm64 with Rust 1.75 and vcpkg `9e593bb`. The input was client `07abfaa6c` plus the frozen 59-key overlay above, with `hbb_common` `809a9ee`. Both checks finished with unused-code and lint warnings. They covered type checking only. The VM is powered off after the Linux and codec checks and retained for future use. The Windows attempt stopped at SDK dependency setup. Windows compile, installed GDI, DXGI, D3D texture and software GL behavior, and hardware checks remain open.
  - `cargo check --locked --release --lib --jobs 2 --features hwcodec,flutter,unix-file-copy-paste,drm,drm-wake` logged to `/Users/tonylu/.cache/rustdesk/backend-policy-59-linuxvm-20261202/root-linux-cargo-check-vcpkg.log`.
  - `cargo check --locked --release -p scrap --jobs 2 --features drm,hwcodec` logged to `/Users/tonylu/.cache/rustdesk/backend-policy-59-linuxvm-20261202/scrap-linux-cargo-check.log`.

## Browser trust

Host `73ad36a5e` keeps browser grants independent. A successful compiled `MASTER_PASSWORD` fallback still permits immediate offline login and disables trusted-device eligibility for that login. Earlier configured and preset passwords retain precedence, and normal MFA and approval rules apply. One persisted host test and four isolated cases using extracted primary-login logic passed. Live TOTP, browser recognition and revocation still need a native host run. The host logs are in `/tmp/rustdesk-trusted-host-checks.2jdQqu/`.

Browser `361f811b0` stores an opt-in grant in IndexedDB under a non-extractable AES-GCM wrapping key. The approved revision 4 patch has SHA-256 `db7d1acf1be95ea0456042b67f83f6842a685aceab93ba51bef2001b83c17afe`. It passed TypeScript and 63 Jest tests. Chrome 158 and WebKit 26 passed real key cloning, ciphertext persistence across reload, concurrent tab setup, account/authority/peer isolation, a Forget race and storage denial. The storage report is `/tmp/trusted-devices-browser.BgxzDa/report.json`. [Browser trust design](design-web-trusted-devices.md)

Chrome passed all six rendered Flutter trust cases against a signed loopback fixture using TypeScript `361f811b0` and the earlier Flutter 3.44.9 build with matching trust controls. Unchecked TOTP advertised V2 with an empty hardware ID, left trust off and stored no grant. Opt-in stored an encrypted, scope-bound grant. Reload reused the exact bearer with a valid password and a fresh wire session ID. Code-only recovery used a fresh challenge, password and TOTP without sending a bearer or advertising V2. **Forget** in General settings cleared the grant and led to MFA on the next login. A legacy-only peer used ordinary TOTP and showed no trust controls.

The fixture found no token in local or session storage or Dart events. It recorded no page, console or fixture errors and no external requests. The browser and gateway were cleaned up. The report is `/tmp/rustdesk-trust-ui.nnrJtU/run8/result.json`. Native host TOTP, recognition and selective revocation remain open.

## Web input and View Mode

Client `07abfaa6c` applies Web mouse, modifier and cursor preferences. `8ceef9ee4` suspends incoming and outgoing clipboard transfers in View Mode. Headless Chrome exercised the rendered UI and encrypted wire with signed synthetic peers. The report, screenshots and case data are in `/private/tmp/rustdesk-web-inputprefs-acceptance-20261202/run/evidence/`.

- Ordinary wheel input changed from `-1` to `+1` when reversed, and the trackpad followed the reversal. Linux peer choices survived navigation and the Windows peer kept its defaults. Input source 1 stayed in Translate and source 2 exercised Windows Map and Legacy, Ctrl/Meta swapping and release on a source change. Mac Cmd+V sent one clipboard payload and one paste shortcut.
- The Adaptive cursor changed from 32×32 with hotspot `(16,16)` to 20×20 with hotspot `(10,10)` for the known 16 px cursor. A held left button retained its original target across a bridge preference change. A separate rendered checkbox check confirmed the stored `Y` value.
- View Mode blocked both clipboard directions and retired a delayed image conversion. Leaving it restored the prior enabled clipboard choice. Denied clipboard permission returned `NotAllowedError`. The fixture recorded zero external requests and page errors.

Earlier signed synthetic fixtures also passed visible Hide Toolbar and Show Toolbar, keyboard menus, paste with both input sources, clipboard-denial feedback, malformed-image text fallback and permission/disconnect retirement. An account UI fixture completed A sign-in, sign-out and B sign-in through the real form, with HTTP 200 and correct account bearers. Its report is `/private/tmp/tcdesk-account-browser.6TOSLL/run1/result.json`. Native peer and physical input effects remain separate acceptance cases. [Web settings history](implementation-status.md#web-settings-recent-peer-export-and-clipboard)

## Web codec source assets

The codec source assets are pushed as `afe59d14a`. Source review passed for exact patch SHA-256 `552d6d2b08998fc481ae61dd698e67fad1324e1df047a257ce03f4700267869e`. A cold native build and an independent offline rebuild from the packaged sources passed with identical hashes for all five loader, worker and Wasm files. The Wasm SHA-256 is `a26a3bb9170dd781dc4a1c05e295442ac4b1239973ef8ac378d0e39a032ba755`. The decoder-only LGPL build has H.264, HEVC and libdav1d with one unshared 384 MiB Wasm memory. Evidence and the artifact cache are in `/Users/tonylu/.cache/rustdesk/web-codec-native-20261202`. [Web media design](design-web-media.md)

The combined `/webui/` build passed. With WebCodecs disabled, Chrome 158 passed all seven synthetic codec vectors sent directly through `BrowserVideo.push`. Each produced two 64×48 frames, with pixel differences within 6 and the expected chroma, including VP9 and AV1 4:4:4. The build artifact, browser report and build log are `web`, `browser-report.json` and `build.log` in `/tmp/rustdesk-web-media-browser-acceptance-20261202`. Actual Opus decoding and capability reduction when the extra asset is unavailable also passed there.

The native decoder comparison found the same small-frame behavior before and after the runtime patch. Chrome's default hardware decoder rejected some 64×48 inputs; 128×96 inputs decoded, and replaying a keyframe after the requested refresh exercised software fallback. Native pixel comparisons must use the decoder's reported color metadata. No production decoder change was made for these fixture assumptions. The comparison is `/tmp/rustdesk-native-video-compare-20261202/report.json`.

## Web media runtime

Client `f88a51c64` adds owned software decoding and Web codec negotiation. Runtime revision 4 passed source review, protocol generation, TypeScript and 72 Jest tests across 11 suites. The frozen patch is `/tmp/rustdesk-web-media-runtime-r4.j2TBEn/runtime.patch`, SHA-256 `37763a827387266f5a2724988890ad33caa41740f648fe6a97edde59ba5612b7`.

Chrome 158 drove the rendered Flutter UI against a signed synthetic peer. Software decoding passed 12 of 12 cases and played all seven vectors, including VP9 and AV1 4:4:4. Native WebCodecs passed 8 of 8 cases covering NV12 VP9, H.264 and AV1. The fixture used encrypted password and TOTP login and exercised the Display codec, image quality and True color controls, including returning to 4:2:0. Refresh requested a keyframe replay and monitor selection rendered display 2. Frame and pixel checks, screenshots and live FPS, delay and target bitrate confirmed playback. Both runs recorded zero external requests and page errors. The reports are `out-software-v4/result.json` and `out-native-v4/result.json` in `/tmp/rustdesk-web-media-peer.TCdIlS/`.

The full Flutter playback build used revision 3. Revision 4 changed only the diagnostic for a blocked decoder worker. A separate Edge 129 harness bundled the revision 4 TypeScript against the same owned decoder assets and passed all five lifecycle cases. A worker script returning HTTP 403 produced one meaningful error and terminated. The harness also verified close during delayed startup, refresh after filling the 8 MiB per-display queue, rejection of an oversized access unit, and retirement of decoder output and worker handles. Its report is `/tmp/rustdesk-web-media-lifecycle-20261202/browser-report.json`. The temporary browser tab and fixture servers were cleaned up.

## Streaming download candidate

Revision 3 passed source review, 68 Web tests and the Flutter 3.44.9 release build. Its frozen patch is `/private/tmp/rustdesk-streaming-patch.NokZCwpR/web-streaming-downloads.patch`, SHA-256 `21a319b4e0dcab8372b888f327eb0da46e503d166298aac27ae68554df33067b`. It remains isolated from the main worktree while native transfer acceptance is open.

Chrome drove the real Flutter Download action against a signed synthetic peer. An injected picker returned a real OPFS writable. The 268,435,473-byte file matched SHA-256 `b93015c3af501159f96ff96237e7ab056f78d50027288038399a8c24a0b34648`, with 2,049 sequential writes and one close. This took 106.529 seconds at 50 ms nominal block pacing. Empty files, picker denial, held-write overload, signed permission loss, account authority changes and bridge-driven cancellation during close also passed. Logs are in `/private/tmp/rustdesk-web-stream-fixture-20261202`.

An acceptance run against the released native client is in progress in the owned Ubuntu VM. It uses guest-only `hbbs` and `hbbr` from `v1.1.16-tony.1` with loopback SSH and WSS. The system save picker, overwrite of a user-selected destination and unthrottled released-native-host transfer remain open. The earlier unpaced synthetic attempt was inconclusive.

## Restrictive policy candidate

The candidate catalog promotes thirteen restrictions to bring the supported total to 72. Source review, nine focused client catalog tests and eleven focused server tests passed. The combined check with the current catalog, both runtime patches and `hbb_common` at `204766a` is in progress. The catalog and runtime changes are pending that result. [Managed session restrictions](design-managed-session-restrictions.md)

Pushed `hbb_common` commit `ad4ddc1855d4dfee88e7da51f8cecd30297211c5` preserves eight raw peer preference leaves and the saved privacy implementation during passive saves. Its focused regression and source review passed, including the case where the outgoing options table is omitted.

Pushed `hbb_common` commit `204766a354154a4045ced6241a7bc8154734afca` reloads one raw Config2 leaf from disk into the receiving cache. A later legacy save from the GUI preserves the disk value or its absence even if the cache held a stale value before the reload. The helper issues no explicit write. Existing cold Config2 initialization can still run migrations, and the normal GUI path prewarms the cache. Source review and the focused regression passed, including a cached NaN. The log is `/tmp/rustdesk-hbb-reload-v2.GU5y8P/test.log`. The client pin update is still uncommitted.

The frozen controller patch passed source review, four release-profile native localhost tests and four Flutter VM tests. It preserves immediate offline `MASTER_PASSWORD` login, the observed privacy implementation and raw preference, per-round restrictions, delayed OS input on the same channel, manual recording and manual address-book actions. The final delta adjusts only the test fixture. The patch is `/tmp/rustdesk-controller-patches.4fp5sX/controller-final-checked-candidate.patch`, SHA-256 `a7e9cd7f986f7bfed396ad5dd4abbfc3d5c7fc56313bb54daececccdfc2d3418`.

Host revision 4 passed source review. After the host acknowledges an incoming recording change, the GUI reloads the leaf from its own disk profile before reporting success. The local fallback applies only before sending and only when the process can prove it owns the profile. A missing acknowledgment returns an error. The frozen patch is `/tmp/rustdesk-host3-e3240bd21-v4.patch`, SHA-256 `53722677ca8c2d3d2b89bffef782a2528d85600be94845a3b544b011f38fed90`.

The earlier host fixture passed five focused runtime tests with both software-only and native `hwcodec,flutter,unix-file-copy-paste` release profiles on macOS arm64. It used the 59-key catalog with injected restrictions and exercised directional restrictions, raw preference preservation and actual VP9 recorder closure across ordinary frames, static refresh and encoder restart. The native run used Rust 1.90.0, Flutter 3.47.7 and the pinned vcpkg tree. Nine extracted Sciter callback cases also passed. The host logs are in `/tmp/rustdesk-host3-release-e3240bd21-source/logs/`. The standalone attempt to compile the new write route stopped because its overlay omitted the controller match arms required by `ad4ddc18`. The running combined check includes those arms.

## Next checks

1. Pair two isolated browser profiles with a native host and use fresh wire session IDs to verify TOTP, recognition and selective revocation. Preserve the prompt and wire observations.
2. Finish released-native streaming acceptance and verify the system save picker and overwrite at a user-selected destination. Continue live Web media and tools checks against native hosts. The signed playback fixture covers native WebCodecs on Chrome for the NV12 formats listed above. Native WebCodecs VP8, HEVC and I444 remain outside that evidence. [Web media design](design-web-media.md) · [Web parity work](web-parity-followups.md)
3. Finish the combined 72-key check. Retry the Windows compile with the SDK dependency available. Publish the 59-key catalog in the live console and verify signed delivery, applied-source display, startup backend changes and raw preference restoration on installed Flutter peers. Finish console import/export, rule removal, rollback, group deletion and the administrator authorization matrix. [Policy expansion plan](policy-expansion-plan.md)
4. Resume physical RK3588 NanoPi-M6 MPP H.264 and HEVC encode/decode and UVC/CH9329 KVM checks when reliable access to the board and target PC is available. The prior desktop entry gave intermittent control, and usable access credentials are unavailable. [Board evidence](implementation-status.md#rkmpp-on-ubuntu-arm64) · [Hardware KVM acceptance](design-hardware-kvm.md)
