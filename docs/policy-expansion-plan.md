# Managed settings expansion

The next policy milestone preserves enrolled devices' offline settings across a catalog upgrade. After that, add settings in families, verify the installed client behavior, and publish the same catalog in the client and server. This plan extends the [managed settings design](design-web-policy-rkmpp.md#managed-settings). The [implementation status](implementation-status.md#managed-settings) records completed checks and outstanding installation and session checks.

## Inventory and scope

These counts describe the committed 20-key predecessor. The status record tracks progress after that baseline.

| Inventory classification | Entries |
| --- | ---: |
| Supported host restrictions | 12 |
| Supported runtime preferences | 8 |
| Candidates awaiting implementation or consumer evidence | 53 |
| Build-only | 25 |
| Local-admin-only | 40 |
| Outside supported platform or runtime scope | 11 |
| Total | 149 |

The first 20 entries are the expansion baseline. Assess each candidate against its installed desktop consumer and enable it once the runtime, storage, and console checks pass. Keep build identity, installers, branding, credentials and credential stores, approval and verification, trust anchors and endpoints, service controls and recovery, executable and script inputs, and arbitrary paths outside remote policy. Browser, portable, and mobile support requires its own established authority. Report the three existing Flutter display settings as unsupported on Sciter and do the same for each new Flutter-only setting.

## 1. Catalog upgrade and offline restart

The 20-key predecessor is in client commit `deefbd71c37a5f7c787e3644ea862670498029e2` and server commit `e1b3dee9209c4c482dc48f2f246433f250f33778`. The catalog blobs in those commits both have SHA-256 `712b950634b3f917956a40e606255de739e0d81f1de60dbe3c04d556986db2ee`. Keep those bytes for the upgrade fixture.

The 23-key catalog in client commit `18887e9b429fb26be5c0b7534db8a73bff5f4ee6` and server commit `66086de420afbe8468d90d3652f2b0636d9eb5f2` has SHA-256 `f4cc510af5471715b9767c1bd7ab9fcd4e8d9a6f8e56824643c947d64c04e9ca`. The 33-key catalog in client commit `e52a873dbb0dfb29e644900e3c5d8978236404db` and server commit `b719788b4508d4a42f014e974b19fd46f7080257` has SHA-256 `95051e0567fe1b654caeb0cdc62c9e8303ccc66772e43b56c42a1de37ac4cba1`. The client pins the three predecessor catalogs for stored snapshots. Verification checks the signature, authority, enrollment, device, revision, scope, and typed values against the catalog matching the signed digest.

During a client-first upgrade, the client continues to use its verified last known good snapshot until the server upgrade. Sync proofs advertise the current compiled digest. Active delivery requires that digest, and the upgraded server advances the publication revision. A signed revocation can use the last delivered predecessor's digest and must pass the same binding and revision checks. Equal-revision byte identity and the existing compare-and-swap guard on enrollment and sync still apply during administrator cancellation and offline clear. [Native snapshot verifier](../libs/base/src/managed_policy.rs) · [Installed record](../src/managed_policy/mod.rs) · [Sync entry](../src/managed_policy/delivery.rs)

Test client-first and server-first upgrades with enrolled 20-key, 23-key and 33-key clients. Check offline restart with each signed snapshot, rejection of mismatched and tampered snapshots, and retention of the last known good revision when the current server response is incompatible. Then check current-catalog delivery and acknowledgement, signed revocation for the last delivered predecessor, cancellation, and an offline clear while a reply is in flight. Verify that the late reply cannot restore cleared enrollment.

## 2. First Flutter settings

The next-catalog owner can implement these three settings in an isolated checkout while the upgrade work proceeds. Publish the same catalog bytes in both repositories after upgrade, runtime, and console acceptance.

| Policy key | Native consumer and storage |
| --- | --- |
| `sync-ab-tags` | The address-book local boolean labeled **Sort address-book tags**. |
| `filter-ab-by-intersection` | The address-book tag filter's local boolean. |
| `show-monitors-toolbar` | The user display default `show_monitors_toolbar`. Use an explicit user-default reader and writer and resolve it at the monitor toolbar. |

Support default and enforced modes for all three. Apply enforced values at the Flutter control and actual read. A default stays editable and yields to an explicit local choice. Reopen the address book to test sort and filter with multiple tags. Test the toolbar with more than one display. Cover removal of both an omitted preference and an explicit setting equal to the shipped default. [Address book](../flutter/lib/models/ab_model.dart) · [Monitor toolbar](../flutter/lib/desktop/widgets/remote_toolbar.dart)

## 3. Desktop UI, transport, and startup

