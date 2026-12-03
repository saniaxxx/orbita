#!/bin/sh
# Copy the CUDA/cuDNN libraries needed by onnxruntime-gpu 1.23.2 into a
# standalone directory, so the CUDA build does not depend on a Python venv.
set -eu

DEST=${1:-/opt/alisa-rs/cuda-libs}
SRC=${NVIDIA_DIR:-/opt/qsg/venv/lib/python3.13/site-packages/nvidia}

mkdir -p "$DEST"
for package in cublas cudnn cuda_runtime cuda_nvrtc nvjitlink curand cufft cusolver cusparse; do
  test -d "$SRC/$package" || continue
  cp -a "$SRC/$package" "$DEST/"
done

test -d "$DEST/cublas/lib" && test -d "$DEST/cudnn/lib"
echo "CUDA libs ready: $DEST"
