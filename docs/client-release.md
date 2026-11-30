# TcDesk releases

The `TcDesk release` workflow builds Windows, macOS, Linux, Android and unsigned iOS packages. TcDesk uses the `org.tonycloud.tcdesk` identifier and the `tcdesk://` link scheme. Its packages have a separate installation and profile from official RustDesk. Run it on a branch to check the build and download Actions artifacts. A tag such as `v1.5.3` must match the version in `Cargo.toml`, `flutter/pubspec.yaml` and the reusable build workflow. The tag build assembles a draft only after the required assets are present. Review its files and `SHA256SUMS` before publishing it as the latest stable release.

The Windows EXE and MSI packages and the iOS IPA are unsigned. The workflow uses the fork repository's platform signing secrets for macOS and adds an `-unsigned` suffix when they are unavailable. Public releases require the dedicated TcDesk signing key for every Android APK. The workflow verifies the package identifier and signing certificate before staging each APK.

Built-in clients that check for updates on startup query the latest stable release in `tony-cloud/rustdesk`. The download button opens that release in a browser. Installing an updated package is a separate action. Older builds retain the update endpoint they were built with.

## Offline master password

The release build reads the `MASTER_PASSWORD` repository secret during native compilation. The controlled host accepts it through the existing challenge-response login flow, which includes the applicable approval policy, login limits and two-factor authentication. It works without an internet service. Because every installer contains the shared credential, its value can be recovered from the binary.

The release also accepts the fork's existing `RENDEZVOUS_SERVER`, `RS_PUB_KEY` and `API_SERVER` settings. Keep these settings with the release profile when rebuilding the client.

## Web client

The native release has no Web package. The local Web `js` sources and Web build scaffold are missing from the upstream source tree. The previous `web-basic` release used the `v2` archive from `tony-cloud/rustdesk-web-deps`, with SHA-256 `331f111de15b75b60738084c968ebbb5d351e6154b698d8b8f5736bcfdb40a19`. Its source and compatibility with the current client were unavailable for verification. See [owned dependencies](owned-dependencies.md) for other dependency pins.