- Resolve `theme` and `lang` from local `options` at their desktop consumers. Keep system theme and explicit system language, including the stored empty language sentinel, and use compiled language IDs and existing aliases. Keep startup normalization and window broadcasts from persisting effective policy values.
- Resolve `peer-card-ui-type` and `peer-sorting` in `ui_flutter` using a narrow explicit-value accessor. Preserve the locally selected `Status` sort and use finite enums. Keep the raw options map writable so an unrelated preference save preserves both an original value and an omitted key.
- Apply `enable-tcp-punch`, `enable-udp-punch`, `enable-ipv6-punch`, and `enable-webrtc` at their connection gates. Retain force relay, the available transports, the existing self-hosted fallback, and peer verification. Accept `relay-fallback-delay` from 0.1 through 99.9 seconds in tenths. Check that a disabled path is skipped and the permitted fallback connects. Removing the policy restores the existing 2500 ms fallback when the delay is unset. Use `session_dependent` when a peer or negotiated capability determines the result.
- Apply `main-window-always-on-top` in the Windows startup window path when there is no fixed build entry. Verify the initial window after a restart and use a next-start label.

Policy changes to theme, language, peer layout, peer sorting, and the Windows startup window take effect by the next app start. Transport policies apply on the next connection. They control the outgoing TCP, UDP, and IPv6 punch paths and the WebRTC offer and relay race. The rendezvous `disable-udp` option selects the TCP signaling path. When a managed TCP rule turns off the backstop and the round has no other direct transport, the request asks for the normal relay. The client verifies the peer identity on the resulting connection. [Connection gates](../src/client.rs) · [Desktop preference resolver](../src/managed_policy/desktop.rs)

The Windows service reports `session_dependent` for desktop and transport defaults whose effective source depends on the active user's profile. It determines the source of fixed build options and enforced rules without reading that profile.

## 4. Host options and idle disconnect

The 38-key catalog adds `enable-abr` at video session open, `allow-remove-wallpaper` on Windows and Linux at remote desktop authorization, and `keep-awake-during-incoming-sessions` at the existing wake-lock refresh. These booleans support defaults and enforcement. The refresh observes wake-lock changes during authenticated incoming sessions. The existing idle-disconnect timer snapshots its policy when the next remote desktop connection is authorized. [Incoming session handling](../src/server/connection.rs) · [Adaptive bitrate](../src/server/video_qos.rs)

`allow-auto-disconnect` accepts only enforced `true`. A fixed build setting takes precedence. `auto-disconnect-timeout` accepts default or enforced whole minutes in `1..=65535`. A timeout rule only applies if idle disconnect is enabled. An enforced timeout is a maximum and preserves a shorter fixed or already enabled local deadline. The built-in fallback remains 10 minutes. Verify timer behavior with a shorter local value, an omitted local value and a removed rule. [Host settings resolver](../src/managed_policy/host.rs)

The active host handles single-key edits. Bulk options and service configuration sync preserve each receiving profile's stored host values or omissions, including the separate root profile used at the login screen on Linux and macOS. The raw merge reads the saved file under that process's existing configuration lock, so a stale in-memory copy does not replace the saved key. The lock does not serialize independent processes. An unreadable or malformed file stops the managed save. Effective policy stays outside both profiles' writable options. [Config2 storage](../libs/hbb_common/src/config.rs) · [Service synchronization](../src/trusted_devices/config.rs)

## 5. Per-peer session preferences

These rules apply on the next native Flutter desktop connection, including a reconnect. The generic Display page uses the current policy. In an open session, the connection keeps its resolved preferences. A newly enforced rule protects the saved value immediately, and a lock captured by the connection lasts until reconnect.

| Controls | Policy keys |
| --- | --- |
| Display toolbar and overlays | `collapse-toolbar`, `follow-remote-cursor`, `follow-remote-window`, `zoom-cursor`, `show-quality-monitor` |
| Mouse | `reverse-mouse-wheel`, `swap-left-right-mouse` |
| Multiple displays | `displays-as-individual-windows`, `use-all-my-displays-for-the-remote-session` |
| Scrolling and trackpad | `scroll-style` (`scrollauto`, `scrollbar`, `scrolledge`), `edge-scroll-edge-thickness` (`20..=150`), `trackpad-speed` (`10..=1000`) |
| Touch gestures | `touch-mode` remains unsupported pending a native desktop gesture consumer. |

