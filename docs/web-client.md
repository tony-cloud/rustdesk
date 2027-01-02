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

The server can launch the controller with `?id=<device-id>` on the Web application URL. Web launches accept the peer ID and supported session mode. Enter peer credentials in the session dialog. The browser verifies the signed peer ID and negotiates the session cipher before responding to a password challenge. Use a browser-trusted certificate on the public WebSocket endpoints and forward binary WebSocket frames to the rendezvous and relay services. For classic rendezvous behind a TLS proxy, set `HBBS_TRUSTED_WSS_PROXY` to the proxy address as seen by hbbs. Set `X-Forwarded-Proto`, `X-Real-IP`, and `X-Real-Port` on the proxy from the TLS connection, replacing values supplied by clients. When the server requires an account, sign in through the configured API. Account tokens stay bound to the API path and the full secure WebSocket rendezvous URL that were configured when sign-in began. Changing either setting calls for a fresh sign-in.

Sign in before connecting to add notes to a session on an API server that supports auditing. The session keeps its original account, and the Note action is disabled if that account is no longer active.

## Host the browser build

Build with the base path where the application will be served. For `/webui/`, copy the contents of the build output to that route and keep `network.json` beside `index.html`. Serve both JavaScript extensions (`.js`, `.mjs`) as JavaScript and `.wasm` as `application/wasm`. Serve assets from the same origin, including fonts, CanvasKit, and the codec files.

Update `network.json` in the deployed directory to preconfigure the controller. Omit settings the browser should fill in with its defaults. Use the public rendezvous signing key from the server setup. Network settings saved on the device override the deployment values.

```json
{
  "custom-rendezvous-server": "wss://remote.example.org/ws/id",
  "relay-server": "wss://remote.example.org/ws/relay",
  "api-server": "https://remote.example.org",
  "key": "PUBLIC_RENDEZVOUS_SIGNING_KEY"
}
```

