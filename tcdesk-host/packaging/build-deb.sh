#!/bin/sh
set -eu
umask 022
export LC_ALL=C

host=$(cd "$(dirname "$0")/.." && pwd)
binary=${1:-"$host/target/release/tcdesk-host"}
output=${2:-"$host/target/debian"}
version=$(sed -n 's/^version = "\([^"]*\)"$/\1/p' "$host/Cargo.toml")
dpkg --validate-version "$version"

arch=$(dpkg --print-architecture)
name=tcdesk-host
if readelf -d "$binary" | grep -q 'NEEDED.*libavcodec'; then
    name=tcdesk-host-kvm
fi
machine=$(readelf -h "$binary" | sed -n 's/^ *Machine: *//p')
case "$arch:$machine" in
    amd64:"Advanced Micro Devices X86-64"|arm64:AArch64|armhf:ARM|i386:"Intel 80386") ;;
    *) echo "Expected a native amd64, arm64, armhf or i386 binary, got '$machine' on $arch" >&2; exit 1 ;;
esac

mkdir -p "$output"
output=$(realpath "$output")
stage=$(mktemp -d)
trap 'rm -rf "$stage"' EXIT
install -Dm755 "$binary" "$stage/debian/tcdesk-host/usr/bin/tcdesk-host"
install -Dm644 "$host/../LICENCE" "$stage/debian/tcdesk-host/usr/share/doc/tcdesk-host/copyright"
cp "$host/packaging/control" "$host/packaging/tcdesk-host.service" "$stage/debian/"
cd "$stage"
if [ "$name" = tcdesk-host-kvm ]; then
    echo ' This build also supports optional hardware KVM access.' >> debian/control
fi
cat > debian/changelog <<EOF
tcdesk-host ($version) unstable; urgency=medium

  * Package the tcdesk-host release binary.

 -- Tony <tonylu@tony-cloud.com>  $(date -R)
EOF

# Standalone dh commands need the setting normally exported by dpkg-buildpackage.
export DEB_RULES_REQUIRES_ROOT=no
dh_installsystemd
dh_shlibdeps
dh_installdeb
dh_gencontrol
dh_md5sums
dpkg-deb --root-owner-group --build debian/tcdesk-host "$output/${name}_${version}_${arch}.deb"
