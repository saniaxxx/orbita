#!/usr/bin/env bash
# Install the pinned TEN VAD shared library for orbita-asr.
#
# The .so is NOT committed to git. This script downloads the pinned source
# tarball, verifies it, extracts only the prebuilt Linux x64 library, the C
# header and the licence files, and installs them under /opt/orbita.
#
# Pin: TEN-framework/ten-vad tag v1.0-ONNX
#      commit 8e96899ba05a8e8c0e883ec7417e7a144bd9dec0
# Licence: Apache-2.0 with additional Agora conditions (see ten-vad/LICENSE),
#          plus BSD-2-Clause/BSD-3-Clause notices (see ten-vad/NOTICES).
set -euo pipefail
IFS=$'\n\t'

readonly TEN_VAD_COMMIT="8e96899ba05a8e8c0e883ec7417e7a144bd9dec0"
readonly TEN_VAD_TAG="v1.0-ONNX"
readonly TARBALL_URL="https://codeload.github.com/TEN-framework/ten-vad/tar.gz/${TEN_VAD_COMMIT}"
readonly TARBALL_SHA256="4e4d3429c33f11346abd7f3f4292587f4bb7021be3d6e0b478e4be11889274a5"
readonly LIB_SHA256="5abfe6bf6e9a4fcea6b440240f0a9a0f431ab5006e48a4e16465ebe681ffd90f"
readonly PREFIX="${TEN_VAD_PREFIX:-/opt/orbita}"
readonly LIB_PATH="${TEN_VAD_LIB:-$PREFIX/lib/libten_vad.so}"
readonly HEADER_PATH="$PREFIX/include/ten_vad.h"
readonly LICENSE_DIR="$PREFIX/share/licenses/ten-vad"
readonly SCRIPT_DIR=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)

usage() {
  cat <<'EOF'
Usage: install-ten-vad.sh [--check] [--force]

  --check   verify the installed library/header/licence, download nothing
  --force   reinstall even when the installed library hash matches

Environment:
  TEN_VAD_PREFIX  install prefix (default /opt/orbita)
  TEN_VAD_LIB     library path (default $TEN_VAD_PREFIX/lib/libten_vad.so)
  TEN_VAD_SHA256  override the expected hash only if the pinned tarball is
                  replaced and the new hash is recorded
EOF
}

check_only=0
force=0
while [ "$#" -gt 0 ]; do
  case "$1" in
    --check) check_only=1 ;;
    --force) force=1 ;;
    -h|--help) usage; exit 0 ;;
    *) echo "error: unknown argument: $1" >&2; usage >&2; exit 2 ;;
  esac
  shift
done

sha256_of() {
  if command -v sha256sum >/dev/null 2>&1; then
    sha256sum "$1" | awk '{print $1}'
  elif command -v shasum >/dev/null 2>&1; then
    shasum -a 256 "$1" | awk '{print $1}'
  else
    echo "error: sha256sum or shasum is required" >&2
    exit 1
  fi
}

expected_lib_sha=${TEN_VAD_SHA256:-$LIB_SHA256}

check_native_deps() {
  [ -f "$LIB_PATH" ] || return 0
  command -v ldd >/dev/null 2>&1 || return 0
  local missing
  missing=$(ldd "$LIB_PATH" 2>/dev/null | awk '/not found/ {print $1}' | sort -u | tr '\n' ' ' || true)
  if [ -n "$missing" ]; then
    echo "  BAD  $LIB_PATH needs missing libraries: $missing" >&2
    echo "       Debian: apt-get install libc++1 (provides libc++.so.1/libc++abi.so.1)" >&2
    return 1
  fi
  echo "  ok   native dependencies resolved"
  return 0
}

check_installed() {
  local ok=0
  if [ -f "$LIB_PATH" ]; then
    actual=$(sha256_of "$LIB_PATH")
    if [ "$actual" = "$expected_lib_sha" ]; then
      echo "  ok   $LIB_PATH"
    else
      echo "  BAD  $LIB_PATH (sha256 $actual)" >&2
      ok=1
    fi
  else
    echo "  MISSING $LIB_PATH" >&2
    ok=1
  fi
  for f in "$HEADER_PATH" "$LICENSE_DIR/LICENSE" "$LICENSE_DIR/NOTICES"; do
    if [ -f "$f" ]; then
      echo "  ok   $f"
    else
      echo "  MISSING $f" >&2
      ok=1
    fi
  done
  check_native_deps || ok=1
  return "$ok"
}

