# TcDesk self-update design

**Proposed behavior.** On an eligible installation, **Update and restart** downloads the right package, verifies it, installs it and reopens TcDesk. Show the installed and offered versions, download size and restart warning before the click. Keep **Release notes** separate. Only that link opens the release page. Users never have to choose a file from GitHub. The operating system can still ask for authorization.

**Available today.** [Download](client-release.md) selects a package and leaves installation to the user. The [fork release check](../src/common/fork_update.rs) separates the page from the asset. The [Flutter desktop downloader](../flutter/lib/desktop/desktop_update.dart) checks the URL, length and file format. These checks cannot establish who published the binary. The [in-app installer](../src/updater.rs) is disabled and its [metadata source](../src/updater/artifact.rs) still targets upstream RustDesk. Windows 1.5.10 is unsigned. The installer contract and rollout below are proposals.

## What happens after the click

1. Show progress through download and verification, with **Cancel** until installation starts. Leave the current version running on cancellation, network failure or insufficient space. Offer **Retry** for temporary failures. Explain an unsupported package or failed verification in the app. Never fall back to a file list or run a file from Downloads.
2. Defer installation while any user has an incoming or outgoing desktop, transfer, tunnel or terminal session. Explain which kind of activity is blocking the restart. Offer **Install when idle** or **Later**. Only an explicit choice to wait authorizes a later restart. A silent deployment returns busy for the deployment tool to retry within its maintenance window.
3. Acquire one installation lock per target. Recheck the installed version, policy, offer, permissions and all sessions under the lock. Briefly block new sessions during the switch. If idle state cannot be established, defer. Request native authorization as needed, then close the UI gracefully and stop only affected services. A denied prompt leaves the old version available.
4. Wait for the installer, check the installed version and identity, and verify that previously running services respond over local IPC. Reopen the user's app in the original user session for an interactive update. Report the result across restart, including any pending reboot. Headless deployment never opens a desktop.

Honor `enable-check-update` for startup checks and the [custom-client exclusion](../src/common.rs). Enforce `disable-installation` in the UI, installer and privileged helper. Keep scheduled installs off unless separately permitted by `allow-auto-update` and local administration. Enrollment alone grants no installation rights. A peer, deep link or policy response cannot supply a command, installer path, arguments or download origin.

## Choose the package

Use the installed product, distribution channel, package owner, UI variant and **package architecture**. An x64 Windows application on ARM64 stays x64. An Intel Mac application running under Rosetta stays Intel. For a portable build, use its binary architecture. Avoid switching channels or installing a different product when detection fails. If there is no unique match, show the reason on a manual check and omit the update action.

The [tag workflow](../.github/workflows/flutter-tag.yml) and [promotion inventory](../.github/scripts/promote_client_release.py) define the following filenames. Unless a full name is given, prefix the suffix with `tcdesk-<version>-`. Here `A` means `x86_64` or `aarch64` and `N` is the numeric package release. Exclude the unsigned Windows build archive, SBOM and checksums from package selection.