The session resolves fixed, enforced, explicit peer, explicit user display, server default, and shipped fallback values in that order. The twelve rules leave the peer's writable settings separate from the connection's effective choices. Ordinary installed Flutter saves preserve each corresponding TOML leaf or omission, except the leaf the user deliberately changes. Credential issuance and encryption repair also preserve these leaves. [Native display resolver](../src/managed_policy/display.rs) · [Peer TOML storage](../libs/hbb_common/src/config.rs)

On first creation, a managed default prevents a shipped fallback from becoming an explicit peer choice. A fixed or explicit user default can still supply the initial value. For an existing peer file, an absent nested toggle retains the legacy off behavior when policy is clear. An intentional off stores an empty value, and a reset removes the entry. Older files can use omission for either off or inheritance. A shipped fallback skipped at first creation leaves no peer value to restore when a rule is cleared. [Peer TOML storage](../libs/hbb_common/src/config.rs)

Managed follow-cursor and follow-window take effect once an authenticated desktop session confirms support. Follow-cursor can request a visible cursor without saving a new cursor preference. A separately managed or fixed hidden cursor still takes precedence outside view-only mode. Existing display counts, peer capabilities, and input constraints continue to govern the controls. Live acceptance still requires publishing the family in the admin console and verifying the native session, enforced controls, and raw choices after release with a real peer. [Native peer setters](../src/client.rs) · [Session controls](../flutter/lib/common/widgets/toolbar.dart)

## 6. Video negotiation and startup backends

Resolve `custom-image-quality` (`10..=2000`), `custom-fps` (`5..=120`), `codec-preference` (`auto`, `vp8`, `vp9`, `av1`, `h264`, `h265`), and `i444`. Preserve the quality vector's raw shape and the nested FPS, codec, and chroma values through saves. Quality and FPS apply when custom quality is selected. Keep the existing public-relay caps and hardware negotiation. Apply codec and chroma to the `SupportedDecoding` preference fields at initial negotiation and renegotiation while retaining probed abilities. Confirm the negotiated codec, color format, and observed quality or frame-rate behavior. Verify that a raw local `custom` choice can override a server default. [Native quality and negotiation](../src/client.rs) · [Codec preferences](../libs/scrap/src/common/codec.rs)

The four rules support default and enforced modes on installed native Flutter desktop. The existing per-round display preferences capture their values at login and reconnect in this order: fixed build, enforced, explicit peer, explicit generic display, server default, shipped fallback. A current enforcement blocks edits immediately. A lock already captured by the session lasts until reconnect. The console reports `session_dependent` for quality, FPS, codec, and chroma that can negotiate I444. A fixed or enforced I420 choice reports its fixed or enforced source. Sciter and other excluded builds report `unsupported`. The acknowledgement carries source labels alone.

Treat nested FPS and codec as strings. For chroma, only `Y` selects I444 and both `N` and the empty string select I420. A peer quality vector is explicit only if it contains one integer from 10 through `0xFFF`. An integral generic value such as `30.0` is also explicit. Preserve omissions and untouched raw values when storing peer data, including empty and multi-element quality arrays and the stored spelling of I420. Apply the same preservation to credential issuance and encryption repair. On first creation, pass the names of defaulted keys through the raw storage path so an applicable server default suppresses a shipped seed. A fixed or explicit generic value can still seed the peer.

Keep `image-quality` as the custom-mode selector. Preset login omits the custom fields, and live preset selection still resets FPS to 30 where required. Selecting custom mode with a managed numeric preference writes the selector and sends the effective custom values. Opening or closing the dialog leaves both numeric values untouched. Editing a slider writes its own value. The direct quality setter can still select custom mode when allowed, with both intentional leaves written in one save. FPS alone never selects custom. If a save fails or a rule rejects the edit, leave the active round and outgoing options unchanged. For public server connections that are not confirmed direct, quality above 100 becomes 50 and FPS above 30 becomes 30 on the wire. Keep the uncapped preferences and clear an earlier managed FPS target on reconnect before applying the new round.

On initial negotiation and renegotiation, run the existing capability probe and then overlay only the captured `prefer` and `prefer_chroma` fields. Reuse the current session metadata bridge for independently locked numeric, codec, and chroma controls. The exact 50-key predecessor has SHA-256 `e33204b23a8184b5f572b1a1b95cddc12ac5e67613dd90340afd9122bb3a3d59`. Keep it for offline restart and predecessor revocation. Publish byte-identical 54-key catalogs and wire fixtures in the client and server. Automated acceptance covers storage, catalog bounds and upgrade, the outgoing options, relay caps, save failure, reconnect, and capability preservation. Installed acceptance still needs the admin console and a peer to observe the negotiated codec, chroma and frame rate, the locked controls, and restoration after release.

