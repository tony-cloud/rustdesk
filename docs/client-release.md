# TcDesk releases

The `TcDesk release` workflow builds Windows, macOS, Linux, Android and unsigned iOS packages. TcDesk uses the `org.tonycloud.tcdesk` identifier and the `tcdesk://` link scheme. Its packages have a separate installation and profile from official RustDesk. Run it on a branch to check the build and download Actions artifacts. A tag such as `v1.5.3` must match the version in `Cargo.toml`, `flutter/pubspec.yaml` and the reusable build workflow.

A complete release has 47 assets. `SHA256SUMS` lists 45 payloads and `SHA256SUMS.sig` holds its detached signature. Except for v1.5.13, a matching tag push publishes automatically when the full set passes validation. Missing payloads leave a partial draft. A manual run with `stage-draft` selected creates or updates a draft and never publishes. It refuses to stage over an already published release.

The Windows EXE and MSI packages and the iOS IPA are unsigned. The `tcdesk-<version>-unsigned.tar.gz` archive contains only Windows builds and MSI templates. Public releases require the dedicated TcDesk signing key for every Android APK. The workflow verifies the package identifier and signing certificate before staging each APK.

Built-in clients with startup checks enabled query the latest stable release in `tony-cloud/rustdesk`. Eligible installations on Windows (EXE or MSI), macOS (DMG) and Linux (DEB, RPM or Arch packages) offer [**Update**](client-self-update.md) to verify, install and reopen TcDesk with OS authorization. **Download** skips verification and installation. Flutter desktop saves the matching package to Downloads and shows its path. Sciter and Android hand the package URL to the system. Portable copies, apps running from a DMG, Flatpak and AppImage require manual installation. If no package matches, the client hides the button.

Clients through 1.5.9 may still open the release page. Version 1.5.10 introduced direct downloads. Give clients without verified installation or the trusted public key a matching bootstrap build by direct download or managed deployment. They must install it once before they can verify a later update.

## Stage v1.5.13 with local Apple builds

The v1.5.13 tag push builds Windows, Linux and Android only. It neither stages nor publishes a release.

1. Build both macOS DMGs, both macOS CLI ZIPs and the unsigned iOS IPA locally from the tagged commit. Verify macOS signing and notarization. Upload the five files to a v1.5.13 draft with **Pre-release** off. Include the following line once in the draft body, replacing `RUN_ID` and `COMMIT_SHA` with the tag push run ID and full commit SHA.

   ```text
   <!-- tcdesk-tag-release repo=tony-cloud/rustdesk run=RUN_ID sha=COMMIT_SHA -->
   ```

2. Once the hosted build passes, run **TcDesk release** on v1.5.13 with `stage-draft` enabled. Supply the successful push’s `build-run-id` and `build-run-attempt`, the numeric `draft-id` and `apple-sha256`. The last value is the lowercase SHA-256 of the five local checksum lines sorted by ASCII filename, each with a lowercase hash, two spaces, the filename and LF.
3. The workflow verifies both sets of downloads and signs the combined checksums. Check all 47 draft assets and the signature, then add the [release notes](releases/1.5.13.md), preserving the marker. Publish manually.

## Signing release checksums

The [tag workflow](../.github/workflows/flutter-tag.yml) and [promotion workflow](../.github/workflows/release-promote.yml) use a dedicated Ed25519 key to sign release checksums. Desktop clients embed the public key at build time. Builds with an empty or invalid pin offer downloads only. A paid Authenticode certificate is unnecessary for this check. Windows can still warn about an unknown publisher.

1. Generate a dedicated 32-byte Ed25519 seed securely. Commit only the standard Base64 encoding of the corresponding **raw 32-byte public key** as one line in [res/update/tcdesk-release.pub](../res/update/tcdesk-release.pub), ending in LF or CRLF. Build the bootstrap clients from that commit or a descendant. Plan another trusted bootstrap before replacing the pin.
2. In `tony-cloud/rustdesk`, configure the protected GitHub Actions environment `tcdesk-release`. Allow the `master` branch for promotion and protected release tags of the form `v<major>.<minor>.<patch>` for tag staging. Restrict who can create these refs and approve deployments. Except for v1.5.13, tag staging runs on a matching tag push or manual dispatch with `stage-draft` selected. The tag must match the build version.
3. Set the **repository-level Actions secret** `TCDESK_RELEASE_ED25519_SEED_BASE64` in `tony-cloud/rustdesk` to the canonical standard Base64 encoding of the raw seed, with padding and no whitespace. Leave the same name unset in `tcdesk-release` to prevent an environment override. Keep the seed out of source files, logs and artifacts. The [signer](../.github/scripts/promote_client_release.py) rejects a missing seed or a public key mismatch.

