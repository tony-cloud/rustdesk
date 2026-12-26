# TcDesk self-update

Windows has two installation paths in this revision. Administrators can run a verified local EXE under an elevated account. Users can click **Update** on an eligible installed client for a [signed release](client-release.md#signing-release-checksums). Builds without a valid embedded public key offer downloads only. Install a trusted build with the correct key once to enable verification of later updates. There is no scheduled installer. Enrollment does not authorize an update.

## Update from Windows

With `enable-check-update` enabled, the built-in client checks for a newer stable release in `tony-cloud/rustdesk`. Custom clients are excluded. [Flutter](../flutter/lib/desktop/pages/desktop_home_page.dart) and [Sciter](../src/ui/index.tis) offer **Update** only when the running executable matches the installed path, registered product, installer family and version, and the release has the required assets and digest metadata. Flutter keeps the application's x64 or ARM64 architecture and EXE or MSI family. Sciter uses `x86-sciter.exe`. Portable clients and other ineligible matches keep the download action.

Close sessions first. [The installer](../src/platform/windows/verified_update/click.rs) checks policy and local activity and requires an explicit idle reply from the host over IPC. It repeats those checks after staging, before requesting Windows authorization. A busy or unreachable host stops the update. These checks do not reserve the host. A session starting during the UAC prompt can still be disconnected. Keep the machine idle until installation finishes.

On click, the [verifier](../src/common/fork_update/signed.rs) fetches the latest offer again and requires the same package URL under `https://github.com/tony-cloud/rustdesk/releases/download/<tag>/`. It allows one HTTPS redirect to GitHub's release asset hosts. It checks the size and GitHub SHA-256 digest of the checksums, signature and installer. The pinned Ed25519 key authenticates the tag and checksum list independently. The signed package hash must match GitHub's digest and the downloaded bytes. Verification failure stops installation.

The protected runner marks the final copy as an Internet download and invokes the EXE with `--update --silent` or Windows Installer in quiet mode. Approve UAC if prompted. The EXE update restarts a previously running service. Reopen TcDesk manually if needed. The MSI path suppresses automatic restart and accepts reboot results as success, so check for a pending reboot.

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

## Windows validation

[Run 51021403600](https://github.com/tony-cloud/rustdesk/actions/runs/51021403600) tested `78725ea7d` on Windows Server 2022 x64. All 8 launcher tests and 27 focused tests passed. The packaged EXE passed a fresh install, a simulated upgrade, `--silent-install` and `--update --silent`. The checks confirmed that settings and service state were preserved and that failures returned the expected codes `2`, `3`, `5` and `6`.

The [first run](https://github.com/tony-cloud/rustdesk/actions/runs/51009656789) passed 435 of 436 tests. The privacy test passed on its own afterward. The full suite was not rerun. Signature tests used synthetic signatures. The **Update** button with a production-signed release and the Windows ARM64 installer remain untested.

## Proposed support for other platforms

These installation paths are proposals. Keep the existing download or distribution channel until each path has been tested. Match the installed package architecture, owner and variant, including Intel builds under Rosetta. Avoid switching channels when detection fails.

The [tag workflow](../.github/workflows/flutter-tag.yml) and [promotion inventory](../.github/scripts/promote_client_release.py) define the filenames. Unless a full name is given, prefix the suffix with `tcdesk-<version>-`. Here `A` means `x86_64` or `aarch64` and `N` is the numeric package release.

| Installation | Package or channel | Proposed action |
| --- | --- | --- |
| macOS app | `A.dmg` | Verify the disk image and enclosed app, mount read-only and replace the installed bundle through the authorized helper. Leave copies running from a DMG in download-only mode. |
| Linux Flutter, system package | `A.deb`, `N.A.rpm`, `N.A-suse.rpm` or `N-x86_64.pkg.tar.zst` | Confirm which package owns the executable. Use [APT](https://www.debian.org/doc/manuals/debian-handbook/sect.apt-get.en.html), [DNF](https://dnf.readthedocs.io/en/latest/command_ref.html), [Zypper](https://manpages.opensuse.org/Tumbleweed/zypper/zypper.8.en.html) or [pacman](https://man.archlinux.org/man/pacman.8.en), respectively. Preserve RPM variant and package-manager trust settings. |
| Linux Flutter, Flatpak or AppImage | `A.flatpak` or `A.AppImage` | Update the installed [Flatpak](https://docs.flatpak.org/en/latest/flatpak-command-reference.html) ref from its existing trusted remote, or hand a verified bundle to the host installer for a local bundle install. Preserve user/system scope. Replace a writable, user-owned AppImage atomically after exit, keeping its mode. Otherwise offer download only. |
| Linux Sciter | `x86_64-sciter.deb`, `armv7-sciter.deb` or `x86_64-sciter.flatpak` | Follow the corresponding Linux manager path. Never substitute a Flutter package. |
| Terminal CLI | `tcdesk-cli-<version>-windows-{x86_64,aarch64,x86}.exe`, `tcdesk-cli-<version>-macos-A.zip`, `tcdesk-cli-<version>-linux-{x86_64,aarch64,armv7,x86}.tar.gz` or `.deb` | An explicit CLI update fetches only the CLI. Validate archive or package contents and replace the owned executable after exit. Leave managed paths to the deployment tool. Follow the [1.5.12 bundle migration](cli.md#upgrade-the-1512-debian-bundle) if the CLI package owns host files. |
| Headless Linux host | `tcdesk-host-<version>-linux-{x86_64,aarch64,armv7,x86}.deb` or the separate [host workflow](../.github/workflows/tcdesk-host.yml) for standard or KVM builds on `x86_64` and `aarch64` | Administrators deploy the matching host package or archive separately. Preserve the installed variant and channel during CLI updates. |
| Android sideload | `x86_64-signed.apk`, `aarch64-signed.apk`, `armv7-signed.apk` or `universal-signed.apk` | Match the installed ABI or universal track. Check [package ID, signing lineage and increasing version code](https://developer.android.com/google/play/app-updates). Split APK version offsets can make the universal build older. Use [PackageInstaller](https://developer.android.com/reference/android/content/pm/PackageInstaller.Session) and honor any required user action. |
| Android Play or managed distribution | Original store or device manager | Use [Play in-app updates](https://developer.android.com/guide/playcore/in-app-updates) where available, or enterprise management. Never switch a Play installation to a GitHub APK. |
| iOS | Original App Store, TestFlight or [managed distribution](https://support.apple.com/guide/deployment/distribute-managed-apps-dep575bfed86/web) | Offer the configured distribution channel when available. Exclude `aarch64-unsigned.ipa` from in-app updates. Follow [Apple's software requirements](https://developer.apple.com/app-store/review/guidelines/#software-requirements). |
| Web | Hosting origin | The [current release](client-release.md#web-client) has no web package. A hosted client can offer **Reload** after sessions end when a new deployment is available. |

For macOS and Linux, a future standalone `tcdesk-installer --install --silent` would require an authorized account and a verified staged package. Keep the native package syntax for direct deployment. On macOS require notarization, Team ID `43FN6K7B4C` and the expected app identifier. On Linux retain the package manager's trust settings.

Before enabling a channel, test package selection, authorization, cancellation, tampering, session races and interrupted installs. Verify recovery, preserved identity and enrollment, service health and a working connection after restart.
