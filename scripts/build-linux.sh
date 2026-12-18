#!/usr/bin/env bash
# Cross-build the Linux release binaries on the Mac (the server never builds).
#
#   scripts/build-linux.sh                  # quasar, adapter, voice agent
#   scripts/build-linux.sh orbita-tv ...    # explicit packages
#
# Binaries land in dist/linux/. The target glibc must match the containers
# (Debian 13 / glibc 2.41); libstdc++ and libgcc_s are pulled from CT111 once
# because ort-sys links a GCC-built ONNX Runtime.
set -euo pipefail
cd "$(dirname "$0")/.."

export PATH="$HOME/.cargo/bin:$HOME/.rustup/toolchains/stable-x86_64-apple-darwin/bin:$PATH"
export CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-/tmp/orbita-target}"
# audiopus_sys (Opus) ships a CMakeLists older than CMake 4 accepts.
export CMAKE_POLICY_VERSION_MINIMUM=3.5

target="${TARGET_TRIPLE:-x86_64-unknown-linux-gnu.2.41}"
triple="${target%%.*}"
pve="${PVE:-192.168.250.10}"
cross_lib="${CROSS_LIB:-$HOME/.cache/orbita-cross}"

if [ ! -f "$cross_lib/libstdc++.so.6" ] || [ ! -f "$cross_lib/libgcc_s.so.1" ]; then
  echo "pulling target libstdc++ and libgcc_s from CT111"
  mkdir -p "$cross_lib"
  ssh -o ConnectTimeout=10 "root@$pve" \
    'pct pull 111 /usr/lib/x86_64-linux-gnu/libstdc++.so.6 /tmp/libstdc++.so.6 && pct pull 111 /usr/lib/x86_64-linux-gnu/libgcc_s.so.1 /tmp/libgcc_s.so.1'
  scp -q "root@$pve:/tmp/libstdc++.so.6" "root@$pve:/tmp/libgcc_s.so.1" "$cross_lib/"
  ssh -o ConnectTimeout=10 "root@$pve" 'rm -f /tmp/libstdc++.so.6 /tmp/libgcc_s.so.1'
fi

export RUSTFLAGS="-C link-arg=-L$cross_lib -C link-arg=-l:libstdc++.so.6 -C link-arg=-l:libgcc_s.so.1"

packages=("$@")
if [ ${#packages[@]} -eq 0 ]; then
  packages=(orbita-quasar orbita-station-adapter orbita-hermes-bridge)
fi

args=()
for package in "${packages[@]}"; do
  args+=(-p "$package")
done

mkdir -p dist/linux
# A failed build must not leave yesterday's binary for deploy.sh to pick up.
for package in "${packages[@]}"; do
  rm -f "dist/linux/$package"
done

cargo zigbuild --release --target "$target" "${args[@]}"

for package in "${packages[@]}"; do
  cp "$CARGO_TARGET_DIR/$triple/release/$package" "dist/linux/$package"
  echo "built dist/linux/$package"
done