Only the two draft staging jobs should consume the seed. Pass the reusable build its named build secrets explicitly and omit the seed. Avoid `secrets: inherit`. The `tcdesk-release` environment gates the staging jobs. Other workflows in the repository can still reference a repository secret, so review changes to workflow files before merging.

The signer sorts payloads by ASCII filename and writes each lowercase SHA-256, two spaces, the filename and LF. It signs the UTF-8 prefix `TcDesk release checksums v1\norg.tonycloud.tcdesk\ntony-cloud/rustdesk\n<tag>\n` followed by the exact bytes of `SHA256SUMS`. Replace `<tag>` with the full tag including `v` and each `\n` with LF. The signature file contains the Base64-encoded 64-byte signature followed by LF. Verify it against the trusted pin and compare the package checksum with both the downloaded bytes and GitHub's asset digest before deployment.

## macOS signing and notarization

The release workflow signs both Intel and Apple silicon builds with a Developer ID Application certificate for team `43FN6K7B4C`. Apple must accept the app, DMG and CLI ZIP before CI uploads the release assets. CI staples and verifies the tickets on the app and DMG. The standalone CLI relies on an online ticket lookup. Nightly builds use the `-unsigned` suffix and skip signing.

Configure these repository-level Actions secrets in `tony-cloud/rustdesk` before running a release.

- `MACOS_G2_P12_BASE64` holds the base64-encoded PKCS#12 export of the Developer ID Application certificate issued by the G2 authority and its private key. Store its password in `MACOS_G2_P12_PASSWORD`. The current certificate expires on January 19, 2028. CI warns when 60 days or less remain. Update both secrets before expiry.
- `TCDESK_NOTARY_KEY_BASE64` holds the base64-encoded `.p8` private key for a dedicated App Store Connect team API key. Store the key ID in `TCDESK_NOTARY_KEY_ID` and the issuer UUID in `TCDESK_NOTARY_ISSUER_ID`.

## Interactive terminal

See the [CLI guide](cli.md) for profiles, accounts, file transfers, forwarding and video commands available in builds from this revision.

Download the `tcdesk-cli` file for your system and CPU (Windows: `x86_64`, `aarch64` or `x86`; macOS: `x86_64` or `aarch64`; Linux: `x86_64`, `aarch64`, `armv7` or `x86`) and verify its hash against `SHA256SUMS`. The CLI uses the same built-in server settings as the app.

