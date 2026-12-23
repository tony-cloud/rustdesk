#!/bin/sh
set -eu
umask 022
export LC_ALL=C

if [ $# -ne 2 ]; then
    echo "Usage: $0 <rust-target-triple> <output-binary>" >&2
    exit 2
fi

repo=$(cd "$(dirname "$0")/../.." && pwd)
target=$1
output=$2
rust_version=1.90.0

case "$target" in
    x86_64-unknown-linux-gnu)
        rust_sha256=e453bae1c68d02fe2eae065c5452d5731308164cd154154c6ee442d2fa590685
        ;;
    aarch64-unknown-linux-gnu)
        rust_sha256=293f412e3412c3aa3398c78ebbdf898fa08eacad80c85a7332ce1a455504c5fc
        ;;
    armv7-unknown-linux-gnueabihf)
        rust_sha256=06cfb7f1bd3ce50480eed73ad9ae4f8f665d154fa4c713bc08541197eecd4ae0
        ;;
    i686-unknown-linux-gnu)
        rust_sha256=8f389b9eb1513785f5589816b60b5a7ca3b24c29bedce7ec0d1c2f8c3ccfb0cc
        ;;
    *)
        echo "Unsupported tcdesk-host Linux target: $target" >&2
        exit 1
        ;;
esac

prefix=/opt/rust-tcdesk-host-$rust_version
if [ ! -x "$prefix/bin/cargo" ]; then
    stage=$(mktemp -d)
    trap 'rm -rf "$stage"' EXIT
    tarball="$stage/rust.tar.gz"
    curl -fsSL -o "$tarball" "https://static.rust-lang.org/dist/rust-${rust_version}-${target}.tar.gz"
    echo "${rust_sha256}  ${tarball}" | sha256sum -c -
    tar -xzf "$tarball" -C "$stage"
    "$stage/rust-${rust_version}-${target}/install.sh" --prefix="$prefix" --without=rust-docs
    rm -rf "$stage"
    trap - EXIT
fi

output_dir=$(dirname "$output")
mkdir -p "$output_dir"
output="$(cd "$output_dir" && pwd)/$(basename "$output")"

# Ensure tcdesk-host uses its own lockfile, sparse registry, static OpenSSL, and no GUI/FFmpeg features.
openssl_lib_dir=$(pkg-config --variable=libdir openssl)
openssl_include_dir=$(pkg-config --variable=includedir openssl)
[ -f "$openssl_lib_dir/libssl.a" ] && [ -f "$openssl_lib_dir/libcrypto.a" ] || {
    echo "Missing static OpenSSL archives in $openssl_lib_dir" >&2
    exit 1
}

cargo_home=$(mktemp -d)
trap 'rm -rf "$cargo_home" "$repo/tcdesk-host/target" "$prefix"' EXIT
(
    cd "$repo/tcdesk-host"
    export PATH="$prefix/bin:$PATH"
    export CARGO_HOME="$cargo_home"
    export CARGO_INCREMENTAL=0
    export OPENSSL_STATIC=1
    export OPENSSL_NO_PKG_CONFIG=1
    export OPENSSL_LIB_DIR="$openssl_lib_dir"
    export OPENSSL_INCLUDE_DIR="$openssl_include_dir"
    unset CARGO_PROFILE_RELEASE_LTO CARGO_PROFILE_RELEASE_CODEGEN_UNITS
    # shellcheck disable=SC2086
    cargo build --locked --release ${HOST_CARGO_JOBS:-}
)

install -Dm755 "$repo/tcdesk-host/target/release/tcdesk-host" "$output"
env -u DISPLAY -u WAYLAND_DISPLAY "$output" --help >/dev/null
env -u DISPLAY -u WAYLAND_DISPLAY "$output" --version | grep -Eq '^tcdesk-host [0-9]+\.[0-9]+\.[0-9]+$'
needed=$(readelf -d "$output" | grep NEEDED || true)
if printf '%s\n' "$needed" | grep -Eqi 'lib(X11|xcb|wayland|xkbcommon|gtk|gdk|Qt|flutter|sciter|avcodec|avutil|swscale|ssl|crypto)'; then
    printf '%s\n' "$needed" >&2
    echo "Unexpected GUI, FFmpeg or dynamic OpenSSL dependency in $output" >&2
    exit 1
fi