The 59-key catalog adds five backend preferences. Both modes take effect at the next start of the process that owns the backend. Restart the Windows service separately when it owns capture or encoding. Each process verifies the protected machine snapshot at startup, after custom client configuration and sodium initialization. Precedence is fixed build, enforced rule, explicit local choice, server default, then the existing platform fallback. The saved choice remains editable for a default and outside the effective policy value. An enforced rule blocks a current write, including the session texture notification. Clearing a rule and restarting restores the original choice or omission.

| Option | Applicable builds and allowed values | Runtime gate |
| --- | --- | --- |
| `use-texture-render` | Windows, macOS, Linux Flutter, either boolean | Native and Flutter texture selection, with the existing all-displays exceptions. |
| `enable-directx-capture` | Windows native, either boolean | A disabled choice selects GDI before opening a D3D11 device or desktop duplication. |
| `allow-d3d-render` | Windows Flutter with VRAM, either boolean | VRAM decoding, adapter lookup, and Flutter GPU texture registration. Pixel buffers remain available. An enabled local choice starts GPU resources at the next app start if startup had disabled them. |
| `allow-always-software-render` | Linux Flutter, `true` only | Software GL environment set before Flutter startup. |
| `enable-hwcodec` | Windows, macOS, Linux native with hardware codec support, `false` only | Hardware codec and VRAM selection, cached hardware availability, and the hardware probe child. Software H.264 and H.265 decoding can remain available. |

The Linux crash handler retains its existing raw configuration writes. Software GL policy cannot turn off the saved software fallback, and hardware codec policy cannot turn on a codec that crash recovery disabled. Hardware capability filtering leaves the persistent probe cache intact. The RKMPP encoder uses the same hardware cache lookup, and the RKMPP decoder uses the hardware branch of the RAM decoder selector. Software H.264 and H.265 remain eligible through that selector. Missing or unusable policy and unsupported builds retain the original backend paths. [Crash recovery](../libs/base/src/platform/mod.rs) · [Hardware codec selection](../libs/scrap/src/common/hwcodec.rs)

With a current or captured rule, the DirectX control saves in the active host profile. The Linux software GL control saves in the graphical user's profile, which supplies the preference at Flutter startup. A hardware codec edit first saves in the active host profile, then saves the confirmed raw choice in the controller's profile. Without a rule, the controls use the host settings cache and a deliberate edit mirrors the acknowledged choice into the controller profile. The controller can save a local choice when the initial host connection is unavailable. A rejection or missing acknowledgement leaves the controller choice intact. If the host save succeeds and the controller save fails, the settings page reports the partial save so the user can retry. Each save edits one Config2 option from the latest disk file and refreshes that option in the process cache after success. An explicit reset removes the option from its writable profile. [Config2 storage](../libs/hbb_common/src/config.rs)

Installed builds preserve their supported DirectX, software GL and hardware codec options or omissions during passive bulk updates and profile synchronization, including after signed revocation or offline administrative unenrollment and restart. This applies to never-enrolled installed clients as well, so passive whole-map copies no longer import those three preferences. Deliberate control edits use the same single-key path. [Host options](../src/managed_policy/host.rs)

The exact 54-key predecessor has SHA-256 `038a88189f4293b1cb58f1e8df470044a1ea7d95552062dd50a8760df28dbaef`. Keep it for offline startup and predecessor revocation. Verify both modes and polarity limits, writable omission and an explicit shipped default, fixed precedence, rejection of locked edits without a session update, and restoration after revocation and administrative unenrollment. Check an allowed D3D edit after a startup-off choice and rule removal, and confirm that GPU textures become eligible only after restart. Exercise distinct controller and host profiles, an initial connection failure, host rejection, a controller save failure after acknowledgement, and a stale process cache with unrelated values on disk. Exercise an existing hardware capability cache and direct invocation of the probe child, software decode eligibility, and VRAM suppression when raw crash recovery has disabled hardware codecs. Verify the predecessor snapshot and revocation and current delivery with identical catalog and wire fixtures in the two repositories.

Source labels identify deterministic disables and the software GL choice. Hardware allowed by policy remains session-dependent when capabilities, recovery, or negotiation select the actual backend. Texture selection can also depend on display mode. Profile-dependent Windows service sources remain session-dependent when the profile is unavailable. The console shows the current rule and its next-start timing, and acknowledgements carry only source labels. Record actual GDI, DXGI, VRAM, Linux GL, and peer behavior on the corresponding installed builds.

## Restricted settings

Use enforced-only rules for the restrictive booleans in this section. The catalog, server validator, console, and native resolver enforce each setting's allowed direction. Expose each setting only after the consumer checks pass.