| Installation | Package or channel | Proposed action |
| --- | --- | --- |
| Windows Flutter | `A.exe` or `A.msi` | Match the running executable to the installed path. Read the [EXE registration](../src/platform/windows.rs) (`WindowsInstaller=0`) or [MSI registration](../res/msi/Package/Components/Regs.wxs) (`1`). Stop on a missing or invalid installed marker. Use the same installer family and scope. |
| Windows Sciter | `x86-sciter.exe` | Keep 32-bit Sciter, including under emulation. Use the same verified EXE flow. |
| Windows portable or Quick Support | Matching EXE, independent of any installed copy | Offer **Download** for a portable replacement. Preserve launch mode. Never convert it to a service installation during an update. |
| macOS app | `A.dmg` | Verify the disk image and enclosed app, mount read-only and replace the installed bundle through the authorized helper. Leave copies running from a DMG in download-only mode. |
| Linux Flutter, system package | `A.deb`, `N.A.rpm`, `N.A-suse.rpm` or `N-x86_64.pkg.tar.zst` | Confirm which package owns the executable. Use [APT](https://www.debian.org/doc/manuals/debian-handbook/sect.apt-get.en.html), [DNF](https://dnf.readthedocs.io/en/latest/command_ref.html), [Zypper](https://manpages.opensuse.org/Tumbleweed/zypper/zypper.8.en.html) or [pacman](https://man.archlinux.org/man/pacman.8.en), respectively. Preserve RPM variant and package-manager trust settings. |
| Linux Flutter, Flatpak or AppImage | `A.flatpak` or `A.AppImage` | Update the installed [Flatpak](https://docs.flatpak.org/en/latest/flatpak-command-reference.html) ref from its existing trusted remote, or hand a verified bundle to the host installer for a local bundle install. Preserve user/system scope. Replace a writable, user-owned AppImage atomically after exit, keeping its mode. Otherwise offer download only. |
| Linux Sciter | `x86_64-sciter.deb`, `armv7-sciter.deb` or `x86_64-sciter.flatpak` | Follow the corresponding Linux manager path. Never substitute a Flutter package. |
| Terminal CLI | `rustdesk-cli-<version>-windows-A.exe`, `rustdesk-cli-<version>-macos-A.zip` or `rustdesk-cli-<version>-linux-A.tar.gz` | An explicit CLI update fetches only the CLI. Validate archive contents and replace the owned executable after exit. Leave managed paths to the deployment tool. |
| Headless Linux host | Separate [host workflow](../.github/workflows/tcdesk-host.yml), `x86_64` or `aarch64`, standard or KVM | Use administrator deployment of the matching host DEB or archive. Keep client releases out of this path until the host publishes its own signed feed. |
| Android sideload | `x86_64-signed.apk`, `aarch64-signed.apk`, `armv7-signed.apk` or `universal-signed.apk` | Match the installed ABI or universal track. Check [package ID, signing lineage and increasing version code](https://developer.android.com/google/play/app-updates). Split APK version offsets can make the universal build older. Use [PackageInstaller](https://developer.android.com/reference/android/content/pm/PackageInstaller.Session) and honor any required user action. |
| Android Play or managed distribution | Original store or device manager | Use [Play in-app updates](https://developer.android.com/guide/playcore/in-app-updates) where available, or enterprise management. Never switch a Play installation to a GitHub APK. |
| iOS | Original App Store, TestFlight or [managed distribution](https://support.apple.com/guide/deployment/distribute-managed-apps-dep575bfed86/web) | Offer the configured distribution channel when available. Exclude `aarch64-unsigned.ipa` from in-app updates. Follow [Apple's software requirements](https://developer.apple.com/app-store/review/guidelines/#software-requirements). |
| Web | Hosting origin | The [current release](client-release.md#web-client) has no web package. A hosted client can offer **Reload** after sessions end when a new deployment is available. |

## Installer contract for administrators

The proposed signed TcDesk installer provides the same flags on Windows (the installer EXE and its launcher), macOS and Linux (a standalone `tcdesk-installer`). These examples describe a future release. MSI, DMG, DEB and other native packages keep their own installation syntax.

The deployment tool verifies the signed manifest for the approved version and selects one entry using the package table above. For a fresh install use the native CPU and the administrator's chosen package family. Stage the manifest, signature and matching package beside the installer in an administrator-controlled directory. Verify the installer itself against the trusted release key before launch. The installer independently checks policy, selection, local files and signatures. Reject ambiguous matches, links and missing files. Accept no URL, script or external command as input.

- `--install` opens interactive setup for a new install or an in-place upgrade.
- `--install --silent` and `--silent --install` perform the same action without setup UI, toasts, tray launch, forced restart or elevation prompt. Require an already authorized deployment account. Reject `--silent` alone, unknown switches and conflicting actions with a usage error.
- On Windows keep [`--silent-install`](../src/core_main.rs) as a compatibility alias, including its `printer=0`, `printer=1` and `debug` options. Preserve no-argument portable startup. Explicit install requests denied by policy must report failure instead of starting a portable session.
- An already healthy installation of the requested version succeeds without changes. Refuse a downgrade, product change or installer-family switch. For a user-initiated update, obtain [Windows authorization](https://learn.microsoft.com/en-us/windows/security/application-security/application-control/user-account-control/how-it-works) before invoking the verified silent step.

On macOS the installer verifies and mounts the DMG and installs the app through the authorized helper. On Linux it calls the matching package manager with fixed arguments or replaces the owned AppImage. For an unattended deployment from the staged directory on either platform, run the following command under the authorized account. If authorization would require a prompt, exit with `4` before changing anything.

```sh
./tcdesk-installer --install --silent
```

For interactive setup in PowerShell, set `$version` to the signed x64 release you staged and run the EXE.

```powershell
& ".\tcdesk-$version-x86_64.exe" --install
```

For managed EXE deployment, use an elevated PowerShell process and return the installer result to the deployment tool.

```powershell
$setup = Start-Process ".\tcdesk-$version-x86_64.exe" -ArgumentList '--install','--silent' -Wait -PassThru -ErrorAction Stop
exit $setup.ExitCode
```

For MSI deployments use [Windows Installer](https://learn.microsoft.com/en-us/windows-server/administration/windows-commands/msiexec) directly.

```powershell
$msi = (Resolve-Path -LiteralPath ".\tcdesk-$version-x86_64.msi" -ErrorAction Stop).Path
$setup = Start-Process msiexec.exe -ArgumentList "/i `"$msi`" /qn /norestart LAUNCH_TRAY_APP=N" -Wait -PassThru -ErrorAction Stop
exit $setup.ExitCode
```

On all three desktops the TcDesk installer waits for completion and returns `0` for success, `2` for invalid arguments, `3` for policy denial, `4` for missing authorization, `5` for verification or compatibility failure, `6` for busy, `7` for cancellation and `1` for other failures. Direct MSI deployment preserves [Windows Installer results](https://learn.microsoft.com/en-us/windows/win32/msi/error-codes), including `3010` (restart required) and `1641` (restart initiated). Record the stage, version and result without credentials or signed URLs.

## Release trust and implementation

1. Adapt the [metadata generator](../res/update/generate_update_metadata.py) and [Rust verifier](../src/update_metadata.rs) for `tcdesk-update.json` and its detached `.sig`. Use a dedicated TcDesk Ed25519 signing key, signature context and pinned public key ID, separate from upstream, enrollment and server keys. Ship a new trusted key before rotating signers. Bind the app `tcdesk`, package ID `org.tonycloud.tcdesk`, stable version, exact tag and publication time. Each unique `(platform, arch, format)` entry binds filename, HTTPS URL, byte size and SHA-256. Give Sciter, SUSE RPM, CLI and universal APK distinct selectors.
2. Generate metadata after platform signing and notarization in both release paths. Include the macOS and Linux installer binaries as separate signed entries for each supported CPU. Update the promotion script's fixed asset counts, allowed names, checksums and draft validation. Independently verify the signed manifest against final downloadable bytes and the expected package matrix before publishing. Reject duplicates, missing packages, mismatched tags and unsigned install targets. Keep the signing key in a protected release job. `SHA256SUMS` alone cannot authorize an installation.
3. Extend [release selection](../src/common/fork_update.rs) and [verified artifact lookup](../src/updater/artifact.rs). Accept only a newer stable release from `tony-cloud/rustdesk` and exact asset paths under `https://github.com/tony-cloud/rustdesk/releases/download/<tag>/`. Limit each metadata file to 1 MiB. Verify the signature over the original manifest bytes before trusting its contents. Enforce the same selection after a retry. A changed offer needs fresh consent. Legacy releases may remain download-only. Missing or invalid signatures block installation.
4. Expose the native offer and progress through [Flutter](../src/flutter_ffi.rs) and [Sciter](../src/ui/index.tis). The [desktop](../flutter/lib/desktop/pages/desktop_home_page.dart) and [mobile](../flutter/lib/mobile/pages/connection_page.dart) actions pass an offer identifier to Rust. Keep [web bindings](../flutter/lib/web/bridge.dart) independent. Use the [verified downloader](../src/updater/download.rs) with bounded timeouts, HTTPS release-asset redirects only, private staging, exact size and hash checks. Reject links and unsafe archive paths. Revalidate the protected copy, identity and signature at the privilege boundary.
5. Require a trusted TcDesk [Authenticode publisher](https://learn.microsoft.com/en-us/windows/win32/seccrypto/example-c-program--verifying-the-signature-of-a-pe-file) before enabling Windows self-installation. Update the [launcher](../libs/portable/src/main.rs), [argument handling](../src/core_main.rs) and [verified installer](../src/platform/windows/verified_update.rs) together. Extract elevated code only into a protected directory. Wait through every child and propagate its final status. On macOS require [notarization](https://developer.apple.com/documentation/security/notarizing-macos-software-before-distribution/), Team ID `43FN6K7B4C` and the expected app identifier. Use the [verified DMG path](../src/manual_update.rs) and [transactional replacement script](../src/platform/privileges_scripts/update.scpt). Wait for the script result even when launched as root.

## Recovery and rollout

Preserve installation scope, optional components, service startup state, device ID, keys, enrollment, policy authority, profiles and access settings. Never invoke image preparation, re-registration, profile deletion or password provisioning during an upgrade. Keep data migrations backward compatible until health checks pass.

Before replacing owned files, retain the previous working copy and service configuration. On failure restore that copy, restart previously running services and report recovery status. This transaction may restore only its own prior version. Package managers and stores own their recovery. If recovery fails, retain protected diagnostics and show the administrator which package needs repair. After interruption, reconcile the installed version and health before retrying. Release the lock and remove temporary files on completion. Do not repeatedly install a failing version.

Distribute one matching bootstrap package by direct link or enterprise deployment to clients through 1.5.9 that still open the release page. Clients with direct downloads still need to install a build containing the TcDesk trust key before verified self-update can work. Pilot each installer family separately. Enable one-click updates only after its release and recovery checks pass. Keep scheduled deployment a separate opt-in.

### Acceptance checks before enabling a channel

- For each row above, start with the older package and verify the exact asset or native channel offered. Include emulated CPUs, portable beside MSI, Sciter, Android split and universal builds. Missing or ambiguous matches never open a release page.
- Exercise an interactive upgrade and a managed deployment. Check prompts, cancellation, both flag orders, the legacy alias, denied policy, insufficient rights, repeated deployment, downgrade rejection and final exit status through the wrapper.
- Change a manifest, signer, package byte, redirect or staged file. Confirm that no installer starts. Interrupt downloads, reject insufficient disk space and retry without overwriting an existing download.
- Start a session during download and race a second updater. Confirm no disconnect or double install. Simulate interrupted replacement and failed service startup. Verify recovery, preserved identity and enrollment, unchanged permissions and a working connection after restart.
