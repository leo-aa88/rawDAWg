#!/usr/bin/env bash
# Fetch the Steinberg ASIO SDK that rawDAWg's Windows builds are made with, pinned by checksum
# (ADR 0010), and print the directory to put in CPAL_ASIO_DIR.
#
#   export CPAL_ASIO_DIR="$(packaging/windows/fetch-asio-sdk.sh)"        # Git Bash
#   $env:CPAL_ASIO_DIR = bash packaging/windows/fetch-asio-sdk.sh        # PowerShell
#
# Without CPAL_ASIO_DIR the `asio-sys` build script downloads whatever SDK Steinberg serves
# that day into the temp directory. This script exists so that official builds always use
# the reviewed version: a new SDK means a new URL and checksum here, in one place.
#
# Usage: fetch-asio-sdk.sh [DESTINATION]   (default: target/asio-sdk under the repository)
set -euo pipefail

SDK_URL="https://download.steinberg.net/sdk_downloads/ASIO-SDK_2.3.4_2025-10-15.zip"
SDK_SHA256="d5ebf0c20dd2c5f43771fd0c1418f4b361bf52434ee670097cfa6b3a335e2eca"

root="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
dest="${1:-$root/target/asio-sdk}"
zip="$dest/asiosdk.zip"
sdk="$dest/ASIOSDK"

sha256_of() {
  if command -v sha256sum >/dev/null 2>&1; then sha256sum "$1" | cut -d' ' -f1; else shasum -a 256 "$1" | cut -d' ' -f1; fi
}

mkdir -p "$dest"
if [ ! -f "$zip" ] || [ "$(sha256_of "$zip")" != "$SDK_SHA256" ]; then
  curl -sSfL --retry 3 --retry-delay 5 -o "$zip" "$SDK_URL" >&2
fi
got="$(sha256_of "$zip")"
if [ "$got" != "$SDK_SHA256" ]; then
  echo "ASIO SDK checksum mismatch: got $got, expected $SDK_SHA256 (from $SDK_URL)" >&2
  echo "Steinberg may have replaced the file. Review the new SDK and its license before updating the pin." >&2
  rm -f "$zip"
  exit 1
fi
# an extracted tree is reused only when it came from the zip verified above: after a new pin,
# an older tree left in place would otherwise be handed to the build
stamp="$sdk/.rawdawg-sdk-sha256"
if [ ! -f "$sdk/common/asio.h" ] || [ "$(cat "$stamp" 2>/dev/null)" != "$SDK_SHA256" ]; then
  rm -rf "$sdk"
  if command -v unzip >/dev/null 2>&1; then
    unzip -q -o "$zip" -d "$dest" >&2
  else
    # a Windows shell without unzip
    powershell -NoProfile -Command "Expand-Archive -Path '$(cygpath -w "$zip")' -DestinationPath '$(cygpath -w "$dest")' -Force" >&2
  fi
  test -f "$sdk/common/asio.h" || { echo "ASIO SDK layout not as expected under $sdk" >&2; exit 1; }
  printf '%s\n' "$SDK_SHA256" > "$stamp"
fi

# a Windows path for cargo when run from Git Bash / MSYS
if command -v cygpath >/dev/null 2>&1; then cygpath -w "$sdk"; else echo "$sdk"; fi
