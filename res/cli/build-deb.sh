#!/bin/sh
set -eu
umask 022
export LC_ALL=C

if [ $# -lt 2 ] || [ $# -gt 3 ]; then
    echo "Usage: $0 <tcdesk-cli-binary> <output.deb> [version]" >&2
    exit 2
fi

repo=$(cd "$(dirname "$0")/../.." && pwd)
binary=$1
output=$2
version=${3:-$(sed -n 's/^version = "\([^"]*\)"$/\1/p' "$repo/Cargo.toml" | head -n 1)}

[ -f "$binary" ] || { echo "Missing CLI binary: $binary" >&2; exit 1; }
[ -n "$version" ] || { echo "Could not determine package version" >&2; exit 1; }
dpkg --validate-version "$version"

deb_arch=$(dpkg --print-architecture)
machine=$(readelf -h "$binary" | sed -n 's/^ *Machine: *//p')
case "$deb_arch:$machine" in
    amd64:"Advanced Micro Devices X86-64"|arm64:AArch64|armhf:ARM|i386:"Intel 80386") ;;
    *)
        echo "Expected a native amd64, arm64, armhf or i386 binary, got '$machine' on $deb_arch" >&2
        exit 1
        ;;
esac

if readelf -d "$binary" | grep -q 'NEEDED.*libsciter'; then
    echo "Unexpected libsciter dependency in $binary" >&2
    exit 1
fi

output_dir=$(dirname "$output")
mkdir -p "$output_dir"
output="$(cd "$output_dir" && pwd)/$(basename "$output")"

stage=$(mktemp -d)
trap 'rm -rf "$stage"' EXIT

mkdir -p "$stage/debian" "$stage/pkg/DEBIAN"
install -Dm755 "$binary" "$stage/pkg/usr/bin/tcdesk-cli"
install -Dm644 "$repo/LICENCE" "$stage/pkg/usr/share/doc/tcdesk-cli/copyright"

cat > "$stage/debian/control" <<'EOF'
Source: tcdesk-cli
Section: net
Priority: optional
Maintainer: Tony <tonylu@tony-cloud.com>

Package: tcdesk-cli
Architecture: any
Description: Command-line client for TcDesk
EOF

depends=$(cd "$stage" && dpkg-shlibdeps -O "$stage/pkg/usr/bin/tcdesk-cli" | sed -n 's/^shlibs:Depends=//p')
[ -n "$depends" ] || { echo "dpkg-shlibdeps produced empty Depends for $binary" >&2; exit 1; }

installed_size=$(du -sk "$stage/pkg/usr" | awk '{print $1}')
(cd "$stage/pkg" && find usr -type f -print0 | LC_ALL=C sort -z | xargs -0 md5sum) > "$stage/pkg/DEBIAN/md5sums"

cat > "$stage/pkg/DEBIAN/control" <<EOF
Package: tcdesk-cli
Version: $version
Section: net
Priority: optional
Architecture: $deb_arch
Installed-Size: $installed_size
Depends: $depends
Maintainer: Tony <tonylu@tony-cloud.com>
Homepage: https://github.com/tony-cloud/rustdesk
Description: Command-line client for TcDesk
 Provides terminal, file transfer, TCP/UDP port forwarding, camera, KVM,
 account and profile management commands for TcDesk.
EOF

dpkg-deb --root-owner-group --build "$stage/pkg" "$output"

[ "$(dpkg-deb -f "$output" Package)" = "tcdesk-cli" ]
[ "$(dpkg-deb -f "$output" Architecture)" = "$deb_arch" ]
[ "$(dpkg-deb -f "$output" Version)" = "$version" ]
[ -n "$(dpkg-deb -f "$output" Depends)" ]
dpkg-deb -c "$output" | grep -qE ' (\./)?usr/bin/tcdesk-cli$'
