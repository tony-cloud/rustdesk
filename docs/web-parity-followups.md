# Web parity follow-ups

Full Web parity is open. This page records the behavior to preserve and the live checks still needed. [Source milestones, builds and fixture records](implementation-status.md#browser-client)

## Verified scope and pending checks

| Area | Evidence | Still open |
| --- | --- | --- |
| W3 native pairing | Chromium connected to a released TcDesk 1.5.3 host and exercised live video, pointer, wheel and keyboard input. Synthetic Chromium fixtures exercised VP8, VP9, a resolution change and Opus with WebCodecs disabled. | The rest of the live W3 tools matrix, including broader keyboard input, clipboard, file transfer, terminal and camera where offered. |
| W4 accounts and hosting | A live A/B check verified account cache and session isolation when account A responses arrived after switching to B. The browser About link loaded the license notices from a non-root deployment. | Console Connect via `WEB_CLIENT_URL`, WSS, CORS, MIME and subpath assets in deployment, external request isolation and a second supported browser engine. |
| Browser hardware KVM | A signed synthetic Chromium session exercised first frame, typed key and pointer input, release on blur, capture loss, view-only and legacy-camera rejection. | End-to-end browser pairing with the native KVM host under an authorized lease, with physical UVC video and CH9329 input, including adapter replacement and capture recovery. |

The milestone acceptance matrix remains the checklist for claims about the broader W3 and W4 scope. [Browser controller milestones](design-web-policy-rkmpp.md#browser-controller) · [Browser build and hosting](web-client.md) · [Hardware KVM acceptance](design-hardware-kvm.md)

## Remaining Web V2 parity goals

The December 2024 Web V2 release and the upstream Web toolbar establish the reference behavior for these goals. An item stays open until its applicable browser and peer checks pass. [Web V2 release](https://github.com/tony-cloud/rustdesk-web-deps/releases/tag/v2) · [Upstream Web toolbar](https://github.com/rustdesk/rustdesk/blob/459b4141ee9173583f91029ef039783416db411c/flutter/lib/desktop/widgets/remote_toolbar.dart)

| Goal | Acceptance |
| --- | --- |
| Keyboard and cursor preferences | Reverse mouse wheel, Swap left/right mouse, Swap control-command and Zoom cursor use the per-peer browser settings. Confirm the visible menus, reload, both keyboard sources, sent modifier and mouse edges, and cursor size on a scaled display in Chromium. |
| Quality monitor and true color | Implement the quality monitor toggle and report FPS, throughput, codec and decoded chroma. Verify initial and updated true-color negotiation for supported VP9 and AV1 profiles, and confirm decoded 4:4:4 output. |
| View Mode clipboard | Disable incoming clipboard writes and outgoing clipboard data at login and on entering View Mode, including conversion already in progress. On exit, restore the saved clipboard preference and continue honoring peer clipboard permission. |
| AV1, H.264 and HEVC software decoding | Extend the source-built decoder beyond VP8 and VP9. Verify capability negotiation and changing frames with WebCodecs disabled or the negotiated profile rejected. |
| Single-file download streaming | Stream a single download beyond the current 128 MiB aggregate limit on a supported browser. Verify bounded buffering, an identical checksum, and clean cancellation and disconnect. |
| Trusted-device V2 | Offer Remember this browser when the peer permits it. Use the current token protocol with a browser credential protection design agreed with the maintainer. Verify explicit consent, same-peer recognition, authority and browser isolation, revocation, and ordinary 2FA fallback. |

### Implemented tools awaiting live validation

- File tools need native-peer checks for exact upload and download bytes, folder metadata, skip and overwrite, and cancellation. The ZIP test covers exact bytes and empty directories.
- The single-terminal path needs live shell I/O, resize, close, clipboard and authorization checks, including administrator terminal on Windows. Protocol checks already cover terminal commands and replacement of an ordinary terminal with an administrator terminal.
- Standard camera needs a live native peer with camera permission. Hardware KVM needs a physical lease, UVC capture, CH9329 input and recovery check. Signed synthetic KVM video and input already passed.
- Accounts, groups, address book, presence and audit still need applicable provider, peer and deployment checks. The live Chromium A/B account isolation check already passed.

## Keyboard and touch input

The keyboard menu offers two input sources. The selected source controls event routing, and the peer's platform, version and permissions determine the available keyboard modes. [Browser input](../flutter/web/js/src/input.ts) · [Dart bridge](../flutter/lib/web/bridge.dart) · [Flutter input model](../flutter/lib/models/input_model.dart) · [Native keyboard](../src/keyboard.rs) · [Native capability checks](../src/common.rs)

- **Input source 1** is the default. It uses DOM keyboard events and offers Map or Translate. **Input source 2** uses Flutter keyboard events and offers Map or Legacy. Its viewport focus governs clipboard and input. Web uses the Flutter key event bridge for source 2, with the raw Flutter key path gated off.
- Map and Translate require native peer version 1.2.0 or later. Android peers lack Map. Wayland peers use Map when supported, and iOS peers receive no keyboard injection. The available actions also depend on the session's input permission.
- Map uses target platform codes. The Windows extended scan codes, Linux XKB codes and macOS codes come from the MIT-licensed `rustdesk-org/rdev` revision `0904f23ce496e255461a98848b85c11fa5a62eab` pinned in the lockfile. The tables carry their source and MIT notice. macOS code `0` is valid. [Dependency pin](../Cargo.lock)
- Translate sends one `seq` event per text commit and down and up edges for shortcuts, modifiers, navigation and keypad keys that need physical input. Source or mode changes, blur, permission loss and close release held keys with the mode and code sent on keydown. KVM retains typed physical input and checks the controller lease.
- Remote pinch and pan use `pointer_device_event.touch_event` with native scale and pan start, update and end fields when the Windows or Android receiver supports the gesture. [Native touch sender](../src/ui_session_interface.rs) · [Native input receiver](../src/server/input_service.rs) · [Peer touch dispatch](../src/server/connection.rs)
- Reverse mouse wheel changes wheel, trackpad and Android pan deltas. Swap left/right mouse and Swap control-command retain the remote button or key used on press until release. The control-command option appears when the controller and peer differ in macOS usage. Zoom cursor follows the existing Flutter rendering scale for the peer. [Browser input](../flutter/web/js/src/input.ts) · [Toolbar switches](../flutter/lib/common/widgets/toolbar.dart) · [Cursor rendering](../flutter/lib/desktop/pages/remote_page.dart)

Protocol acceptance includes decoded outgoing protobufs for a non-US layout, right modifiers, macOS code `0`, IME commit, keypad and held-key release on source change. Live Linux verified translated text, mapped keys and held-key release on mode change. A Windows-peer browser fixture verified selecting Input source 2 through the Flutter keyboard menu. Verify Input source 2, a mapped shortcut and an unduplicated paste against an actual native peer. Legacy needs a host that supports it. Record touch behavior on native Windows and Android receivers that support it. [Keyboard source and check results](implementation-status.md#web-keyboard-and-touch-gestures)

## Peer controls

Web peer controls use the native wire branches and permission checks. Requests, responses, credential dialogs and delayed actions belong to the active session and connection attempt. Permission is checked at send time and after asynchronous steps. Some controls need a peer notification or capability update to confirm the outcome. [Dart bridge](../flutter/lib/web/bridge.dart) · [Native commands](../src/ui_session_interface.rs) · [Client receive loop](../src/client/io_loop.rs) · [Peer dispatch](../src/server/connection.rs)

| Control | Behavior contract |
| --- | --- |
| Resolution | Accept the chosen display and an actual supported resolution from the peer. Before 1.2.4, send `misc.change_resolution` for the active display. Use `misc.change_display_resolution` with the display index from 1.2.4 onward. Refresh the UI from peer display state. |
| Privacy mode | Use the modern `misc.toggle_privacy_mode` or legacy option message according to the peer version and capability. Apply `back_notification` success, refusal, and off-state notifications to the confirmed state. Honor the permission and the selected privacy implementation. |
| Virtual displays | Offer this to installed Windows peers that advertise an IDD implementation. Use the advertised state, with IDs 1 through 4 for RustDesk IDD, 0 for Amyuni, and `-1` for turning off all displays. Apply the same privacy gates as the native path. |
| Block local input | Send the Windows block and unblock requests under the matching permission. The native server sends failure notifications and supplies no positive acknowledgment on those paths. Represent the outcome as unknown while awaiting evidence and keep the unblock action available. |
| Elevation | Only offer an explicit elevation action when the Windows peer is portable and keyboard control is permitted. Send the direct or credentialed `elevation_request` for that action. Handle UAC and peer errors, and use `portable_service_running` as the service state. |
| Windows session selection | Accept only offered session IDs as unsigned 32-bit values. Restrict selection to the native display-session path. KVM and terminal sessions have their own session state. |
| Manual OS password | Match the native wake action and delayed Legacy `seq` and Return sequence. Recheck session identity and keyboard permission before sending. Keep the password in memory for the action and discard it on send or cancellation. |
| Administrator terminal | Carry an explicit login intent and separate admin service ID. Use the existing `os_login` dialogs and let the peer enforce administrator authorization, including approval when required. Preserve the stored peer `rememberHash` when a password is omitted. Keep elevated login separate from the ordinary terminal flag and from generic persistent environment variables. |

The native references include the client's resolution and elevation messages, Windows session confirmation, OS wake and password sequence, administrator login intent, and peer-side terminal authorization. [Native commands](../src/ui_session_interface.rs) · [Native client login](../src/client.rs) · [Client notifications](../src/client/io_loop.rs) · [Peer authorization](../src/server/connection.rs)

Protocol acceptance covers accepted, rejected and stale responses, permission loss, and calls from camera and KVM modes. Live Windows UAC, IDD, administrator terminal and session selection still need an authorized Windows host with the applicable capabilities. [Peer controls source and check results](implementation-status.md#web-peer-controls)

## Address book, settings, and clipboard

- **Address book sync.** The Web main view runs an account-scoped sync timer. Sync requires sign-in, address-book initialization, write access and the sync setting. It drains changed IDs within the captured account scope and exports `id`, `username`, `hostname`, `platform`, and eligible `alias` and remembered peer `hash` values. Revision checks, cache isolation and mutation retirement guard account changes. The Dart bridge parses the serialized `mainPeerExists` result as a boolean. [Address-book model](../flutter/lib/models/ab_model.dart) · [Dart bridge](../flutter/lib/web/bridge.dart) · [Browser peer store](../flutter/web/js/src/settings.ts) · [Native peer export](../src/ui_interface.rs)
- **API server warning.** The warning sends a JSON array of candidate API and ID server values to `resolve-api-server:` and expects `url` or `error` in the JSON result. This is a preview, with account state and browser storage writes reserved for applying the settings. [Warning widget](../flutter/lib/common/widgets/api_server_warning.dart) · [Dart bridge](../flutter/lib/web/bridge.dart) · [Browser settings](../flutter/web/js/src/settings.ts)
- **Language and notices.** Web uses generated Rust translation tables. The `default` alias uses the browser locale, and `br` selects Brazilian Portuguese. About links to the generated `LICENSES.txt` relative to the application base. Native `mainGetLicense` supplies custom Windows client metadata. [Browser translation](../flutter/web/js/src/common.ts) · [Native translation](../src/lang.rs) · [Native metadata](../src/ui_interface.rs) · [Notices build](../flutter/web/js/build.mjs)
- **Clipboard.** Web uses the available browser text or image API, with a text fallback when supported. It shows an error if capability or permission prevents transfer. It rechecks the active session and permissions after conversion and before sending or writing. One local paste should send one remote paste shortcut in either keyboard source. [Browser clipboard](../flutter/web/js/src/clipboard.ts) · [Browser input](../flutter/web/js/src/input.ts)

Browser checks covered About under `/webui/`, per-peer collapse across reload, clipboard text writes, visible write-denial feedback and text fallback for malformed images. A signed Chromium fixture confirmed that clipboard text stayed the same when packets were sent after permission loss and after disconnect. Verify a delayed recent-peer sync across an account swap, filtered export, changed-ID draining and both boolean results from `mainPeerExists`. Verify that API preview leaves persisted settings and the account session intact. Clipboard behavior across different browser API capabilities still needs checks. [Settings source and check results](implementation-status.md#web-settings-recent-peer-export-and-clipboard)

Automatic sync only exports recent sessions that authenticated under the current browser account credential. Legacy entries remain visible in Recent, together with entries from a prior sign-in. After signing in with a new credential, start a new session to sync the peer's details. A local alias must be set under that sign-in to sync automatically. To sync the remembered password hash, re-enter the password and choose to remember it.

## Browser limits

- A browser picker that returns files only cannot discover empty local directories. Downloads have a 128 MiB aggregate cap across active jobs and cannot resume. Browser guards keep native filesystem stubs unreachable.
- Voice calls, session recording, screenshots, switching sides, local SOCKS, and trusted-device enrollment stay gated in the browser.
- Control Actions includes **Hide Toolbar**. The visible **Show Toolbar** button restores it, and the browser remembers the setting per peer. Source and bridge checks passed. The live mouse flow is pending. [Toolbar build and check results](implementation-status.md#web-settings-recent-peer-export-and-clipboard)
- Source-built software video decoding supports VP8 and VP9. AV1, H.264, and HEVC require a supported WebCodecs profile and can be unavailable in some engines. Record the actual engine and profile when reporting codec coverage.

[Browser capabilities and restrictions](web-client.md#browser-capabilities)

Record the reviewed revision, build and protocol results, and observed browser and hardware behavior in the implementation status. Complete each live case on the applicable browser and peer. [Implementation status](implementation-status.md)