Route the public `/ws/id` WebSocket to hbbs port 21118 and `/ws/relay` to hbbr port 21119. Enable WebSocket upgrades and use a certificate trusted by each controller browser. For custom public paths, supply the full addresses in Network settings or `network.json`. Restrict the rendezvous WebSocket backend to the trusted TLS proxy. [Rendezvous proxy configuration](https://github.com/tony-cloud/rustdesk-server/blob/main/docs/rendezvous-signaling.md#wss-behind-a-tls-proxy)

Set `WEB_CLIENT_URL=https://remote.example.org/webui/` on the server to use the controller from the console. The console appends the device ID through `?id=` or fills a configured `{id}` placeholder. When the API and web app have different origins, add the complete controller origin (scheme, host and port) to the server's `API_CORS_ALLOWED_ORIGINS`. Use HTTPS API addresses for public deployments. [Server deployment documentation](https://github.com/tony-cloud/rustdesk-server/blob/main/docs/deployment.md)

When you open a device while signed in, the new tab may stay blank for up to 10 seconds while the console (`d609a52`) requests a sign-in code. The web client (`ed9eb6c6b`) starts its own 10-second timer when it tries to redeem the code during startup. If either step fails, a same-origin session may keep you signed in. Otherwise, sign in if prompted. Reloading cannot retry a code removed from the URL. Reopen the device from the console for a new code.

When mounting the API under a URL prefix, also route the server’s OAuth callback at `/api/oidc/callback`. The owned server’s OIDC provider registration uses that root path.

## Startup and compression

Deploy the build as a unit, including the original files and their generated `.gz` copies. The API server supports gzip negotiation from `rustdesk-server` commit `08a4f58`. Older hosts can serve the originals uncompressed. Replace both files together and remove stale or manually created `.gz` copies. A stale copy can serve different code to browsers that accept gzip.

The JavaScript client and Flutter engine load in parallel. The client includes English and fetches only the selected non-English translation by its content-hashed filename. The loading screen shows the TcDesk logo until Flutter reports its first frame. **Reload** appears on startup failure or after 30 seconds.

Keep `tcdesk.js` and all its content-hashed JavaScript files together in `js/dist/`. The browser loads libsodium for session encryption when idle after the first frame or as soon as a session needs it. If encryption fails to load, the session reports an error without opening a WebSocket. Reload the page and try again.

After the first frame, the browser checks media support in the background when idle or when a timer fires. A desktop or camera connection can start these checks earlier or wait for checks already in progress. File transfer and terminal sessions skip this wait. If a software decoder fails to load, you may need to reload the page to retry.

### Startup measurements

Both builds used v1.5.15 on the same loopback API server. To repeat the comparison, serve each build at `/webui/` through a proxy that adds 80 ms per request and shares 8 Mbps across responses. Use headless Chrome 159 with `zh-CN` and a 1280 × 800 viewport. Start three fresh browser sessions per build and reload the first two with their caches intact.

Measure from navigation to the second `requestAnimationFrame` callback after `flutter-first-frame` to estimate when the interface appears. Continue recording for two seconds on the baseline. On the optimized build, wait for both codec Wasm downloads to finish and both workers to exit, then record for one more second. No run reached the 10-second wait limit.

The table shows medians. Count completed response bodies as transmitted at the first-frame event and again at the end of each recording. Exclude headers, cache hits and interrupted responses, including a partial codec download in the baseline.

| Build | Cold time | Cold bytes at first frame | Cold bytes total | Reload time | Reload bytes total |
| --- | ---: | ---: | ---: | ---: | ---: |
| Baseline commit `ff7555fd8` | 24.600 s | 21,132,029 | 21,357,465 | 3.733 s | 2,978,679 |
| Optimized build ID `e8b9214c0e37` | 4.780 s | 4,267,022 | 6,761,674 | 0.502 s | 34,700 |

On cold visits to the optimized build, codec requests began 81 to 89 ms after the first frame, after both animation callbacks. Two workers started downloading the two Wasm modules 544 to 607 ms after the frame. Both downloads finished within 2.81 s of that frame. Codec assets accounted for 2,269,216 bytes on cold visits and zero bytes on reload.

Four cold Chrome visits to the production v1.5.5 deployment had a median of 21.19 s. The release and network differed, so use the matched local runs to compare startup performance. These timings exclude remote session setup.

Using Chrome 159 (`zh-CN`, 1280×800) over loopback (80 ms/request, shared 8 Mbps), we tested the signed-in home screen in [CI build `f7308260a`](https://github.com/tony-cloud/rustdesk/actions/runs/53086238298) (artifact `18379568822`). We seeded both the address book and group caches with 1,000 or 10,000 synthetic peers each, using three fresh browsers per size. Median first contentful paint was 200 ms for both sizes. The loading logo and progress indicator appeared. Median time to `flutter-first-frame` itself was 4.608 s and 4.533 s, respectively, excluding both animation callbacks. Chrome loaded only the `zh-cn` locale. Media workers started after both callbacks and codec Wasm downloads finished within 2.73 s of the frame. No ID was set, API refreshes returned empty results and no remote session started.

### Startup with deferred libsodium loading

To isolate the JavaScript change in `dc18dc247`, we kept the Flutter build fixed and swapped only the JavaScript bundles. This separate loopback test used Chrome 159 (`en-US`) with the cache disabled, 10 Mbps down, 2 Mbps up and 80 ms latency. We measured time from navigation to `flutter-first-frame` itself and summed encoded resource body sizes at that event, excluding the navigation document and headers.

Across five cold runs per build, median time fell from 3,850.8 ms to 3,655.7 ms and median payload size fell from 4,240,752 to 3,993,756 bytes. Under the same conditions, the [full CI build](https://github.com/tony-cloud/rustdesk/actions/runs/53043032070) had medians of 3,686 ms and 3,993,982 bytes. Chrome did not instantiate the libsodium Wasm module before the first frame in that build.

In browser tests with mocked WebSockets, blocking the encryption script produced a reload prompt. Cancelling a session while the script loaded left it closed after initialization finished. Neither case attempted a WebSocket connection.

In six cold desktop launches via `?id=` or a simulated console handoff, Chrome 159 (`zh-CN`, 80 ms latency, 8 Mbps) requested the JavaScript containing the libsodium Wasm module 58 to 61 ms before `flutter-first-frame`. We used CI build `4df1348521a8` from commit `881d61cd1`.

Build `67b5719b4cf4` waited for Flutter’s `endOfFrame`. We tested both launch paths with cold and warm caches, unthrottled and with 80 ms latency, 10 Mbps down and 2 Mbps up. In all eight runs, the request began 4.6 to 9.2 ms after `flutter-first-frame`, before the second animation callback. The browser instantiated the embedded Wasm module later. Both media workers started after the second callback. Each launch opened one loopback WebSocket and sent one initial packet. We did not connect to a real peer or test authentication.

## Browser capabilities

The browser negotiates the video codecs it can decode. It uses WebCodecs for VP8, VP9, AV1, H.264 and HEVC when the engine accepts the configuration. The same-origin software decoder supplies VP8 and VP9 through RGBA rendering when WebCodecs is unavailable. AV1, H.264 and HEVC require a supported WebCodecs profile in this build. The controller can select up to eight displays at once.

Desktop sessions support pointer and keyboard control, cursor shapes, chat, display selection, quality controls, and audio when authorized by the peer. Opus playback requires Web Audio and a browser gesture. The browser supplies a software Opus decoder when native Opus decoding is unavailable. During two-factor login, a host offering trusted-device V2 can remember this browser after you enter a verification code and select **Remember this browser**. General settings can forget all trusted-device credentials in this browser. [Browser trusted devices](design-web-trusted-devices.md)

Clipboard access depends on browser permissions and a secure origin. When the remote session has keyboard focus, a paste gesture transfers text or a PNG up to 4 MiB to the peer before sending the paste keystroke. An incoming clipboard update can show a permission error if the browser requires a local gesture.

File transfer uses the browser's picker for uploads and Downloads for incoming files. Directory downloads are ZIP archives, including empty remote directories. Downloads are limited to 128 MiB across active jobs. Browser directory pickers that expose files only cannot upload an empty directory. Web opens one terminal per session. Terminal and camera require support and authorization from the peer.

Hardware KVM uses the gateway’s configured capture and input devices. Choose View only or Control target. The browser waits for the gateway to confirm the target before showing its image. Control requires a displayed frame, keyboard focus and an active input lease. Capture loss clears the image. Physical keys use the target computer’s keyboard layout.

## Codec sources

The build packages `@libav.js/variant-webm-vp9@6.11.9` under `js/dist/codecs/`. The package corresponds to libav.js 6.11.9.0.2 at commit `2baa971a01bdea4545c1c7e4d42855a33d5b8cc2`. It includes FFmpeg 9.0.2, libvpx, and Opus. The codec paths are relative to the bundled JavaScript and use the same deployment origin. [Upstream build instructions](https://github.com/Yahweasel/libav.js/blob/2baa971a01bdea4545c1c7e4d42855a33d5b8cc2/README.md#variants-and-building-libavjs)

The build also packages `tcdesk-video-r1`, a single-threaded Wasm worker for AV1, H.264 and HEVC. It uses the same libav.js ABI, FFmpeg 9.0.2 with its LGPL 2.1 configuration, dav1d 1.5.4, and emfiberthreads 1.3. The worker has a 384 MiB Wasm memory limit. On a cache miss, run Docker with Linux ARM64 support. The wrapper downloads the SHA-256-locked inputs and uses the pinned Emscripten 6.0.5 image to build without network access. `TCDESK_CODEC_CACHE` overrides the default build cache at `~/.cache/tcdesk-web-codecs`.

The new variant ships with its input archives, patches, configuration, notices and offline relink instructions under `js/dist/codecs/tcdesk-video-r1/`. `build.json` records the build inputs and output SHA-256 values. Keep the loader, worker scripts and Wasm in that directory together when deploying or replacing the decoder. The license notices describe copyright terms. Review applicable H.264 and HEVC patent terms separately for the distribution.

For a distributable build, pass the upstream release ZIP to the build wrapper. It verifies the archive and adds only the corresponding sources to `js/dist/codecs/sources/`. The upstream binary release contains the exact archives in `libav.js-6.11.9.0.2/sources/`. Its SHA-256 is `62fdbaad35e49be43f3cd864120b9f540ddc8c4599abef2f26e6c4b0a5d37d3f`. The upstream `make build-webm-vp9` recipe builds the variant from these sources with Emscripten. [Corresponding source release](https://github.com/Yahweasel/libav.js/releases/tag/v6.11.9.0.2)

```sh
python3 flutter/web/js/build_flutter.py --base-href /webui/ \
  --codec-source-archive libav.js-6.11.9.0.2.zip
```

The synthetic access units in `flutter/web/js/codecs/vectors/` cover a keyframe followed by a changed patch for each wire codec. VP9 and AV1 also have separate 4:4:4 samples with alternating chroma at adjacent pixels. `make_vectors.py` regenerates them and records the encoder versions, commands, byte ranges, SHA-256 values and FFmpeg reference pixels in `streams.json`.

The build tests cover password retries and 2FA over paired v0/v1 fixtures, signed peer identity, session replacement, cursor replay, terminal messages and ZIP output. A Chromium codec fixture exercised actual RGBA frames with a resolution change and decoded Opus samples with WebCodecs disabled. See the [browser controller milestones](design-web-policy-rkmpp.md#browser-controller) for the remaining endpoint, browser, and native-host checks.
