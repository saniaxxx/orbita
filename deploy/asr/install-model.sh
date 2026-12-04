#!/usr/bin/env bash
# Download the pinned GigaAM v4 ONNX export for orbita-asr.
#
# Weights are never committed to git. The script is idempotent: files that
# already match their SHA256 are skipped, mismatches are re-downloaded to a
# temporary name and verified before an atomic rename.
#
# Model: istupakov/gigaam-v4-onnx, commit
#   a1aca9f54f4e6bb5703836d8978548e2fdab1583, MIT.
# Engine: GIGAAM_MODEL=v4_e2e_rnnt GIGAAM_QUANTIZATION=int8 CPU/ORT.
set -euo pipefail
IFS=$'\n\t'

readonly COMMIT="a1aca9f54f4e6bb5703836d8978548e2fdab1583"
readonly BASE_URL="https://huggingface.co/istupakov/gigaam-v4-onnx/resolve/${COMMIT}"
MODEL_DIR=${MODEL_DIR:-/opt/orbita/models/gigaam-v4-onnx}

# name|sha256|size (bytes)
readonly FILES=(
  "config.json|b59c9ed104261ee91ae634e545cded67dd351c9cb80613b54d1fcdd7965eb1a3|136"
  "v4_rnnt_encoder.int8.onnx|3abfdcb3eb0d5577b217c3e5ccb7ce7a758aa3d44e8f4b5e3ebe27d03d39c157|246558713"
  "v4_rnnt_e2e_decoder.int8.onnx|2a99ad1b0628ed070c1abacfa96625580b9bdc53c698191a4946855e3c42bd5a|2156586"
  "v4_rnnt_e2e_joint.int8.onnx|e1071b3d31206d9afcc4e9f9e13fea4f8e2fe3f32aaecce1195d1a886849372b|695687"
  "v4_rnnt_e2e_vocab.txt|4af4f59269ff664ea6a55838b12fa0cb5e07bd5e019202b4d38b3fbc9275e923|9982"
)

usage() {
  cat <<'EOF'
Usage: install-model.sh [--check] [--force] [--dir DIR]

  --check   verify an existing directory, download nothing
  --force   re-download every file even if its hash already matches
  --dir     target directory (default /opt/orbita/models/gigaam-v4-onnx)

Environment:
  MODEL_DIR  same as --dir
EOF
}

check_only=0
force=0
while [ "$#" -gt 0 ]; do
  case "$1" in
    --check) check_only=1 ;;
    --force) force=1 ;;
    --dir)
      [ "$#" -ge 2 ] || { echo "error: --dir needs a value" >&2; exit 2; }
      MODEL_DIR=$2
      shift
      ;;
    -h|--help) usage; exit 0 ;;
    *) echo "error: unknown argument: $1" >&2; usage >&2; exit 2 ;;
  esac
  shift
done

if [ "$check_only" -eq 0 ] && [ "$(id -u)" -ne 0 ] && [ ! -w "$(dirname "$MODEL_DIR")" ]; then
  echo "error: run as root for $MODEL_DIR (or pick a writable --dir)" >&2
  exit 1
fi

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

verify_file() {
  local name=$1 expected=$2 size=$3 path="$MODEL_DIR/$1" actual
  [ -f "$path" ] || return 1
  actual=$(sha256_of "$path")
  if [ "$actual" != "$expected" ]; then
    echo "  hash mismatch: $name" >&2
    return 1
  fi
  local actual_size
  actual_size=$(wc -c < "$path" | tr -d ' ')
  if [ "$actual_size" != "$size" ]; then
    echo "  size mismatch: $name ($actual_size != $size)" >&2
    return 1
  fi
  return 0
}

if [ "$check_only" -eq 1 ]; then
  failures=0
  echo "checking $MODEL_DIR (commit $COMMIT)"
  for entry in "${FILES[@]}"; do
    IFS='|' read -r name hash size <<< "$entry"
    if verify_file "$name" "$hash" "$size"; then
      echo "  ok   $name"
    else
      echo "  MISSING or BAD: $MODEL_DIR/$name" >&2
      failures=$((failures + 1))
    fi
  done
  if [ "$failures" -ne 0 ]; then
    echo "error: $failures file(s) failed; run install-model.sh" >&2
    exit 1
  fi
  echo "all model files match the pinned hashes"
  exit 0
fi

command -v curl >/dev/null 2>&1 || { echo "error: curl is required" >&2; exit 1; }
install -d -m 0755 "$MODEL_DIR"

# Rough disk preflight: encoder dominates at ~235 MiB.
need_mb=300
avail_mb=$(df -Pk "$MODEL_DIR" | awk 'NR==2 {print int($4/1024)}')
if [ "${avail_mb:-0}" -lt "$need_mb" ]; then
  echo "error: $MODEL_DIR has ${avail_mb:-?} MiB free, need at least ${need_mb} MiB" >&2
  exit 1
fi

tmp=$(mktemp "${MODEL_DIR}/.download.XXXXXX")
cleanup() { rm -f "$tmp" "$tmp.part"; }
trap cleanup EXIT

downloaded=0
for entry in "${FILES[@]}"; do
  IFS='|' read -r name hash size <<< "$entry"
  target="$MODEL_DIR/$name"
  if [ "$force" -eq 0 ] && verify_file "$name" "$hash" "$size"; then
    echo "skip  $name (hash ok)"
    continue
  fi
  echo "fetch $name (~$((size / 1024)) KiB)"
  curl -fsSL --retry 5 --retry-delay 2 --connect-timeout 20 \
    -o "$tmp.part" "$BASE_URL/$name"
  actual=$(sha256_of "$tmp.part")
  if [ "$actual" != "$hash" ]; then
    echo "error: SHA256 mismatch for $name" >&2
    echo "  expected $hash" >&2
    echo "  actual   $actual" >&2
    rm -f "$tmp.part"
    exit 1
  fi
  chmod 0644 "$tmp.part"
  mv -f "$tmp.part" "$target"
  downloaded=$((downloaded + 1))
done

# Re-run the full check so a partially pre-existing directory cannot pass.
failures=0
for entry in "${FILES[@]}"; do
  IFS='|' read -r name hash size <<< "$entry"
  verify_file "$name" "$hash" "$size" || failures=$((failures + 1))
done
if [ "$failures" -ne 0 ]; then
  echo "error: $failures file(s) still fail verification" >&2
  exit 1
fi

echo "model ready: $MODEL_DIR ($downloaded file(s) downloaded)"
echo "set: GIGAAM_MODEL=v4_e2e_rnnt GIGAAM_QUANTIZATION=int8 GIGAAM_DEVICE=cpu GIGAAM_MODEL_DIR=$MODEL_DIR"
