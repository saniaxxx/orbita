#!/bin/sh
# Fetch the GPL piper-rs/espeak-ng tree outside git and apply the small MIT
# patches kept in vendor/piper-rs/.
set -eu

ROOT=$(CDPATH= cd -- "$(dirname -- "$0")/.." && pwd)
REPO=$(CDPATH= cd -- "$ROOT/../.." && pwd)
DEST="$REPO/vendor-gpl/piper-rs"
REV=d70b0970a87453f3476b5fd6cf9edf329be8b445

if [ ! -d "$DEST/.git" ]; then
  mkdir -p "$REPO/vendor-gpl"
  git clone https://github.com/thewh1teagle/piper-rs "$DEST"
fi

git -C "$DEST" fetch --all --tags
git -C "$DEST" checkout "$REV"

cp "$ROOT/vendor/piper-rs/lib.rs" "$DEST/src/lib.rs"
cp "$ROOT/vendor/piper-rs/model.rs" "$DEST/src/model.rs"
cp "$ROOT/vendor/piper-rs/Cargo.toml" "$DEST/Cargo.toml"

# espeak-ng is GPL-3 and is fetched as a submodule, never committed here.
git -C "$DEST" submodule update --init --recursive

echo "vendor ready: $DEST"
