#!/bin/sh
set -eu
umask 022
export LC_ALL=C

if [ $# -lt 2 ] || [ $# -gt 3 ]; then
    echo "Usage: $0 <tcdesk-cli-binary> <output.deb> [version]" >&2
    exit 2
fi

repo=$(cd "$(dirname "$0")/../.." && pwd)
cli_binary=$1
output=$2
version=${3:-$(sed -n 's/^version = "\([^"]*\)"$/\1/p' "$repo/Cargo.toml" | head -n 1)}

[ -f "$cli_binary" ] || { echo "Missing CLI binary: $cli_binary" >&2; exit 1; }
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

needed=$(readelf -d "$cli_binary" | grep NEEDED || true)
if printf '%s\n' "$needed" | grep -Eqi 'lib(X11|xcb|wayland|xkbcommon|gtk|gdk|Qt|flutter|sciter|gstreamer|pulse|avcodec|avutil|swscale|ssl|crypto)'; then
    printf '%s\n' "$needed" >&2
    echo "Unexpected GUI, audio, FFmpeg or dynamic OpenSSL dependency in $cli_binary" >&2
    exit 1
fi

output_dir=$(dirname "$output")
mkdir -p "$output_dir"
output="$(cd "$output_dir" && pwd)/$(basename "$output")"

stage=$(mktemp -d)
trap 'rm -rf "$stage"' EXIT

mkdir -p "$stage/debian" "$stage/pkg/DEBIAN"
install -Dm755 "$cli_binary" "$stage/pkg/usr/bin/tcdesk-cli"
ln -s tcdesk-cli "$stage/pkg/usr/bin/rustdesk-cli"
install -Dm644 "$repo/docs/cli.md" "$stage/pkg/usr/share/doc/tcdesk-cli/cli.md"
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
# Ubuntu 18.04 names libgcc_s.so.1's package libgcc1; Debian 11+/Ubuntu 20.04+ renamed it to libgcc-s1.
depends=$(printf '%s\n' "$depends" | sed -E 's/(^|, )libgcc1( \([^)]+\))?/\1libgcc-s1 | libgcc1\2/g')
[ -n "$depends" ] || { echo "dpkg-shlibdeps produced empty Depends" >&2; exit 1; }

installed_size=$(du -sk "$stage/pkg/usr" | awk '{print $1}')
(cd "$stage/pkg" && find usr -type f -print0 | LC_ALL=C sort -z | xargs -0 md5sum) > "$stage/pkg/DEBIAN/md5sums"

cat > "$stage/pkg/DEBIAN/preinst" <<'EOF'
#!/bin/sh
set -eu

# Unpacking over a combined package would remove its host files.
if [ "$1" = upgrade ]; then
    if ! files=$(dpkg-query -L "$DPKG_MAINTSCRIPT_PACKAGE"); then
        echo "Cannot check the installed package's files. Fix the dpkg error before upgrading." >&2
        exit 1
    fi
    if printf '%s\n' "$files" | grep -Eq '^(/usr/bin/tcdesk-host|(/usr)?/lib/systemd/system/tcdesk-host\.service)$'; then
        echo "The installed tcdesk-cli package owns TcDesk host files. Upgrading would remove them." >&2
        echo "Use the CLI tarball or read the host migration guide (replace PACKAGE.deb with your download):" >&2
        echo 'dir=$(mktemp -d) && dpkg-deb -x PACKAGE.deb "$dir" && cat "$dir/usr/share/doc/tcdesk-cli/cli.md"' >&2
        exit 1
    fi
fi
EOF
chmod 0755 "$stage/pkg/DEBIAN/preinst"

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
 Provides tcdesk-cli and its rustdesk-cli compatibility alias for file
 transfer, remote terminals and port forwarding.
EOF

dpkg-deb --root-owner-group --build "$stage/pkg" "$output"

[ "$(dpkg-deb -f "$output" Package)" = "tcdesk-cli" ]
[ "$(dpkg-deb -f "$output" Architecture)" = "$deb_arch" ]
[ "$(dpkg-deb -f "$output" Version)" = "$version" ]
[ -n "$(dpkg-deb -f "$output" Depends)" ]
control=$(dpkg-deb -f "$output")
if printf '%s\n' "$control" | grep -qi 'tcdesk-host'; then
    echo "Unexpected host relationship in CLI package" >&2
    exit 1
fi
contents=$(dpkg-deb -c "$output")
printf '%s\n' "$contents" | grep -qE ' (\./)?usr/bin/tcdesk-cli$'
printf '%s\n' "$contents" | grep -qE ' (\./)?usr/bin/rustdesk-cli -> tcdesk-cli$'
printf '%s\n' "$contents" | grep -qE ' (\./)?usr/share/doc/tcdesk-cli/cli\.md$'
if printf '%s\n' "$contents" | grep -Eq 'tcdesk-host|/systemd/'; then
    echo "Unexpected host files in CLI package" >&2
    exit 1
fi
