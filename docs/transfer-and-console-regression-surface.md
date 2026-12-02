# Transfer and console regression surface

Stage A passed against a released Linux host. Stage B passed live negotiated transfers with the current Linux host and packaged Web client. The sticky policy action bar passed frontend review, build and keyboard checks. The tables cover production files in the four source commits. [December 2 checkpoint](checkpoint-20261202.md)

## Native read windows

| Runtime file | Changed path and reason |
| --- | --- |
| `libs/base/protos/message.proto` | Adds an optional capability response and separate open and grant actions so the browser can request credits on the existing file-transfer connection. Ordinary action and response fields retain their wire format. |
| `libs/base/src/fs.rs` and new `libs/base/src/fs/windowed_read.rs` | Attach optional credit state to the read job and check it before disk or Android provider reads. The same open handle supplies the header and data. The existing read path continues for jobs without credit state and can progress while a windowed job waits. |
| `src/server/connection.rs` and new `src/server/connection/windowed_read.rs` | Advertise capability after authorized file login, route the new messages and hold the reader slot during cancellation. Ordinary send and receive still use their existing handlers, with a guard against reuse of the active windowed job ID. |
| `src/ipc.rs` and `src/ui_cm_interface.rs` | Carry the optional probe and readiness reply, the open and grant commands, and the ordered stop acknowledgment for the Windows service and its connection manager (CM). A mixed installation continues with ordinary reads unless the CM confirms support on the same connection. |

