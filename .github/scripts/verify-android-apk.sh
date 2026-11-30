#!/usr/bin/env bash
set -euo pipefail

apk=$1
tools_dir="${ANDROID_HOME:-/usr/local/lib/android/sdk}/build-tools/${ANDROID_SIGN_TOOL_VERSION}"
expected_signer=3e5f3f3c8d3755935c5db3877f70d0371410762bf51c9e1a06f2eb4b197772c7
# Build Tools 37 labels signing certificates by scheme. Source stamps have their own certificate.
signer="$("$tools_dir/apksigner" verify --print-certs "$apk" |
  sed -nE '/^Source Stamp Signer:? certificate /d; s/^.* certificate SHA-256 digest: ([a-fA-F0-9]{64})$/\1/p')"
if [[ "${signer,,}" != "$expected_signer" ]]; then
  echo '::error::Android APK does not have the TcDesk release signer.'
  exit 1
fi

package="$("$tools_dir/aapt2" dump badging "$apk" | awk -F"'" '/^package: / { print $2 }')"
if [[ "$package" != org.tonycloud.tcdesk ]]; then
  echo '::error::Android APK does not have the TcDesk application ID.'
  exit 1
fi
