# Fresh macOS installation of TcDesk with USB support

Use [package-macos.py](../tools/usb-tunnel/package-macos.py) on macOS with Python 3 and Xcode command line tools. Start in the repository root with a clean, trusted USB build for Intel or Apple Silicon. Run the tool as a regular user. Never package an installed app or change ownership of a user-writable copy in place.

```sh
python3 build.py --flutter --usb-tunnel
app=flutter/build/macos/Build/Products/Release/TcDesk.app
python3 tools/usb-tunnel/package-macos.py --inspect-only "$app"
```

Inspection uses the [release signing script](../.github/scripts/sign-macos-app.sh) with the ad hoc identity `-` on a private copy. It builds and expands a temporary installer, checks the package contents and signatures, then deletes the copy and package. It leaves the input untouched. The USB socket marker in both native binaries checks for the build feature. It cannot establish the origin of the build or confirm that USB works on a device.

## Prepare a release

Have the release team use the [release signing script](../.github/scripts/sign-macos-app.sh) with [Release.entitlements](../flutter/macos/Runner/Release.entitlements) and the TcDesk Developer ID Application identity (team `43FN6K7B4C`) to sign the clean app and its nested code. Point the command at that signed build and choose a new output file.

```sh
python3 tools/usb-tunnel/package-macos.py /path/to/signed/TcDesk.app \
  --output TcDesk-unsigned.pkg
```

The tool preserves the app signature. **The output package is unsigned.** The release team must sign the product with its Developer ID Installer identity, notarize it, staple the ticket and verify both the installer signature and Gatekeeper assessment before distribution. Neither mode uses private signing identities or installs anything.

## Installation limits

The installer targets the startup volume and the app's architectures and minimum macOS version (13 or later). It installs only `/Applications/TcDesk.app` with root ownership and removes group and other write access in staging. The preinstall script refuses a symlinked `/Applications` or any of these existing paths, including dangling symlinks.

- `/Applications/TcDesk.app`
- `/Library/LaunchDaemons/org.tonycloud.TcDesk_service.plist`
- `/Library/LaunchAgents/org.tonycloud.TcDesk_server.plist`

Use a clean machine or VM to test the signed installer. Verify the publisher, app signatures, ownership and permissions before enabling the service separately. This package does not upgrade an existing installation, configure launchd or supply the separately entitled USB import controller. See [macOS deployment](usb-tunnel-architecture.md#macos-13-on-intel-and-apple-silicon) for the service and import requirements.

## Verification scope

At `917c09a0d`, the full ARM64 TcDesk 1.5.15 app, including the service and dylib, built with Flutter 3.44.9 and Rust 1.81 using locked dependencies. A temporary copy passed `--inspect-only`. The package's bill of materials listed `root:wheel` for all 681 entries and mode `0755` for the GUI and service. The expanded binaries matched the ad hoc signed staging copy byte for byte. The tool rejected `--output` for the ad hoc build.

Synthetic Intel, ARM64 and universal apps passed inspection. A universal binary missing the USB marker in one architecture failed inspection. These checks did not verify a signed release package, installation or runtime behavior.
