#!/bin/sh
set -eu
export PIPER_ESPEAKNG_DATA_DIRECTORY=/opt/alisa-rs/mvp
export ORT_DYLIB_PATH=/opt/alisa-rs/ort-gpu/onnxruntime/capi/libonnxruntime.so.1.23.2
NV_LIBS="${NV_LIBS:-}"
export LD_LIBRARY_PATH="/opt/alisa-rs/ort-gpu/onnxruntime/capi:${NV_LIBS}${LD_LIBRARY_PATH:+:$LD_LIBRARY_PATH}"
exec /opt/alisa-rs/mvp/alisa-rs-cuda \
  --http-host 0.0.0.0 \
  --http-port 9172 \
  --silero-dir /opt/alisa-rs/mvp/data \
  --model /opt/alisa-rs/mvp/data/ru_RU-alisa-medium.onnx \
  --config /opt/alisa-rs/mvp/data/ru_RU-alisa-medium.onnx.json \
  --execution-provider cuda
