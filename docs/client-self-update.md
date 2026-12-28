# TcDesk self-update

## Update from the desktop

With `enable-check-update` enabled, the standard TcDesk client checks `tony-cloud/rustdesk` for a newer stable release. Custom clients are excluded. If your client predates one-click updates on your platform or lacks the correct embedded public key, install a trusted current build once through your usual deployment channel.

1. Close all incoming and outgoing sessions, including transfers and tunnels. On macOS and Linux, end persistent terminal sessions even if you have already disconnected. Keep the machine idle until TcDesk reopens. The client checks activity before and after staging the package, but a new connection after the last check can still be interrupted.
2. Click **Update** on the home screen. TcDesk downloads and verifies the package. Installation policy still applies. If a running host cannot confirm that it is idle, the update stops.
3. Approve the operating system's authorization prompt if it appears. Cancelling or denying authorization stops the update. Enrollment does not grant permission to install, and TcDesk never schedules this action.
4. Wait for TcDesk to restart. If it stays closed, check for a restart prompt or installation error before reopening it manually. Confirm the version, service state, device ID, enrollment and connectivity before resuming remote work.

**Download** (Sciter's **Click to download**) only retrieves a package or opens the download link. It does not run the in-app verifier or installer. TcDesk offers download only for portable copies, apps running from a DMG, Flatpak, AppImage and Linux packages whose owner or variant it cannot verify. Missing signatures or digest metadata also prevent in-app installation. A matching download may be unavailable. Check the package against your installed channel and the [signed checksums](client-release.md#signing-release-checksums) before manual installation. On Linux the download suggestion can rely on distribution hints alone.

## Installation requirements

### [Windows](../src/platform/windows/verified_update/click.rs)

Launch TcDesk without elevation. Windows PowerShell must be available and the host must answer the idle check. The executable must match the registered installation path, product, version and installer family. Flutter preserves the architecture (x64 or ARM64) and installer family (EXE or MSI). Sciter uses `x86-sciter.exe`.

After UAC approval, the protected runner marks the installer as an Internet download and runs the EXE with `--update --silent` or Windows Installer in quiet mode. The restart helper checks registration, version and prior service state before reopening TcDesk as the original user. If MSI reports a required reboot, restart Windows to finish.

### [macOS](../src/platform/macos/click_update.rs)

Open the Flutter app from `/Applications/TcDesk.app` as the only logged-in user. The DMG matches the running architecture, including Intel under Rosetta.

After administrator approval, the [helper](../src/platform/privileges_scripts/update.scpt) checks the DMG and app signatures, notarization, Team ID `43FN6K7B4C`, app identifier `org.tonycloud.tcdesk`, version and executables. If the launch daemon and user agent are both active and enabled, the helper stops them, replaces the bundle and restores both jobs. If both are unloaded, they stay unloaded. A partial or inconsistent pair blocks the update. Stop any separate server running from the installed app before updating.

### [Linux](../src/platform/linux/verified_update.sh)

Launch the installed desktop client as a normal user without arguments. A window opened from the tray can inherit the systemd control group of `tcdesk.service`. In that case only **Download** is available. Close the window and launch TcDesk from the applications menu.

A single `tcdesk` system package must own `/usr/share/tcdesk/tcdesk`. The updater needs systemd, `pkexec`, a desktop authorization agent and the matching package manager. Flutter supports x86_64 and aarch64 DEBs (APT) and RPMs (DNF or Zypper for SUSE), plus x86_64 Arch packages (pacman). Sciter supports x86_64 and armv7 DEBs. RKMPP builds are excluded.

Stop any separate server using the installed executable before updating. After authorization the updater checks activity again, rehashes the package and checks its identity, architecture, version and UI variant. It uses the package manager's trust settings and restores and checks the previous running and enabled states of `tcdesk.service`. If restoration fails, check the installed version and service before retrying.

Starting with 1.5.15, the Linux client allows time for the host to start after an update. The 1.5.14 updater launches `/usr/share/tcdesk/tcdesk` as a regular user with no arguments in a new process group. If the client leads that group, its first IPC connection fails and `tcdesk.service` is active, it retries for up to 15 seconds before falling back to starting a local server. A manual launch with the same process and argument settings can also trigger the wait.

### Release verification

When you click **Update**, the [verifier](../src/common/fork_update/signed.rs) fetches the latest offer again and requires the same package URL under `https://github.com/tony-cloud/rustdesk/releases/download/<tag>/`. It allows one HTTPS redirect to GitHub's release asset hosts. It checks the size and GitHub SHA-256 digest of the checksums, signature and installer. The pinned Ed25519 key authenticates the tag and checksum list independently. The signed package hash must match GitHub's digest and the downloaded bytes. Verification failure stops installation.

## Deploy a Windows package

Verify the downloaded package using the [signed checksums](client-release.md#signing-release-checksums) before running it. The local EXE installs its embedded files and does not fetch or authenticate a release. Set `$version` to the approved release version without the leading `v`. The examples use x64.

For interactive setup, run the following command in PowerShell.

```powershell
& ".\tcdesk-$version-x86_64.exe" --install
```

For a silent EXE upgrade, end sessions, close all TcDesk processes and stop the TcDesk service first. Use an elevated deployment account. The launcher waits for the installer and returns its exit code without prompting for elevation.

```powershell
$setup = Start-Process ".\tcdesk-$version-x86_64.exe" -ArgumentList '--install','--silent' -Wait -PassThru -ErrorAction Stop
exit $setup.ExitCode
```

- [The launcher and app](../libs/portable/src/install_args.rs) accept either order of `--install` and `--silent`. The legacy `--silent-install` alias also accepts `printer=0` or `printer=1` and `debug`. Installation accepts a trailing `FIREWALLRULES=0|1|N|Y`. The parser rejects a lone `--silent`, unknown install options and conflicting actions. No arguments retain the normal launcher behavior.
- Local or active managed `disable-installation` blocks explicit installation. TcDesk also refuses installation if it cannot verify the stored machine policy.
- [Silent EXE setup](../src/platform/windows/silent_install.rs) supports a fresh install or an in-place EXE upgrade. It refuses downgrades and MSI conversions. Matching files at the same version need no changes unless a printer option is supplied. Setup checks the installed version and payload. Restore the service after deployment if you stopped it.
- EXE exit codes are `0` for success, `1` for general failure, `2` for invalid arguments, `3` for policy denial, `4` for missing elevation, `5` for incompatible registration or version and `6` for busy. Retry a busy installation during a maintenance window. Reserve `--update --silent` for the in-app handoff. It relies on the calling app to check for active sessions and skips the stopped-service requirement.

For MSI deployments use [Windows Installer](https://learn.microsoft.com/en-us/windows-server/administration/windows-commands/msiexec) directly.

```powershell
$msi = (Resolve-Path -LiteralPath ".\tcdesk-$version-x86_64.msi" -ErrorAction Stop).Path
$setup = Start-Process msiexec.exe -ArgumentList "/i `"$msi`" /qn /norestart LAUNCH_TRAY_APP=N" -Wait -PassThru -ErrorAction Stop
exit $setup.ExitCode
```

Direct MSI deployment returns Windows Installer codes, including `3010` when a reboot is required and `1641` when one has started. Neither deployment command requests a forced reboot.

Upgrade in place to keep the device ID, keys, enrollment, profiles and access settings. Never run `--prepare-image` or `--register-as-new` as an upgrade step. Check the installed version, service, saved settings and connectivity after deployment.

## Update and restart validation

1. Start with the installed service running and no active sessions. On macOS, enable and start both the launch daemon and user agent, then run `open /Applications/TcDesk.app` without `-n` while the server is running.
2. Confirm there is one foreground window. Privately record the device ID, key fingerprints and a nondefault setting. Click **Update** once and approve any system prompt.
3. Wait for exactly one window to reopen automatically as the same user. Check the new version, confirm the service or both jobs are running again and compare the ID, keys and setting with the originals.

### macOS

Public 1.5.12 offered only **Download**. On macOS 15.7.7 ARM64, a 1.5.12 development build enabled **Update** with the shipped updater. Stopping the server also killed the GUI because they shared a process group. A build of `601340ac5` with the [process group fix](../src/platform/macos/click_update.rs) passed the checks above when updating to signed public 1.5.13. The starting client needs the fix. Public 1.5.13 does not include it.

### Windows

On Windows Server 2022 x64, [public 1.5.12](https://github.com/tony-cloud/rustdesk/actions/runs/52128186609) installed the public 1.5.13 EXE through **Update** but had not reopened after 45 seconds. With the [restart helper from `601340ac5`](https://github.com/tony-cloud/rustdesk/actions/runs/52132554384), the starting client verified the same EXE against signed checksums and reopened once as the original user. All 105 installed files matched, the service recovered and the device ID, keys and preference were preserved. The runner granted administrator consent automatically. These runs did not cover manual UAC approval, MSI or ARM64.

[Run 51021403600](https://github.com/tony-cloud/rustdesk/actions/runs/51021403600) tested `78725ea7d` on Windows Server 2022 x64. All 8 launcher tests and 27 focused tests passed. The packaged EXE passed a fresh install, a simulated upgrade, `--silent-install` and `--update --silent`. The checks confirmed that settings and service state were preserved and that failures returned the expected codes `2`, `3`, `5` and `6`.

The [first run](https://github.com/tony-cloud/rustdesk/actions/runs/51009656789) passed 435 of 436 tests. The privacy test passed on its own afterward. The full suite was not rerun. Signature tests in that suite used synthetic signatures.

## Proposed support for other channels

These installation paths are proposals. Keep the existing download or distribution channel until each path has been tested. Match the installed package architecture, owner and variant, including Intel builds under Rosetta. Avoid switching channels when detection fails.

The [tag workflow](../.github/workflows/flutter-tag.yml) and [promotion inventory](../.github/scripts/promote_client_release.py) define the filenames. Unless a full name is given, prefix the suffix with `tcdesk-<version>-`. Here `A` means `x86_64` or `aarch64`.

| Installation | Package or channel | Proposed action |
| --- | --- | --- |
| Linux Flatpak or AppImage | `A.flatpak`, `x86_64-sciter.flatpak` or `A.AppImage` | Update the installed [Flatpak](https://docs.flatpak.org/en/latest/flatpak-command-reference.html) ref from its existing trusted remote, or hand a verified bundle to the host installer for a local bundle install. Preserve user/system scope. Replace a writable, user-owned AppImage atomically after exit, keeping its mode. Otherwise offer download only. |
| Terminal CLI | `tcdesk-cli-<version>-windows-{x86_64,aarch64,x86}.exe`, `tcdesk-cli-<version>-macos-A.zip`, `tcdesk-cli-<version>-linux-{x86_64,aarch64,armv7,x86}.tar.gz` or `.deb` | An explicit CLI update fetches only the CLI. Validate archive or package contents and replace the owned executable after exit. Leave managed paths to the deployment tool. Follow the [1.5.12 bundle migration](cli.md#upgrade-the-1512-debian-bundle) if the CLI package owns host files. |
| Headless Linux host | `tcdesk-host-<version>-linux-{x86_64,aarch64,armv7,x86}.deb` or the separate [host workflow](../.github/workflows/tcdesk-host.yml) for standard or KVM builds on `x86_64` and `aarch64` | Administrators deploy the matching host package or archive separately. Preserve the installed variant and channel during CLI updates. |
| Android sideload | `x86_64-signed.apk`, `aarch64-signed.apk`, `armv7-signed.apk` or `universal-signed.apk` | Match the installed ABI or universal track. Check [package ID, signing lineage and increasing version code](https://developer.android.com/google/play/app-updates). Split APK version offsets can make the universal build older. Use [PackageInstaller](https://developer.android.com/reference/android/content/pm/PackageInstaller.Session) and honor any required user action. |
| Android Play or managed distribution | Original store or device manager | Use [Play in-app updates](https://developer.android.com/guide/playcore/in-app-updates) where available, or enterprise management. Never switch a Play installation to a GitHub APK. |
| iOS | Original App Store, TestFlight or [managed distribution](https://support.apple.com/guide/deployment/distribute-managed-apps-dep575bfed86/web) | Offer the configured distribution channel when available. Exclude `aarch64-unsigned.ipa` from in-app updates. Follow [Apple's software requirements](https://developer.apple.com/app-store/review/guidelines/#software-requirements). |
| Web | Hosting origin | The [current release](client-release.md#web-client) has no web package. A hosted client can offer **Reload** after sessions end when a new deployment is available. |

For macOS and Linux, a future standalone `tcdesk-installer --install --silent` would require an authorized account and a verified staged package. Keep the native package syntax for direct deployment. On macOS require notarization, Team ID `43FN6K7B4C` and the expected app identifier. On Linux retain the package manager's trust settings.

Before enabling a channel, test package selection, authorization, cancellation, tampering, session races and interrupted installs. Verify recovery, preserved identity and enrollment, service health and a working connection after restart.
