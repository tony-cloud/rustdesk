# TcDesk Web

TcDesk Web uses the existing Flutter interface and a browser controller written in TypeScript. The tracked controller lives under `flutter/web/js/src`. The source baseline is RustDesk's Web V1 tree at `3742b51d58ae28c6b05a097912bf5a05811a69e5`. The bridge and wire format follow the current repository.

## Build from source

Use Flutter **3.44.9**, Node **22 or later**, Python **3.11 or later**, `protoc` with proto3 optional-field support, and GNU `sed` (`gsed` from Homebrew on macOS). Initialize `libs/hbb_common` and the project's other submodules when checking out the repository.

```sh
git submodule update --init --recursive
python3 flutter/web/js/build_flutter.py --base-href /webui/
```

The build places static files in `flutter/build/tcdesk-web` by default. Use `--base-href /` for a root deployment. Pass `--output` to write a second build into a new directory. The Flutter build applies the 3.44 patches in a temporary project and uses an isolated pub cache. The Flutter SDK supplies CanvasKit. Font downloads happen at build time and are served from the application directory. The font script uses Flutter's pinned, hash-checked fallback bundle and the upstream Roboto Mono font with its SIL Open Font License. [Flutter 3.44.9 dependency manifest](https://github.com/flutter/flutter/blob/3.44.9/DEPS) · [Roboto Mono source](https://github.com/googlefonts/RobotoMono/tree/7bf0b33178844cc7d0c9915b746ece1be7f46bea)

```sh
cd flutter/web/js
npm ci
npm test
npm run build
```

The JS build regenerates types from `libs/base/protos/message.proto` and `libs/hbb_common/protos/rendezvous.proto`. It also generates translations and build metadata from the Rust sources. The protocol and crypto tests cover the 64-bit cursor ID, the rendezvous key-exchange fields, and the v0 and v1 vectors from `libs/hbb_common/src/tcp.rs`. `js/dist/LICENSES.txt` contains the project license and notices for the bundled npm dependencies. The npm lockfile pins their package integrity. `libsodium-wrappers` and `libsodium` come from the [libsodium.js source and build recipes](https://github.com/jedisct1/libsodium.js).

## Connect through a server

For a self-hosted server, open Network settings and enter the ID server and its public key. Set Relay Server explicitly when the relay uses a different hostname, port, or path. The browser uses `/ws/id` for rendezvous and `/ws/relay` for the relay unless the supplied URL includes a path. A host name alone uses secure WebSockets. An explicit `ws://` endpoint is available on loopback for test deployments.

The server can launch the controller with `?id=<device-id>` on the Web application URL. Web launches accept the peer ID and supported session mode. Enter peer credentials in the session dialog. The browser verifies the signed peer ID and negotiates the session cipher before responding to a password challenge. Use a browser-trusted certificate on the public WebSocket endpoints and forward binary WebSocket frames to the rendezvous and relay services. Routes that require API account authorization need an issuer-scoped sign-in flow before the browser can send an account token.

## Browser capabilities

The controller implements relayed remote desktop and camera sessions using the browser's WebCodecs decoders. It probes VP8, VP9, AV1, H.264 and HEVC before advertising them. The latest browser can still reject a particular stream profile. Video uses Flutter's `VideoFrame` handoff when active, with RGBA rendering available through the existing Web bridge. Browser sessions accept 2FA codes. Trusted device enrollment is unavailable. Remote keyboard and pointer input require the peer's permission and use the existing desktop controls.

The source tests cover password retry and 2FA over paired v0/v1 protocol fixtures, and verify that a signed identity for another peer cannot proceed to login. See the [browser controller milestones](design-web-policy-rkmpp.md#browser-controller) for native-host, software codec, clipboard, file transfer, terminal, and deployment acceptance checks.
