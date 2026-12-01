# Web parity follow-ups

Full Web parity is open. The items below describe observed gaps and planned changes. Each workstream needs implementation, review, and the checks listed here.

## Verified scope and pending checks

| Area | Evidence | Still open |
| --- | --- | --- |
| W3 native pairing | The browser authenticated to the owned native RustDesk 1.5.3 host, received live desktop video, and exercised mouse movement, wheel scrolling, and ASCII keyboard input. Chromium fixtures separately exercised VP8 and VP9 video, a resolution change, and Opus with WebCodecs disabled. | The rest of the live W3 tools matrix, including broader keyboard input, clipboard, file transfer, terminal, and camera where offered. |
| W4 accounts and hosting | Commit `3f61424b5` contains the scoped account and hosting changes. Twenty-five tests passed. A live A/B account check exercised a stale HTTP 401 and confirmed account cache isolation. | The remaining deployment checks, including console Connect, external request isolation, and a second supported browser engine. |
| Browser hardware KVM | The eight-file Web patch is pending review and runtime verification. | Confirm browser pairing, first-frame and capture-loss behavior, and input under an authorized lease. Record physical UVC and HID evidence when hardware is available. |

The milestone acceptance matrix remains the checklist for claims about the broader W3 and W4 scope. [Browser controller milestones](design-web-policy-rkmpp.md#browser-controller) · [Browser build and hosting](web-client.md) · [Hardware KVM acceptance](design-hardware-kvm.md)

## Keyboard and touch input

The browser attaches DOM keyboard handlers regardless of the selected source. Both bridge paths emit Legacy packets, and the Flutter HID mapping only recognizes A through Z. The existing Flutter focus and key handlers already expose the two source choices. The native code defines the version and platform checks and the target code used on the wire. [Browser input](../flutter/web/js/src/input.ts) · [Dart bridge](../flutter/lib/web/bridge.dart) · [Flutter input model](../flutter/lib/models/input_model.dart) · [Native keyboard](../src/keyboard.rs) · [Native capability checks](../src/common.rs)

- Keep **Input source 1** as the default. It uses DOM keyboard events exclusively and offers Map or Translate. **Input source 2** uses Flutter keyboard events exclusively and offers Map or Legacy. Preserve viewport focus in source 2 for clipboard and input permissions. Keep the raw Flutter key path unreachable on Web.
- Gate Map and Translate at native peer version 1.2.0 or later. Android peers do not support Map. Use Map for Wayland peers when supported and suppress injection to iOS peers. Offer only the intersection of the selected source, the peer's capabilities, and the session's input permission.
- Use target platform codes for Map. Derive the Windows extended scan codes, Linux XKB codes, and macOS codes from the MIT-licensed `rustdesk-org/rdev` revision `0904f23ce496e255461a98848b85c11fa5a62eab` pinned in the lockfile. Carry the source and MIT notice with the tables. Treat macOS code `0` as a valid mapping. [Dependency pin](../Cargo.lock)
- In Translate, send committed text as one `seq` event per commit. Use down and up edges for shortcuts, modifiers, navigation keys, and keypad keys that need physical input. Track the mode and code sent on keydown so source changes, mode changes, blur, permission loss, and close release the original key. Preserve the KVM path's typed physical input and lease checks.
- Send remote pinch and pan via `pointer_device_event.touch_event` with the native scale and pan start, update, and end fields. Gate this path on the actual Windows or Android receiver capability. [Native touch sender](../src/ui_session_interface.rs) · [Native input receiver](../src/server/input_service.rs) · [Peer touch dispatch](../src/server/connection.rs)

Acceptance requires tests that decode outgoing protobufs for a non-US layout, right modifiers, macOS code `0`, IME commit, keypad, and a held key during a source change. Exercise both sources against an actual native peer from a browser, including one translated text entry, a mapped shortcut, and an unduplicated paste. Record touch behavior on a receiver that supports it.

## Peer controls

The Dart bridge leaves several native peer control calls unimplemented. Some controls require a peer notification or a fresh capability update before the UI can know the resulting state. Use the native wire branches and permissions, and scope each request, response, credential dialog, and delayed action to the exact active session and connection attempt. Recheck permission at send time and after any asynchronous step. Apply the same guards to events that arrive during replacement, reconnect, or close. [Dart bridge](../flutter/lib/web/bridge.dart) · [Native commands](../src/ui_session_interface.rs) · [Client receive loop](../src/client/io_loop.rs) · [Peer dispatch](../src/server/connection.rs)

| Control | Planned behavior |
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

Protocol fixtures must cover accepted, rejected, and stale responses, permission loss, and calls from camera and KVM modes. Actual Windows UAC, IDD, administrator terminal, and session selection require an authorized Windows host with the applicable capabilities. That host is currently unavailable. Record build and protocol fixture results separately from actual Windows behavior.

## Address book, settings, and clipboard

- **Address book sync.** The recent-session sync switch is visible on Web. The sync timer is limited to the desktop main window, and the Dart loaders for recent address-book candidates and changed peer IDs throw on Web. Run one timer for the Web main view inside the W4 account-scoped operation. Check sign-in, initialization, write access, and the setting before syncing. Drain changed IDs within the captured scope. Export only `id`, `username`, `hostname`, `platform`, `alias`, and an authorized remembered peer `hash`, matching the native address-book payload. Keep the existing revision checks, cache isolation, and mutation retirement. Parse the serialized `mainPeerExists` result as a boolean at the Dart boundary. [Address-book model](../flutter/lib/models/ab_model.dart) · [Dart bridge](../flutter/lib/web/bridge.dart) · [Browser peer store](../flutter/web/js/src/settings.ts) · [Native peer export](../src/ui_interface.rs)
- **API server warning.** The warning asks for `resolve-api-server:` with a JSON array containing the candidate API and ID server values and expects a JSON result with `url` or `error`. Resolve the candidates as a preview. Leave browser storage and the W4 account revision unchanged while the user edits the form. [Warning widget](../flutter/lib/common/widgets/api_server_warning.dart) · [Dart bridge](../flutter/lib/web/bridge.dart) · [Browser settings](../flutter/web/js/src/settings.ts)
- **Language and notices.** Web already uses generated Rust translation tables. Fix `default` to use the browser locale and `br` to select Brazilian Portuguese, following the native locale rules. The native `mainGetLicense` supplies custom Windows client metadata. Add a dedicated About link that resolves the generated `LICENSES.txt` relative to the application base, including non-root deployments. [Browser translation](../flutter/web/js/src/common.ts) · [Native translation](../src/lang.rs) · [Native metadata](../src/ui_interface.rs) · [Notices build](../flutter/web/js/build.mjs)
- **Clipboard.** Select the supported browser text or image API and use a text fallback when available. Show an error when the available capability or browser permission prevents the transfer. Recheck active session and permission after MIME or image conversion and before sending or writing. Send the remote paste shortcut once per local paste, with both keyboard sources tested. [Browser clipboard](../flutter/web/js/src/clipboard.ts) · [Browser input](../flutter/web/js/src/input.ts)

Acceptance requires a delayed recent-peer sync during an account swap, with the retired account unable to populate the replacement account's book or cache. Exercise filtered export, changed-ID draining, and both boolean results from `mainPeerExists`. Verify About from a non-root deployment, API preview without persisted changes or account retirement, and clipboard fallback or visible errors on browsers with different API capabilities.

Automatic sync only exports recent sessions that authenticated under the current browser account credential. Legacy entries remain visible in Recent, together with entries from a prior sign-in. After signing in with a new credential, start a new session to sync the peer's details. A local alias must be set under that sign-in to sync automatically. To sync the remembered password hash, re-enter the password and choose to remember it.

## Browser limits

- A browser picker that returns files only cannot discover empty local directories. Downloads have a 128 MiB aggregate cap across active jobs and cannot resume. Browser guards keep native filesystem stubs unreachable.
- Voice calls, session recording, screenshots, switching sides, local SOCKS, and trusted-device enrollment stay gated in the browser.
- Control Actions includes **Hide toolbar**. The **Show toolbar** button restores it, and the browser remembers the setting per peer.
- Source-built software video decoding supports VP8 and VP9. AV1, H.264, and HEVC require a supported WebCodecs profile and can be unavailable in some engines. Record the actual engine and profile when reporting codec coverage.

[Browser capabilities and restrictions](web-client.md#browser-capabilities)

## Integration order and ownership

Integrate and verify the pending Web KVM patch before starting the three workstreams. If the work overlaps in time, use one coordinated rebase so the typed KVM input, permission, and lifecycle gates survive the shared bridge changes.

| Workstream | File ownership |
| --- | --- |
| Keyboard and touch | Own `input.ts`, the platform key tables, and Flutter input model and viewport focus updates. Supply any bridge changes to the peer-controls integrator. |
| Peer controls | Own `connection.ts` and peer command handling. Assemble the final `bridge.ts` and `flutter/lib/web/bridge.dart` changes from all three workstreams. |
| Address book, settings, and clipboard | Own `common.ts`, `settings.ts`, `clipboard.ts`, the address-book model, and the About UI. Supply dispatcher changes to the peer-controls integrator. |

For each workstream, record the reviewed revision, build result, protocol tests, and live browser or hardware result. A passing source build or wire fixture is evidence for that check. Mark the live matrix complete only after observing its behavior on the applicable browser and peer.
