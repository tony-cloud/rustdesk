# TcDesk checkpoint, 2026-12-02

The 59-key policy, Web input preferences, View Mode clipboard controls and browser trust are pushed. Keep the published tags at client `v1.5.3` and server `v1.1.16-tony.1`. [Client implementation status](implementation-status.md) · [Server implementation status](https://github.com/tony-cloud/rustdesk-server/blob/tonycloud/runtime-policy-20261201/docs/implementation-status.md)

| Checkout | Branch | Pushed source at this checkpoint |
| --- | --- | --- |
| `rustdesk` | `tonycloud/web-policy-rkmpp-20261201` | `361f811b09d3c66909730a64ff0dee7e5e735fd9` |
| `rustdesk-server` | `tonycloud/runtime-policy-20261201` | `fc9d5bc41a68fddea0c32c43a37a0305eb3eca7f` |
| `rustdesk/libs/hbb_common` | `tonycloud/policy-explicit-options-20261201` | `809a9ee8ef7c303c36b69c56ff9517a421d224e5` |

Check the worktree and current owners before restarting a build or fixture. The paths below refer to local artifacts. Retain the revisions and observations if temporary storage is reclaimed.

## 59-key startup backend policy

Client `e9931e059` and server `fc9d5bc` add `use-texture-render`, `enable-directx-capture`, `allow-d3d-render`, `allow-always-software-render` and `enable-hwcodec`. The current catalog SHA-256 is `ea70e1e952d4740f2342a49417650b8d2f833996643fbd1ba50e0634c0707b9f`. The shared wire fixture SHA-256 is `25aa6b70f2df7275546ff27d113efcfcffc4207397bba7d43be6ef730c87d580`. Both match across repositories. The 54-key predecessor remains supported for offline startup and revocation. The exact patch and input manifest is `/tmp/rustdesk-backend-policy-59.gpfsg2ge/manifest.txt`. [Startup backend contract and acceptance](policy-expansion-plan.md#6-video-negotiation-and-startup-backends)

Passive sync preserves saved DirectX, software GL and hardware codec choices or omissions in the receiving `Config2` profile. Coverage includes never-enrolled installs and offline unenrollment. An explicit edit writes a single leaf, with host acknowledgment when the host owns the setting. If D3D was disabled at startup, an allowed edit needs an app restart before GPU textures become eligible.

- On Rust 1.81.0, the root `managed_` selection passed 24 tests, including six older policy tests outside the narrower module-prefix filter. Eight `base` tests, two `hbb_common` tests, eleven focused server tests and one separate direct profile and hardware-cache probe test passed.
- The Rust 1.81.0 and Flutter 3.44.9 build produced `/private/tmp/rustdesk-backend-policy-59-final2/flutter/build/macos/Build/Products/Release/TcDesk.app`. Its app and service are arm64, with bundle ID `org.tonycloud.tcdesk` and minimum macOS 12.3. The frozen checkout used matching ignored native bridge files. The logs are in `/private/tmp/rustdesk-backend-policy-59-final2/logs/`.
- Flutter 3.44.9 built the Web distribution for `/webui/`. The output and log are `/private/tmp/rustdesk-backend-59-webbuild/web-bundle` and `/private/tmp/rustdesk-backend-59-webbuild/build.log`.
- The Windows compile stopped at SDK dependency setup before RustDesk compilation. A fresh Ubuntu 24.04.5 arm64 QEMU VM is running and build dependencies are being prepared. The Linux compile and installed GDI, DXGI, D3D texture and software GL checks remain open.

## Browser trust

Host `73ad36a5e` keeps browser grants independent. A successful compiled `MASTER_PASSWORD` fallback still permits immediate offline login and disables trusted-device eligibility for that login. Earlier configured and preset passwords retain precedence, and normal MFA and approval rules apply. One persisted host test and four isolated cases using extracted primary-login logic passed. Live TOTP, browser recognition and revocation still need a native host run. The host logs are in `/tmp/rustdesk-trusted-host-checks.2jdQqu/`.

Browser `361f811b0` stores an opt-in grant in IndexedDB under a non-extractable AES-GCM wrapping key. The approved revision 4 patch has SHA-256 `db7d1acf1be95ea0456042b67f83f6842a685aceab93ba51bef2001b83c17afe`. It passed TypeScript and 63 Jest tests. Chrome 158 and WebKit 26 passed real key cloning, ciphertext persistence across reload, concurrent tab setup, account/authority/peer isolation, a Forget race and storage denial. The storage report is `/tmp/trusted-devices-browser.BgxzDa/report.json`. [Browser trust design](design-web-trusted-devices.md)

An earlier Flutter 3.44.9 build with the same trust UI and default paths passed. A signed synthetic Chromium peer verified the rendered unchecked **Remember this browser** control and V2 with empty hardware IDs. A later run stopped when the harness selected Remote ID by an HTML `type` attribute Flutter does not emit. Clicking the rendered field and inserting text kept the value. The logs and build are in `/tmp/rustdesk-web-trust-check.QAMwsU/`. Checkbox submission, reuse after reload, General settings Forget, the localStorage inspection and code-only retry still need the rendered run. Then pair two isolated browser profiles with a native host and use fresh wire session IDs to verify TOTP, recognition and selective revocation.

## Web input and View Mode

Client `07abfaa6c` applies Web mouse, modifier and cursor preferences. `8ceef9ee4` suspends incoming and outgoing clipboard transfers in View Mode. Headless Chrome exercised the rendered UI and encrypted wire with signed synthetic peers. The report, screenshots and case data are in `/private/tmp/rustdesk-web-inputprefs-acceptance-20261202/run/evidence/`.

- Ordinary wheel input changed from `-1` to `+1` when reversed, and the trackpad followed the reversal. Linux peer choices survived navigation and the Windows peer kept its defaults. Input source 1 stayed in Translate and source 2 exercised Windows Map and Legacy, Ctrl/Meta swapping and release on a source change. Mac Cmd+V sent one clipboard payload and one paste shortcut.
- The Adaptive cursor changed from 32×32 with hotspot `(16,16)` to 20×20 with hotspot `(10,10)` for the known 16 px cursor. A held left button retained its original target across a bridge preference change. A separate rendered checkbox check confirmed the stored `Y` value.
- View Mode blocked both clipboard directions and retired a delayed image conversion. Leaving it restored the prior enabled clipboard choice. Denied clipboard permission returned `NotAllowedError`. The fixture recorded zero external requests and page errors.

Earlier signed synthetic fixtures also passed visible Hide Toolbar and Show Toolbar, keyboard menus, paste with both input sources, clipboard-denial feedback, malformed-image text fallback and permission/disconnect retirement. An account UI fixture completed A sign-in, sign-out and B sign-in through the real form, with HTTP 200 and correct account bearers. Its report is `/private/tmp/tcdesk-account-browser.6TOSLL/run1/result.json`. Native peer and physical input effects remain separate acceptance cases. [Web settings history](implementation-status.md#web-settings-recent-peer-export-and-clipboard)

## Next checks

1. Finish the rendered and native-host browser trust flows above. Preserve the actual prompt and wire observations for each action.
2. Finish the owned-source media asset and runtime changes already assigned. The design is in `da94ae8d1`. Seven synthetic codec inputs reproduced with FFmpeg 9, libvpx and libaom. Exercise actual WASM AV1, H.264 and HEVC decoding, VP9 and AV1 4:4:4 output, fallback, quality reporting and Flutter controls on the built Web client. Streaming downloads remain planned. [Web media design](design-web-media.md) · [Web parity work](web-parity-followups.md)
3. Complete the Ubuntu 24.04 arm64 compile and retry Windows with the SDK dependency available. Publish the 59-key catalog in the live console and verify signed delivery, applied-source display, startup backend changes and raw preference restoration on installed Flutter peers. Finish console import/export, rule removal, rollback, group deletion and the administrator authorization matrix. Later restrictive policy families remain planned. [Policy expansion plan](policy-expansion-plan.md)
4. Resume physical RK3588 NanoPi-M6 MPP H.264 and HEVC encode/decode and UVC/CH9329 KVM checks when reliable access to the board and target PC is available. The prior desktop entry gave intermittent control, and usable access credentials are unavailable. [Board evidence](implementation-status.md#rkmpp-on-ubuntu-arm64) · [Hardware KVM acceptance](design-hardware-kvm.md)