if [ "$check_only" -eq 1 ]; then
  echo "checking TEN VAD (tag $TEN_VAD_TAG, commit $TEN_VAD_COMMIT)"
  check_installed
  echo "set: VAD=ten TEN_VAD_LIB=$LIB_PATH"
  exit 0
fi

if [ "$(id -u)" -ne 0 ] && [ ! -w "$(dirname "$LIB_PATH")" ]; then
  echo "error: run as root to install under $PREFIX" >&2
  exit 1
fi
command -v curl >/dev/null 2>&1 || { echo "error: curl is required" >&2; exit 1; }
command -v tar >/dev/null 2>&1 || { echo "error: tar is required" >&2; exit 1; }

if [ "$force" -eq 0 ] && check_installed >/dev/null 2>&1; then
  echo "TEN VAD already installed at $LIB_PATH (hash ok)"
  check_installed
  exit 0
fi

tmpdir=$(mktemp -d)
cleanup() { rm -rf "$tmpdir"; }
trap cleanup EXIT

echo "fetch $TARBALL_URL"
curl -fsSL --retry 5 --retry-delay 2 --connect-timeout 20 \
  -o "$tmpdir/ten-vad.tar.gz" "$TARBALL_URL"

actual=$(sha256_of "$tmpdir/ten-vad.tar.gz")
if [ "$actual" != "$TARBALL_SHA256" ]; then
  echo "error: tarball SHA256 mismatch" >&2
  echo "  expected $TARBALL_SHA256" >&2
  echo "  actual   $actual" >&2
  exit 1
fi

# Treat the archive as data only: extract, copy known files, execute nothing.
tar -xzf "$tmpdir/ten-vad.tar.gz" -C "$tmpdir"
src="$tmpdir/ten-vad-$TEN_VAD_COMMIT"
for f in "$src/lib/Linux/x64/libten_vad.so" "$src/include/ten_vad.h" \
         "$src/LICENSE" "$src/NOTICES"; do
  [ -f "$f" ] || { echo "error: missing $f in tarball" >&2; exit 1; }
done

actual=$(sha256_of "$src/lib/Linux/x64/libten_vad.so")
if [ "$actual" != "$expected_lib_sha" ]; then
  echo "error: extracted libten_vad.so SHA256 mismatch" >&2
  echo "  expected $expected_lib_sha" >&2
  echo "  actual   $actual" >&2
  exit 1
fi

install -d -m 0755 "$(dirname "$LIB_PATH")" "$(dirname "$HEADER_PATH")" "$LICENSE_DIR"
install -m 0644 "$src/lib/Linux/x64/libten_vad.so" "$LIB_PATH"
install -m 0644 "$src/include/ten_vad.h" "$HEADER_PATH"
install -m 0644 "$src/LICENSE" "$LICENSE_DIR/LICENSE"
install -m 0644 "$src/NOTICES" "$LICENSE_DIR/NOTICES"
cat > "$LICENSE_DIR/SOURCE" <<EOF
Project: TEN VAD (TEN-framework/ten-vad)
Tag: $TEN_VAD_TAG
Commit: $TEN_VAD_COMMIT
Tarball: $TARBALL_URL
Tarball SHA256: $TARBALL_SHA256
Linux x64 library SHA256: $LIB_SHA256
Licence: Apache-2.0 with additional Agora conditions; see LICENSE.
Third-party notices: see NOTICES (LPCNet, BSD-2-Clause/BSD-3-Clause).
Installed by: orbita deploy/asr/install-ten-vad.sh
EOF
chmod 0644 "$LICENSE_DIR/SOURCE"

if ! check_installed >/dev/null; then
  echo "error: TEN VAD files are installed but the check failed (see messages above)" >&2
  exit 1
fi

echo "TEN VAD installed:"
echo "  lib:     $LIB_PATH"
echo "  header:  $HEADER_PATH"
echo "  licence: $LICENSE_DIR"
echo "systemd: Environment=VAD=ten Environment=TEN_VAD_LIB=$LIB_PATH"
