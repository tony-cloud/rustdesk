#!/usr/bin/env bash
set -euo pipefail

if [[ $(uname -s) != Linux || $(uname -m) != aarch64 ]]; then
    echo "Build the RKMPP package on Ubuntu ARM64." >&2
    exit 1
fi
. /etc/os-release
if [[ ${ID:-} != ubuntu ]]; then
    echo "Build the RKMPP package on Ubuntu ARM64." >&2
    exit 1
fi

cd -- "$(dirname -- "$0")/.."
vcpkg_root=$(cd -- "${VCPKG_ROOT:?Set VCPKG_ROOT to a bootstrapped vcpkg checkout}" && pwd -P)
if [[ ! -x "$vcpkg_root/vcpkg" ]]; then
    echo "Bootstrap vcpkg in $vcpkg_root first." >&2
    exit 1
fi

build_root=${TCDESK_RKMPP_BUILD_DIR:-"$PWD/target/rkmpp"}
mkdir -p -- "$build_root"
build_root=$(cd -- "$build_root" && pwd -P)
if [[ "$build_root" == "$vcpkg_root" ]]; then
    echo "Set TCDESK_RKMPP_BUILD_DIR to a separate build directory." >&2
    exit 1
fi
mkdir -p -- "$build_root/cache"

VCPKG_BINARY_SOURCES="clear;files,$build_root/cache,readwrite" "$vcpkg_root/vcpkg" install \
    --triplet=arm64-linux --host-triplet=arm64-linux --x-feature=rkmpp \
    --x-install-root="$build_root/installed" --x-buildtrees-root="$build_root/buildtrees" \
    --x-packages-root="$build_root/packages"

TCDESK_RKMPP_BUILD_DIR="$build_root" VCPKG_ROOT="$build_root" \
    python3 build.py --flutter --unix-file-copy-paste --rkmpp "$@"