| Family | Allowed effect and required coverage |
| --- | --- |
| One-way clipboard and files | `true` only for `one-way-clipboard-redirection` and `one-way-file-transfer`. Capture a host permission ceiling at connection admission. Enforce the direction across text and file subscriptions, file actions, and Windows and Unix clipboard-file forwarding. Exercise both directions and permission changes offered by the host UI. Existing connections retain the restrictions established at admission. |
| Controller view, audio, clipboard, and file copy | `true` only for `view-only`, `disable-audio`, and `disable-clipboard`. `false` only for `enable-file-copy-paste` and `sync-init-clipboard`. Treat initial sync as an export of the controller's clipboard and use the existing export gates. Cover login options, mid-session toggles, subscriptions, queued initial sync, keyboard hooks, multiwindow notifications, and permission changes. Hot reads use resolved in-memory flags. Keep effective flags out of writable `PeerConfig` and preserve view-only precedence over cursor and transfer preferences. |
| Lock after session end | Apply `lock-after-session-end` to the remote lock request. Keep stored OS-password auto-login behind its raw local opt-in. A managed lock setting must never activate that credential flow. Exercise disconnect and auto-login with and without the raw local preference. |
| Privacy mode and terminal persistence | `false` only for `privacy-mode` requests and `terminal-persistent` at session start. Privacy requests and the observed peer state are separate. Reflect the actual denial or failure in the UI and preserve the original preference on acknowledgment. Check whether the terminal survives a disconnect, the initial options, and the outgoing requests. |
| Recent peers in address book | `false` only for `sync-ab-with-recent-sessions`. The sync path can copy password hashes. Verify that disabling it prevents those uploads. |
| Automatic recording | `false` only for `allow-auto-record-incoming` and `allow-auto-record-outgoing` at session start. Preserve manual recording permissions and exercise the existing recording and upload sinks. Recording directories and upload destinations remain local. |

Existing host restrictions continue to cap permissions granted by full access, roles, and in-session controls. Existing authentication and authorization decide whether a connection is admitted.

## Catalog and UI contract

- Define each admitted key once, with the exact option name, type, supported modes, allowed values, platforms, and effect timing. Use finite enums, singleton booleans for restrictive settings, and bounded numeric types. Both validators and the editor must read the allowed polarity from the entry. Reject invalid values and unsupported modes through native verification of signed snapshots and the server's shared validation path. The console's typed controls and JSON import use the same contract. [Canonical catalog](../libs/base/policy/catalog-v1.json)
- Keep a single owner for the canonical client catalog, pinned server copy, console type support, and shared signed fixtures. Verify identical bytes and digest before cross-repository integration. Enable only entries whose consumers and required checks are ready in that catalog revision.
- Keep writable raw data separate from effective values. Report the effective source, use `session_dependent` when a peer or capability determines the result, and show whether the option takes effect on the next connection, next use, or next start. Report `unsupported` for excluded builds and platforms. Source reports contain labels alone.

## Acceptance and ownership

For each family, publish a rule through the real admin GUI and observe the effective source and actual native consumer. Where supported, verify an enforced control is locked and a user can override a policy default. Save an unrelated option, clear the rule, and verify both an original omission and a prior value equal to the shipped default. For per-peer settings, include credential-maintenance saves. For settings that cross the session boundary, check the outgoing message and peer response as well as the local UI. Record the client and server revisions, OS and build, scope, policy revision, GUI result, and runtime outcome for each family. Record installed and hardware evidence separately from compilation and automated tests.

| Work | Owner boundary |
| --- | --- |
| Snapshot upgrade and revocation | Native enrollment/storage owner with the server delivery owner for mixed-version fixtures and revision behavior. |
| Catalog and the first three Flutter settings | `policy_next_catalog` owns matching copies in both repositories and the initial Flutter consumers. Later families coordinate publication through that owner or a single designated successor. |
| Host, per-peer, and controller settings | Each family has one implementation owner. Serialize edits to `src/client.rs`, `src/client/io_loop.rs`, `src/server/connection.rs`, `src/ui_session_interface.rs`, `src/flutter.rs`, `src/flutter_ffi.rs`, `src/ipc.rs`, and `flutter/lib/models/model.dart` with the KVM and Web account owners. |
| Video and backend gating | Coordinate edits to `src/server/video_service.rs` and `libs/scrap` with the RKMPP owner. Use the actual platform backend for acceptance. |

The [status record](implementation-status.md) is the handoff for landed revisions and observed results. Keep the installed macOS and Windows policy checks and real Flutter GUI and peer checks visible there until they run.
