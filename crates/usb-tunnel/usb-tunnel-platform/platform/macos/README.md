# macOS USB import helper

The root broker starts a separate helper for each imported device. Only the
helper needs the managed USB host controller entitlement. There is no launchd
listener. The broker passes a private, full-duplex Unix socket on standard input.
The helper verifies the root peer, checks its signature and entitlement, starts
one IOUSBHost controller, and waits for a powered port before it reports ready.
The broker can shut down the socket and reap the process independently of the
USB data pump.

## Build and distribute

Use Xcode with the macOS 13 or newer SDK and both Rust Darwin targets. Set
`USB_BUNDLE_ID`, `USB_SIGN_IDENTITY` and `USB_PROFILE` to the registered bundle
ID, Developer ID Application identity and absolute path of a provisioning
profile covering `com.apple.developer.usb.host-controller-interface`. Run
`./package.sh` from this directory. It builds a universal app and prints its
staging path. The script only builds and signs the bundle. Include it in the
product's notarization and privileged installation process.

Install the app at `/Library/PrivilegedHelperTools/usb-tunnel-macos-import.app`.
The app, executable and every parent directory must be root-owned with no group
or other write access. Give the executable mode 0755. The helper must run as
root without a setuid bit. Run the installed executable with `--probe` in the
broker's security context. A zero exit means a signed entitlement and working
controller startup with an empty port. Use a blocking worker for the probe.

## Local diagnostics

A standalone build from the workspace root needs no signing identity.

```sh
MACOSX_DEPLOYMENT_TARGET=13.0 cargo build --locked -p usb-tunnel-platform --bin usb-tunnel-macos-import
target/debug/usb-tunnel-macos-import --probe-development
```

The development probe only tries an empty-port initialization as root on a
test host where SIP is already disabled. It changes no security settings.
A successful development probe never enables production import. The regular
probe and every attach require the signed grant. A failed probe leaves export
available independently.

## Qualification

Test both Intel and Apple Silicon with the signed installation. Verify local
enumeration, bidirectional bulk and interrupt transfers, control OUT with and
without a data stage, cancellation during a pending read, and removal after
broker death. Isochronous transfers use the exporter's next service opportunity
because the frame clocks differ. Measure the resulting gaps on the target
device. USB 3 bulk streams with a nonzero stream ID are unsupported.

During initial enumeration the controller resets the virtual link before
macOS creates a device. It cannot issue a physical bus reset on the exporter.
If macOS requests a reset while a device exists or after this attachment has
issued I/O, the helper rejects the command, disconnects the virtual port and
closes its socket. This ends the current import and discards its descriptor
cache and queued bytes. Reconnect the physical device if it needs a bus reset,
then start a new share. An independent physical disconnect and re-enumeration
can still use the tunnel's normal generation change.
