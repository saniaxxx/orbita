#!/bin/sh
# Fetch the ONNX Runtime GPU build that matches ort rc.11 (ORT 1.23.2).
# The CUDA binary loads it via ORT_DYLIB_PATH; it is not linked at build time.
set -eu

DEST=${1:-/opt/alisa-rs/ort-gpu}
UV=${UV:-uv}

"$UV" pip install --target "$DEST" --no-deps onnxruntime-gpu==1.23.2
LIB="$DEST/onnxruntime/capi/libonnxruntime.so.1.23.2"
test -f "$LIB"
echo "ORT GPU ready: $LIB"
