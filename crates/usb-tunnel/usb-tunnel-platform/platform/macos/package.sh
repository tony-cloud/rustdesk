#!/bin/sh
set -eu

: "${USB_BUNDLE_ID:?Set the bundle ID covered by the managed provisioning profile}"
: "${USB_SIGN_IDENTITY:?Set the Developer ID Application signing identity}"
: "${USB_PROFILE:?Set the path of the macOS provisioning profile}"
case "$USB_BUNDLE_ID" in *[!A-Za-z0-9.-]*) echo "Invalid bundle ID" >&2; exit 2;; esac
test -f "$USB_PROFILE"
here=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
workspace=$(CDPATH= cd -- "$here/../../.." && pwd)
export MACOSX_DEPLOYMENT_TARGET=13.0
export CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-$workspace/target}"
name=usb-tunnel-macos-import
for arch in aarch64 x86_64; do
    cargo build --locked --release --manifest-path "$workspace/Cargo.toml" \
        --target "$arch-apple-darwin" -p usb-tunnel-platform --bin "$name"
done

stage=$(mktemp -d "$CARGO_TARGET_DIR/import.XXXXXXXX")
bundle="$stage/$name.app"
mkdir -p "$bundle/Contents/MacOS"
xcrun lipo -create "$CARGO_TARGET_DIR/aarch64-apple-darwin/release/$name" \
    "$CARGO_TARGET_DIR/x86_64-apple-darwin/release/$name" \
    -output "$bundle/Contents/MacOS/$name"
cp "$USB_PROFILE" "$bundle/Contents/embedded.provisionprofile"
security cms -D -i "$USB_PROFILE" -o "$stage/profile.plist"
profile_key() {
    /usr/libexec/PlistBuddy -c "Print :Entitlements:$1" "$stage/profile.plist"
}
app_id=$(profile_key com.apple.application-identifier)
team=$(profile_key com.apple.developer.team-identifier)
if [ "${app_id#*.}" != "$USB_BUNDLE_ID" ] ||
    [ "$(profile_key com.apple.developer.usb.host-controller-interface)" != true ]; then
    echo "The profile does not cover this USB controller helper" >&2
    exit 1
fi
cp "$here/import.entitlements" "$stage/helper.entitlements"
/usr/libexec/PlistBuddy -c "Add :com.apple.application-identifier string $app_id" \
    -c "Add :com.apple.developer.team-identifier string $team" "$stage/helper.entitlements"
cat > "$bundle/Contents/Info.plist" <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<plist version="1.0"><dict>
    <key>CFBundleIdentifier</key><string>$USB_BUNDLE_ID</string>
    <key>CFBundleExecutable</key><string>$name</string>
    <key>CFBundlePackageType</key><string>APPL</string>
    <key>CFBundleVersion</key><string>1</string>
    <key>LSMinimumSystemVersion</key><string>13.0</string>
    <key>LSBackgroundOnly</key><true/>
</dict></plist>
PLIST
codesign --force --options runtime --timestamp --sign "$USB_SIGN_IDENTITY" \
    --entitlements "$stage/helper.entitlements" "$bundle"
codesign --verify --strict --all-architectures --verbose "$bundle"
printf '%s\n' "$bundle"
