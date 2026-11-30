# RustDesk dependency sources

The client and server track their own `hbb_common` revisions. The codec and privacy-window builds fetch RustDesk-specific dependencies from the `tony-cloud` forks below. Public third-party dependencies, including general Rust crates and forks, still use their existing sources.

| Component | Build pin | Source provenance and notices |
| --- | --- | --- |
| Client `hbb_common` | [`c5fd3524562e9675759d9a9be8c10520c1596484`](https://github.com/tony-cloud/hbb_common/commit/c5fd3524562e9675759d9a9be8c10520c1596484) | Based on [`4aa4ed26519b15ede45ca3fa5b955c687b4cd3ae`](https://github.com/rustdesk/hbb_common/commit/4aa4ed26519b15ede45ca3fa5b955c687b4cd3ae), with compile-time `RENDEZVOUS_SERVER` and `RS_PUB_KEY` overrides reapplied. It uses the `TcDesk` profile and reports whether the active WebSocket validated its TLS peer. |
| Server `hbb_common` | [`dd6f4bd3bc1402b3912603fb95702bbe837af1f1`](https://github.com/tony-cloud/hbb_common/commit/dd6f4bd3bc1402b3912603fb95702bbe837af1f1) | Based on [`edefa08b798b7fbf70b274a4cdbf701c9e06f7a3`](https://github.com/rustdesk/hbb_common/commit/edefa08b798b7fbf70b274a4cdbf701c9e06f7a3), with the same overrides. |
| FFmpeg | [`db69d06eeeab4f46da15030a80d539efb4503ca8`](https://github.com/tony-cloud/FFmpeg/commit/db69d06eeeab4f46da15030a80d539efb4503ca8) | Exact upstream [`n7.1.1`](https://github.com/FFmpeg/FFmpeg/tree/n7.1.1) source, including its license files. The vcpkg overlay applies the RustDesk patches and installs the license selected by the FFmpeg configure options. |
| `hwcodec` | [`424b1efe6fe39d9eb3f7319fc6682e19069d54c4`](https://github.com/tony-cloud/hwcodec/commit/424b1efe6fe39d9eb3f7319fc6682e19069d54c4) | RustDesk's FFmpeg hardware codec wrapper at [`ec38ebaf2454269d4c5668a57e3813c6e5541be7`](https://github.com/rustdesk-org/hwcodec/commit/ec38ebaf2454269d4c5668a57e3813c6e5541be7), with the `externals` submodule URL changed to the owned fork. |
| `hwcodec` SDK snapshot | [`8903740a1f47884906a6e347ad3d8d56304d9771`](https://github.com/tony-cloud/externals/commit/8903740a1f47884906a6e347ad3d8d56304d9771) | Exact upstream [`rustdesk-org/externals`](https://github.com/rustdesk-org/externals/tree/8903740a1f47884906a6e347ad3d8d56304d9771) snapshot. AMD AMF, Intel Media SDK, NVIDIA and SDL file-level notices are retained. |
| `rust-webm` | [`d2c4d3ac133c7b0e4c0f656da710b48391981e64`](https://github.com/tony-cloud/rust-webm/commit/d2c4d3ac133c7b0e4c0f656da710b48391981e64) | RustDesk's recording wrapper adds AV1 and codec private data. Both crate manifests declare MPL-2.0. Its `libwebm` submodule remains at `d411c8668dc226d9a3c7433c560dedfcc46fc69c` from [the WebM project](https://chromium.googlesource.com/webm/libwebm/+/d411c8668dc226d9a3c7433c560dedfcc46fc69c). |
| `RustDeskTempTopMostWindow` | [`ecd8d6a139eee76845ea66423fb739af450fda90`](https://github.com/tony-cloud/RustDeskTempTopMostWindow/commit/ecd8d6a139eee76845ea66423fb739af450fda90) | Exact source for the RustDesk Windows privacy-window helper. The fork retains its MIT license. |
| Windows x64 Flutter engine | [`9176a596b1f82625dfe8831edbcc4f2c9dc22da9`](https://github.com/tony-cloud/engine/commit/9176a596b1f82625dfe8831edbcc4f2c9dc22da9) | RustDesk's Flutter 3.24.5 engine build recipe and Windows 7 patches, with the engine's BSD-3-Clause license retained. See the archive provenance below. |

Both `hbb_common` pins retain `RegisterPk.no_register_device` at protobuf field 5 and add matching WebRTC signaling ticket fields at field 1001 in the relevant messages. The upstream `hbb_common`, `hwcodec` and `externals` revisions lack repository-level license files. The forks retain the notices embedded in those sources.

The server builds its API from the workspace's `crates/api-server` and related local crates. [Server fork](https://github.com/tony-cloud/rustdesk-server)

The overlay pins the `tony-cloud/FFmpeg` archive to SHA512 `6a4020c1faca3c14293746e4ef4c5f9a3455aa9bd330fed88947cf13a8bc582396eb4e737cd761c95b2cbfb7f66ac95556f86359d957ef5d2abab563629c2204`. The `tonycloud/rustdesk-7.1.1` branch provides the starting point for a future Rockchip MPP port. [FFmpeg vcpkg overlay](../res/vcpkg/ffmpeg/portfile.cmake)

## Windows engine archive

The Windows x64 build uses a preserved copy of `windows-x64-release.zip` with SHA256 `ec8cabf36ee4ff24c8d98de25b00e70781eb03876265aee84d0fe554a110036e`. The owned release attaches the fork's BSD-3-Clause license and the official Flutter 3.24.5 engine's third-party license bundle alongside the original ZIP. [Owned engine archive](https://github.com/tony-cloud/engine/releases/tag/rustdesk-flutter-3.24.5-windows-x64-archive)

Upstream replaced the release asset in place on 2024-12-01. Its `main` release tag points to `bc374ca81eae3f77329ebf7bc98efadfde10018e`, an older revision than the preserved build recipe. The checksum identifies the historical binary. Its exact source revision is unverified. [Upstream engine release](https://github.com/rustdesk/engine/releases/tag/main)

The preserved engine workflow checks out Flutter `3.24.5` with Depot Tools, applies Windows build fixes and Dart patches, then builds `host_release` with GN and Ninja. It refers to the legacy GitHub-hosted `windows-2019` runner. Its source, workflow and patches are available for a rebuild. [Preserved engine workflow](https://github.com/tony-cloud/engine/blob/9176a596b1f82625dfe8831edbcc4f2c9dc22da9/.github/workflows/flutter-engine-windows-x64-release-build.yml)

## Other binary inputs

The retained Windows build paths still use checksum-pinned upstream USB display-driver and optional printer-driver archives. The USB display archive comes from the `usbmmidd_v2` release of `rustdesk-org/rdev`. The printer driver and adapter come from the `driver` release of `rustdesk/hbb_common`. These packages have separate distribution terms, and their source provenance remains unresolved. [USB display-driver release](https://github.com/rustdesk-org/rdev/releases/tag/usbmmidd_v2) · [Printer-driver release](https://github.com/rustdesk/hbb_common/releases/tag/driver)

## Legacy Web sources and archives

The `tonycloud/archive-web-v1-source` branch preserves the last tracked Web V1 tree at `ee5cdc3155ae4f0eae7a91ed46d81a05dc527859`, including TypeScript and JavaScript sources, build scripts, lockfiles, HTML, and `yuv.wasm`. The repository's AGPL-3.0 license accompanies the snapshot. The V1 README records that this tree is incompatible with the current Flutter sources. [Archived Web V1 source](https://github.com/tony-cloud/rustdesk/tree/tonycloud/archive-web-v1-source/flutter/web/v1) · [Snapshot license](https://github.com/tony-cloud/rustdesk/blob/ee5cdc3155ae4f0eae7a91ed46d81a05dc527859/LICENCE)

The same snapshot contains only a development placeholder for V2. The existing legacy V2 `web_deps.tar.gz` has SHA256 `331f111de15b75b60738084c968ebbb5d351e6154b698d8b8f5736bcfdb40a19`. The upstream console release provides a separate development archive for V1 and V2 with SHA256 `b66011c4fc066b90c46ba0c78884fe5d1a7e5a7fad3dce401300ad893de63818` in the client workflow. The corresponding source revisions and redistribution terms for these archives remain unverified. [Web V2 placeholder](https://github.com/tony-cloud/rustdesk/tree/ee5cdc3155ae4f0eae7a91ed46d81a05dc527859/flutter/web/v2) · [Existing V2 archive](https://github.com/tony-cloud/rustdesk-web-deps/releases/tag/v2) · [Upstream console archive](https://github.com/rustdesk/doc.rustdesk.com/releases/tag/console)
