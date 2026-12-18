# TcDesk releases

The `TcDesk release` workflow builds Windows, macOS, Linux, Android and unsigned iOS packages. TcDesk uses the `org.tonycloud.tcdesk` identifier and the `tcdesk://` link scheme. Its packages have a separate installation and profile from official RustDesk. Run it on a branch to check the build and download Actions artifacts. A tag such as `v1.5.3` must match the version in `Cargo.toml`, `flutter/pubspec.yaml` and the reusable build workflow. The tag build assembles a draft only after the required assets are present. Review its files and `SHA256SUMS` before publishing it as the latest stable release.

The Windows EXE and MSI packages and the iOS IPA are unsigned. The workflow uses the fork repository's platform signing secrets for macOS and adds an `-unsigned` suffix to the DMG and CLI ZIP when they are unavailable. Public releases require the dedicated TcDesk signing key for every Android APK. The workflow verifies the package identifier and signing certificate before staging each APK.

Built-in clients that check for updates on startup query the latest stable release in `tony-cloud/rustdesk`. The download button opens that release in a browser. Installing an updated package is a separate action. Older builds retain the update endpoint they were built with.

## Interactive terminal

Download the `rustdesk-cli` file for your system and CPU (`x86_64` or `aarch64`) and verify its hash against `SHA256SUMS`. The CLI uses the same built-in server settings as the app.

- On Windows, rename the downloaded EXE to `rustdesk-cli.exe` and run `.\rustdesk-cli.exe --help` in PowerShell.
- On macOS, extract the ZIP and run `./rustdesk-cli --help` in Terminal.
- On Linux, extract the tar.gz and run `./rustdesk-cli --help`. The archive lists the required shared libraries in `libraries.txt`. If a library is missing, use `ldd ./rustdesk-cli` to identify it and install the corresponding runtime package from your distribution.

Run `./rustdesk-cli terminal <RustDesk-ID>` (on Windows, `.\rustdesk-cli.exe terminal <RustDesk-ID>`) in an interactive terminal. Enter the password when prompted or press Enter to request approval. Type `exit` to disconnect. The remote desktop host needs version 1.4.1 or later with terminal access enabled.

## Host access and release settings

New builds no longer accept a shared password compiled into the client. For offline access, configure a permanent password on each host and follow its approval and two-factor authentication settings. Upgrade older hosts to remove the shared login. Changing a repository secret cannot disable it in installed binaries.

The release accepts the fork's existing `RENDEZVOUS_SERVER`, `RS_PUB_KEY` and `API_SERVER` settings. Keep these settings with the release profile when rebuilding the client.

## Web client

The current release packages native clients. The last tracked Web V1 sources are available in the archive branch. The archived README marks V1 incompatible with the current Flutter sources. [Archived Web V1 source](https://github.com/tony-cloud/rustdesk/tree/tonycloud/archive-web-v1-source/flutter/web/v1)

The previous `web-basic` release used the `v2` archive from `tony-cloud/rustdesk-web-deps`, with SHA-256 `331f111de15b75b60738084c968ebbb5d351e6154b698d8b8f5736bcfdb40a19`. Its source revision, redistribution terms, and compatibility with the current client remain unverified. [Owned dependencies](owned-dependencies.md)
