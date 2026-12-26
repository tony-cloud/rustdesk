#!/bin/sh
set -eu
umask 022
export LC_ALL=C

if [ $# -lt 2 ] || [ $# -gt 3 ]; then
    echo "Usage: $0 <tcdesk-host-binary> <output.deb> [version]" >&2
    exit 2
fi

repo=$(cd "$(dirname "$0")/../.." && pwd)
host_binary=$1
output=$2
version=${3:-$(sed -n 's/^version = "\([^"]*\)"$/\1/p' "$repo/tcdesk-host/Cargo.toml" | head -n 1)}

[ -f "$host_binary" ] || { echo "Missing host binary: $host_binary" >&2; exit 1; }
[ -n "$version" ] || { echo "Could not determine package version" >&2; exit 1; }
dpkg --validate-version "$version"

deb_arch=$(dpkg --print-architecture)
machine=$(readelf -h "$host_binary" | sed -n 's/^ *Machine: *//p')
case "$deb_arch:$machine" in
    amd64:"Advanced Micro Devices X86-64"|arm64:AArch64|armhf:ARM|i386:"Intel 80386") ;;
    *)
        echo "Expected a native amd64, arm64, armhf or i386 binary for $host_binary, got '$machine' on $deb_arch" >&2
        exit 1
        ;;
esac

needed=$(readelf -d "$host_binary" | grep NEEDED || true)
if printf '%s\n' "$needed" | grep -Eqi 'lib(X11|xcb|wayland|xkbcommon|gtk|gdk|Qt|flutter|sciter|gstreamer|pulse|avcodec|avutil|swscale|ssl|crypto)'; then
    printf '%s\n' "$needed" >&2
    echo "Unexpected GUI, audio, FFmpeg or dynamic OpenSSL dependency in $host_binary" >&2
    exit 1
fi

output_dir=$(dirname "$output")
mkdir -p "$output_dir"
output="$(cd "$output_dir" && pwd)/$(basename "$output")"

stage=$(mktemp -d)
trap 'rm -rf "$stage"' EXIT

mkdir -p "$stage/debian" "$stage/pkg/DEBIAN"
install -Dm755 "$host_binary" "$stage/pkg/usr/bin/tcdesk-host"
install -Dm644 "$repo/tcdesk-host/packaging/tcdesk-host.service" "$stage/pkg/lib/systemd/system/tcdesk-host.service"
install -Dm644 "$repo/LICENCE" "$stage/pkg/usr/share/doc/tcdesk-host/copyright"

cp "$repo/tcdesk-host/packaging/control" "$stage/debian/control"

depends=$(cd "$stage" && dpkg-shlibdeps -O "$stage/pkg/usr/bin/tcdesk-host" | sed -n 's/^shlibs:Depends=//p')
# Ubuntu 18.04 names libgcc_s.so.1's package libgcc1; Debian 11+/Ubuntu 20.04+ renamed it to libgcc-s1.
depends=$(printf '%s\n' "$depends" | sed -E 's/(^|, )libgcc1( \([^)]+\))?/\1libgcc-s1 | libgcc1\2/g')
[ -n "$depends" ] || { echo "dpkg-shlibdeps produced empty Depends" >&2; exit 1; }

installed_size=$(du -sk "$stage/pkg/usr" "$stage/pkg/lib" | awk '{sum += $1} END {print sum}')
(cd "$stage/pkg" && find lib usr -type f -print0 | LC_ALL=C sort -z | xargs -0 md5sum) > "$stage/pkg/DEBIAN/md5sums"

cat > "$stage/pkg/DEBIAN/postinst" <<'EOF'
#!/bin/sh
set -e

if [ "$1" = "configure" ] && [ -d /run/systemd/system ]; then
    systemctl --system daemon-reload >/dev/null || true
    if [ -n "${2:-}" ]; then
        systemctl try-restart tcdesk-host.service >/dev/null || true
    else
        systemctl enable tcdesk-host.service >/dev/null 2>&1 || true
        if systemctl is-enabled --quiet tcdesk-host.service 2>/dev/null; then
            systemctl start tcdesk-host.service >/dev/null || true
        fi
    fi
fi
EOF

cat > "$stage/pkg/DEBIAN/prerm" <<'EOF'
#!/bin/sh
set -e

if [ "$1" = "remove" ] && [ -d /run/systemd/system ]; then
    systemctl stop tcdesk-host.service >/dev/null 2>&1 || true
    systemctl disable tcdesk-host.service >/dev/null 2>&1 || true
fi
EOF

cat > "$stage/pkg/DEBIAN/postrm" <<'EOF'
#!/bin/sh
set -e

if [ -d /run/systemd/system ]; then
    systemctl --system daemon-reload >/dev/null || true
fi
EOF

chmod 0755 "$stage/pkg/DEBIAN/postinst" "$stage/pkg/DEBIAN/prerm" "$stage/pkg/DEBIAN/postrm"

cat > "$stage/pkg/DEBIAN/control" <<EOF
Package: tcdesk-host
Version: $version
Section: net
Priority: optional
Architecture: $deb_arch
Installed-Size: $installed_size
Depends: $depends
Maintainer: Tony <tonylu@tony-cloud.com>
Homepage: https://github.com/tony-cloud/rustdesk
Description: Headless TcDesk host for Linux
 Provides relay access to selected file transfers, terminals and TCP tunnels.
 The system service runs as root after the administrator initializes the host.
EOF

dpkg-deb --root-owner-group --build "$stage/pkg" "$output"

[ "$(dpkg-deb -f "$output" Package)" = "tcdesk-host" ]
[ "$(dpkg-deb -f "$output" Architecture)" = "$deb_arch" ]
[ "$(dpkg-deb -f "$output" Version)" = "$version" ]
[ -n "$(dpkg-deb -f "$output" Depends)" ]
contents=$(dpkg-deb -c "$output")
printf '%s\n' "$contents" | grep -qE ' (\./)?usr/bin/tcdesk-host$'
printf '%s\n' "$contents" | grep -qE ' (\./)?lib/systemd/system/tcdesk-host\.service$'
