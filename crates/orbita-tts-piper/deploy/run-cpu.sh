#!/bin/sh
set -eu
export PIPER_ESPEAKNG_DATA_DIRECTORY=/opt/alisa-rs/mvp
export TTS_THREADS="${TTS_THREADS:-2}"
exec /opt/alisa-rs/mvp/alisa-rs-cpu \
  --http-host 0.0.0.0 \
  --http-port 9172 \
  --silero-dir /opt/alisa-rs/mvp/data \
  --model /opt/alisa-rs/mvp/data/ru_RU-alisa-medium.onnx \
  --config /opt/alisa-rs/mvp/data/ru_RU-alisa-medium.onnx.json \
  --execution-provider cpu
