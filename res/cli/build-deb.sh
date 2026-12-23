#!/bin/sh
set -eu
umask 022
export LC_ALL=C

if [ $# -lt 3 ] || [ $# -gt 4 ]; then
    echo "Usage: $0 <tcdesk-cli-binary> <tcdesk-host-binary> <output.deb> [version]" >&2
    exit 2
fi

repo=$(cd "$(dirname "$0")/../.." && pwd)
cli_binary=$1
host_binary=$2
output=$3
version=${4:-$(sed -n 's/^version = "\([^"]*\)"$/\1/p' "$repo/Cargo.toml" | head -n 1)}

[ -f "$cli_binary" ] || { echo "Missing CLI binary: $cli_binary" >&2; exit 1; }
[ -f "$host_binary" ] || { echo "Missing host binary: $host_binary" >&2; exit 1; }
[ -n "$version" ] || { echo "Could not determine package version" >&2; exit 1; }
dpkg --validate-version "$version"

deb_arch=$(dpkg --print-architecture)
check_machine() {
    bin=$1
    machine=$(readelf -h "$bin" | sed -n 's/^ *Machine: *//p')
    case "$deb_arch:$machine" in
        amd64:"Advanced Micro Devices X86-64"|arm64:AArch64|armhf:ARM|i386:"Intel 80386") ;;
        *)
            echo "Expected a native amd64, arm64, armhf or i386 binary for $bin, got '$machine' on $deb_arch" >&2
            exit 1
            ;;
    esac
}

check_machine "$cli_binary"
check_machine "$host_binary"

for bin in "$cli_binary" "$host_binary"; do
    needed=$(readelf -d "$bin" | grep NEEDED || true)
    if printf '%s\n' "$needed" | grep -Eqi 'lib(X11|xcb|wayland|xkbcommon|gtk|gdk|Qt|flutter|sciter|gstreamer|pulse|avcodec|avutil|swscale|ssl|crypto)'; then
        printf '%s\n' "$needed" >&2
        echo "Unexpected GUI, audio, FFmpeg or dynamic OpenSSL dependency in $bin" >&2
        exit 1
    fi
done

output_dir=$(dirname "$output")
mkdir -p "$output_dir"
output="$(cd "$output_dir" && pwd)/$(basename "$output")"

stage=$(mktemp -d)
trap 'rm -rf "$stage"' EXIT

mkdir -p "$stage/debian" "$stage/pkg/DEBIAN"
install -Dm755 "$cli_binary" "$stage/pkg/usr/bin/tcdesk-cli"
install -Dm755 "$host_binary" "$stage/pkg/usr/bin/tcdesk-host"
install -Dm644 "$repo/tcdesk-host/packaging/tcdesk-host.service" "$stage/pkg/lib/systemd/system/tcdesk-host.service"
install -Dm644 "$repo/LICENCE" "$stage/pkg/usr/share/doc/tcdesk-cli/copyright"

cat > "$stage/debian/control" <<'EOF'
Source: tcdesk-cli
Section: net
Priority: optional
Maintainer: Tony <tonylu@tony-cloud.com>

Package: tcdesk-cli
Architecture: any
Description: Command-line client and headless remote access service for TcDesk
EOF

depends=$(cd "$stage" && dpkg-shlibdeps -O "$stage/pkg/usr/bin/tcdesk-cli" "$stage/pkg/usr/bin/tcdesk-host" | sed -n 's/^shlibs:Depends=//p')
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
    if [ -z "${2:-}" ]; then
        systemctl enable tcdesk-host.service >/dev/null 2>&1 || true
    fi
    if systemctl is-enabled --quiet tcdesk-host.service 2>/dev/null; then
        if [ -n "${2:-}" ]; then
            systemctl try-restart tcdesk-host.service >/dev/null || true
        else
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
Package: tcdesk-cli
Version: $version
Section: net
Priority: optional
Architecture: $deb_arch
Installed-Size: $installed_size
Depends: $depends
Provides: tcdesk-host
Conflicts: tcdesk-host
Replaces: tcdesk-host
Maintainer: Tony <tonylu@tony-cloud.com>
Homepage: https://github.com/tony-cloud/rustdesk
Description: Command-line client and headless host service for TcDesk
 Installs the tcdesk-cli command-line client and the lightweight tcdesk-host
 systemd service for headless remote access (file transfer, console terminal
 and optional port forwarding, without remote desktop or GUI overhead).
EOF

dpkg-deb --root-owner-group --build "$stage/pkg" "$output"

[ "$(dpkg-deb -f "$output" Package)" = "tcdesk-cli" ]
[ "$(dpkg-deb -f "$output" Architecture)" = "$deb_arch" ]
[ "$(dpkg-deb -f "$output" Version)" = "$version" ]
[ -n "$(dpkg-deb -f "$output" Depends)" ]
contents=$(dpkg-deb -c "$output")
printf '%s\n' "$contents" | grep -qE ' (\./)?usr/bin/tcdesk-cli$'
printf '%s\n' "$contents" | grep -qE ' (\./)?usr/bin/tcdesk-host$'
printf '%s\n' "$contents" | grep -qE ' (\./)?lib/systemd/system/tcdesk-host\.service$'
