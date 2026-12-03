#!/bin/sh
set -eu
export PIPER_ESPEAKNG_DATA_DIRECTORY=/opt/alisa-rs/mvp
export TTS_THREADS="${TTS_THREADS:-2}"
export ORT_DYLIB_PATH=/opt/alisa-rs/ort-gpu/onnxruntime/capi/libonnxruntime.so.1.23.2
CUDA_LIBS=/opt/alisa-rs/cuda-libs
if [ ! -f "$ORT_DYLIB_PATH" ] || [ ! -d "$CUDA_LIBS" ]; then
  echo "CUDA runtime missing; falling back to CPU" >&2
  exec /opt/alisa-rs/run-cpu.sh
fi
LIBS="$(find "$CUDA_LIBS" -maxdepth 2 -type d -name lib | tr '\n' ':')"
export LD_LIBRARY_PATH="/opt/alisa-rs/ort-gpu/onnxruntime/capi:${LIBS}${LD_LIBRARY_PATH:+:$LD_LIBRARY_PATH}"
exec /opt/alisa-rs/mvp/alisa-rs-cuda \
  --http-host 0.0.0.0 \
  --http-port 9172 \
  --silero-dir /opt/alisa-rs/mvp/data \
  --model /opt/alisa-rs/mvp/data/ru_RU-alisa-medium.onnx \
  --config /opt/alisa-rs/mvp/data/ru_RU-alisa-medium.onnx.json \
  --execution-provider cuda