- On Windows, rename the downloaded EXE to `tcdesk-cli.exe` and run `.\tcdesk-cli.exe --help` in PowerShell.
- On macOS, extract the ZIP and run `./tcdesk-cli --help` in Terminal.
- On Debian and Ubuntu, install the matching CLI package with `sudo apt install ./tcdesk-cli-<version>-linux-<arch>.deb` after replacing the placeholders. Run `tcdesk-cli --help`. If you have the 1.5.12 bundle, read the [migration steps](cli.md#upgrade-the-1512-debian-bundle) first.
- On Linux, you can also extract the `.tar.gz` archive and run `./tcdesk-cli --help`. The tar.gz archive lists the required shared libraries in `libraries.txt`. If a library is missing, use `ldd ./tcdesk-cli` to identify it and install the corresponding runtime package from your distribution.

The CLI package leaves standalone hosts unchanged. For headless access, all four Linux architectures have a separate `tcdesk-host-<version>-linux-<arch>.deb`. See [host installation](../tcdesk-host/README.md#install-the-debian-package) or [KVM setup](cli.md#set-up-a-headless-linux-gateway). Neither package installs the desktop app.

Run `./tcdesk-cli terminal <RustDesk-ID>` (or `tcdesk-cli terminal <RustDesk-ID>` when installed from the `.deb`; on Windows, `.\tcdesk-cli.exe terminal <RustDesk-ID>`) in an interactive terminal. Enter the password when prompted or press Enter to request approval. Type `exit` to disconnect. The remote desktop host needs version 1.4.1 or later with terminal access enabled.

## Host access and release settings

New builds no longer accept a shared password compiled into the client. For offline access, configure a permanent password on each host and follow its approval and two-factor authentication settings. Upgrade older hosts to remove the shared login. Changing a repository secret cannot disable it in installed binaries.

The release accepts the fork's existing `RENDEZVOUS_SERVER`, `RS_PUB_KEY` and `API_SERVER` settings. Keep these settings with the release profile when rebuilding the client.

Release and nightly desktop packages built in `tony-cloud/rustdesk` embed `API_SERVER` as `TCDESK_POLICY_AUTHORITY`. Use an HTTPS origin such as `https://policy.example.org` without credentials, a path, a query or a fragment. Generic builds leave the authority unset. Changing the secret affects future builds only.

Disclose automatic enrollment in the release notes. On first startup, the installed service requests management from the embedded authority, even when the **Managed service** switch is off. The host must be registered and enabled. A system administrator [selects the ID and approves enrollment](tcdesk-managed-service.md#approve-automatic-enrollment). Legacy requests also require a visual check of two fingerprint excerpts. The service applies signed settings automatically and retains the last verified settings offline.

Update the policy server and console together before enabling [fleet passwords](tcdesk-managed-service.md#authorize-a-fleet-password-before-enrollment). Disclose that a device administrator can authorize a separate password for system administrators by setting the exact embedded authority before enrollment. Only verified requests with that authorization offer password setup. Approval grants no tenant access. Follow the [password removal instructions](tcdesk-managed-service.md#password-lifetime-and-removal) before downgrading.

## VM images and recovery

Deploy matching versions of the rendezvous server, policy API and console before rolling out recovery-capable clients. Keep the HTTPS authority and signing key stable. Include the [migration and image procedure](tcdesk-managed-service.md#move-or-restore-one-device) in the release notes. Existing services sync automatically. Keep image preparation out of installers, upgrades and normal startup scripts.

For a template, use a stopped, isolated installation with default local profiles and no preset remote password. Capture only after successful `--prepare-image` and shutdown. Both that command and `--register-as-new` erase local identities and profile data. The latter is for an isolated copy that needs its own ID. Verify distinct IDs and enrollments on two disposable first boots before distributing the image.

Record the client, server and console versions, image digest, backup reference and policy revision for each rollout. Track replacements and password grants made after the backup. Older clients may reject new records or ignore the prepared-image marker. Keep prepared images and old snapshots offline during rollback. Restore a compatible set in isolation and reconcile later enrollment decisions before reconnecting any host.

## Remote desktop connections and quality monitor

Desktop hosts enable UDP and IPv6 hole punching and WebRTC by default, including on private servers. WebRTC requires protected signaling. Direct negotiation can reveal network addresses to the peer even if the session ultimately uses a relay. Use **Always connect via relay** to avoid direct negotiation. Local opt-outs, managed restrictions and proxy settings still apply.

On desktop or native mobile, enter a peer ID and open **Connection protocol** to save a choice for that peer's next remote desktop connection. **Auto** tries available TCP, UDP (KCP, including IPv6) and WebRTC paths in parallel and allows relay fallback. Selecting UDP or WebRTC prevents fallback to a classic relay. Direct IP and hostname-with-port connections offer only Auto and TCP. QUIC requires a build with `transport-v1` and a configured QUIC relay.

Enable **Show quality monitor** to see the active transport and whether the session is direct or relayed. In **Settings > Display > Quality monitor** (**Display Settings** on mobile), choose a horizontal or vertical layout and preview the position. Adjust the horizontal offset from the right and the vertical offset from the top independently. Each ranges from 0% to 100% of the available space in 5% steps. Set **Size** from 20% to 150%. You can adjust background and text opacity separately. The defaults are 25% for the background and 50% for the text. The monitor shows the peer IP only for direct connections when available. Hide it before sharing screenshots that could expose that address.

Port forwarding has its own transport setting. On private servers, forwarding in Auto skips UDP punching by default. See [gateway direct connections and relay](../tcdesk-host/README.md#direct-connections-and-relay) for headless host settings.

## Web client

The current release packages native clients. The last tracked Web V1 sources are available in the archive branch. The archived README marks V1 incompatible with the current Flutter sources. [Archived Web V1 source](https://github.com/tony-cloud/rustdesk/tree/tonycloud/archive-web-v1-source/flutter/web/v1)

The previous `web-basic` release used the `v2` archive from `tony-cloud/rustdesk-web-deps`, with SHA-256 `331f111de15b75b60738084c968ebbb5d351e6154b698d8b8f5736bcfdb40a19`. Its source revision, redistribution terms, and compatibility with the current client remain unverified. [Owned dependencies](owned-dependencies.md)