On macOS arm64, 32 `base` tests and one root release-profile cancellation-fence test passed. Windows compilation, installed Windows service and CM behavior, and mixed-version runtime checks remain open. [Native source `51179ea91`](https://github.com/tony-cloud/rustdesk/commit/51179ea91e6660aba6947f61c9209b79794b351b) · [Read-window contract and checks](design-windowed-file-transfer.md)

## Web Stage A pull streaming

| Runtime file | Changed path and reason |
| --- | --- |
| `flutter/lib/models/file_model.dart` | Routes an eligible single regular remote-to-local file through the Web download hook and retires the stream at session close. The native dummy returns control to the existing file transfer call. |
| `flutter/lib/web/bridge.dart`, `flutter/lib/web/web_unique.dart`, `flutter/lib/web/dummy.dart` | Expose and dispatch the Web start and retire hooks, supply native stubs, and let a Web stream handle cancel synchronously. Other cancels follow the existing bridge path. |
| `flutter/web/js/src/bridge.ts` | Connects the picker and the active file session, limits streaming to the current owner, and retires it on file permission loss or account scope change. |
| `flutter/web/js/src/connection.ts` and new `flutter/web/js/src/file_relay_socket.ts` | Select and consume the pull-based relay for eligible file sessions. Waiting for writable capacity before the next read bounds the queue. The existing socket path serves sessions without pull support. |
| `flutter/web/js/src/files.ts` and new `flutter/web/js/src/streaming_download.ts` | Select the single-file path and manage sequential writes, completion after close, and abort. Without a usable picker and pull relay on a supported peer, the single-file fallback uses the Blob download with a 128 MiB cap. |

Source review, protocol generation, TypeScript, 91 Jest tests and the Flutter build passed. Chrome drove Flutter Download against released ARM64 Linux TcDesk `1.5.3` through the released relay. The unpaced 268,435,473-byte download matched SHA-256 `94fa4190b192c4736b14fc260a8fb4a6079eeb2f7aee8bc0a1cd9cb86115c57e`. Holding the first OPFS write stopped reads at 32 blocks, including the write in flight. Release recovered the exact file, and the destination closed before Flutter reported Done. The run used a real OPFS writable via an injected picker and QEMU networking. The system picker, overwrite, physical LAN, and live full-queue cancellation, account revocation, connection reset and oversized fallback checks remain open. [Stage A source `b685a5dea`](https://github.com/tony-cloud/rustdesk/commit/b685a5dea835d695b8861d2688e6881dc3fe1ba0) · [Stage A design](design-web-streaming-downloads.md)

## Web Stage B negotiated credits

| Runtime file | Changed path and reason |
| --- | --- |
| `flutter/web/js/src/bridge.ts` | Routes permission loss to capability revocation and checks the current file-session attempt while the picker or writer is active. |
| `flutter/web/js/src/files.ts` | Tracks the capability on the authenticated connection and selects the negotiated path on either relay transport. Without capability, the Stage A pull path and Blob fallback still apply. |
| `flutter/web/js/src/streaming_download.ts` | Validates the producer header and sends 32-block grants based on writes resolved by the destination. The same writer handles final close and retirement. |

Source review, protocol generation, TypeScript, 106 Jest tests and the Flutter 3.44.9 build passed. Rust 1.75 built the `8d7f6bf4e` Linux ARM64 library, SHA-256 `712f423939158903fb4d1ccc2eac9397b4ff1b2210662b5ea681ff6e4c77cba5`. Native-facing Dart analysis of the shared file model and platform glue found zero errors or warnings. The default command exited 1 for a 2023 `avoid_return_types_on_setters` info at `file_model.dart:385`, then exited 0 with `--no-fatal-infos`. The logs are `/private/tmp/rustdesk-native-file-ui-analyze-20261202.log` and `/private/tmp/rustdesk-native-file-ui-analyze-infos-nonfatal-20261202.log`. This analysis covers the Dart source. [Stage B source `8d7f6bf4e`](https://github.com/tony-cloud/rustdesk/commit/8d7f6bf4ed5952923d20c07cd8298b1611a03643)

The real Linux arm64 host and packaged Web client at `8d7f6bf4e` negotiated capability, open and grants with classic WebSocket forced. Authentication used the normal Web login bridge, and the injected picker provided a real OPFS writable. The unpaced 268,435,473-byte transfer matched the Stage A SHA-256 with 2,049 serial writes and close before `job_done`. Holding the first write stopped a separate transfer at 32 decoded 128 KiB blocks (4 MiB). Both that transfer and a held transfer of the large file recovered with exact hashes. Empty and exact 32-block downloads reached EOF and closed before `job_done`. Numeric-ID cancellation aborted a held write, and the next transfer passed.

Active-transfer permission withdrawal, the visible file-transfer password confirmation, Windows service and CM, the system picker, overwrite, physical LAN and hardware remain unverified. The separate trust fixture passed the rendered password and TOTP flow. [Live transfer evidence](checkpoint-20261202.md#streaming-download-candidate) · [Live acceptance criteria](design-windowed-file-transfer.md#acceptance)

## Console policy actions

| Runtime file | Changed path and reason |
| --- | --- |
| `web/console/src/components/policy/PolicyCard.vue` in `rustdesk-server` | Keeps Publish, Clear, Import and Export visible while scrolling the editor. Editor controls use 10 rem of scroll margin below 640 px and 5 rem at wider sizes so focus clears the bar. The existing action handlers, confirmations, authorization and API paths still apply. |

Source review and the frontend production build passed. Browser Tab traversal at 320, 390 and 1,440 px measured bar heights of 146, 101 and 55 px. The checked first, middle and last controls stayed visible with zero overlap. The final fields, preview and rollback were reachable. The browser confirmation dialogs for clear and restore opened and dismissed with zero policy writes. This run used a frontend preview. The full console API acceptance used the separate embedded server build at `99772c2` with SHA-256 `592151e89cedd9ef306f2d74412b1e53fd43d215df66e3be1e5d34ddb5f1f922`. The frontend evidence is under `/private/tmp/rustdesk-policy-sticky-actions-evidence-20261202/final`. [Console source `fae5be8`](https://github.com/tony-cloud/rustdesk-server/commit/fae5be8a6d62a59fec36402ccd219509bbcc3006) · [Embedded console acceptance](https://github.com/tony-cloud/rustdesk-server/blob/tonycloud/runtime-policy-20261201/docs/implementation-status.md#current-server-console-acceptance)
