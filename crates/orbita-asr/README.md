# orbita-asr

Streaming ASR service with the `quasistreaming-gigam` WebSocket contract
(config message, PCM16 frames, VAD/EOU transcript events). The model runs on
ONNX Runtime; the crate is a port of the MPL-2.0 quasistreaming-gigam service.

GigaAM v3 and v4 RNN-T are supported from the `onnx-asr` exports

- `istupakov/gigaam-v3-onnx` (MIT),
- `istupakov/gigaam-v4-onnx` (MIT).

Weights are not part of the repository. Put the files in a model directory and
set `GIGAAM_MODEL_DIR`.

## Environment

- `GIGAAM_MODEL` — `v3_e2e_rnnt` (default), `v3_rnnt`, `v3_e2e_ctc`,
  `v3_ctc`, `v4_rnnt` (raw head) or `v4_e2e_rnnt` (punctuated head).
- `GIGAAM_MODEL_DIR` — directory with `<model>_encoder[.int8].onnx`,
  `<model>_decoder…`, `<model>_joint…`, `<model>_vocab.txt`; v4 e2e uses the
  shared `v4_rnnt_encoder` plus `v4_rnnt_e2e_decoder/joint/vocab`.
- `GIGAAM_QUANTIZATION` — `none` (default) or `int8` (adds `.int8` to files).
- `GIGAAM_DEVICE` — `auto`, `cpu` or `cuda`; CUDA needs the `cuda` feature.
- `GIGAAM_MAX_TOKENS_PER_STEP` — optional override; defaults come from
  `config.json` (`max_tokens_per_step`: 3 for v3, 10 for v4) or the model name.
- `PORT` — default `8006`; use another port for an A/B test.
- `INPUT_GAIN` — applied **once**, in the streaming path before VAD (qsg's
  behaviour). `RECOGNIZE_GAIN` (default `1`) is applied at recognition, so a
  doubled gain does not reach GigaAM.

`config.json` is the `onnx-asr` file; when present its `features_size` (64)
and `subsampling_factor` (4) are validated against the engine.

## VAD

`VAD=ten` is the endpointing mode that matches qsg: it loads the TEN VAD C
library at run time through `libloading`.

- `TEN_VAD_LIB` — path to `libten_vad.so`. Without it the loader tries the
  dynamic loader search path, then the known `ten_vad` Python package paths
  (for example
  `/opt/qsg/venv/lib/python3.13/site-packages/ten_vad/lib/Linux/x64/libten_vad.so`)
  and `/opt/orbita/lib/libten_vad.so`. A missing library is a startup error,
  not a silent switch to another detector. On Linux the library needs
  `libc++.so.1`/`libc++abi.so.1` (Debian/Ubuntu package `libc++1`).
- `VAD_THRESHOLD` — TEN VAD speech probability, default `0.3` (same as qsg).
- `VAD_MIN_SILENCE_DURATION` — EOU silence in seconds, default `0.6` (the live
  `qsg-asr` unit value).
- `VAD_MIN_SPEECH_DURATION` — minimum utterance before EOU, default `1.5`.
- `VAD_MAX_SPEECH_DURATION` — hard cap, default `8`.
- `VAD_ENERGY_GATE_RATIO` / `VAD_ENERGY_GATE_MAX_RMS` — port of qsg's energy
  gate: drop segments whose raw int16 RMS is below
  `min(peak * ratio, max_rms)`; the peak resets per utterance. The live unit
  uses `0.3` / `900` (raw int16 after `INPUT_GAIN`). `0` disables the gate.
- `VAD_ENERGY_FALLBACK_ENABLED`, `VAD_ENERGY_FALLBACK_RMS`,
  `VAD_ENERGY_FALLBACK_PEAK` — qsg's whole-buffer fallback when VAD finds no
  segment (defaults `true`, `0.06`, `0.25`).

`VAD=energy` remains the explicit fallback for hosts without the native
library. It logs a warning at startup: its threshold is sensitive to
microphone gain, so it is not a drop-in replacement for TEN VAD.

The native library is **not** vendored. TEN VAD is Apache-2.0 **with
additional conditions** (see the `LICENSE`/`NOTICES` files in the
`ten-framework/ten-vad` repository); the Python wheel used on CT106 is
`ten_vad 1.0.6.10` with native library version `2.1.0`. Do not commit the
`.so`.

## Example: v4 e2e on CPU/int8

```sh
PORT=8016 ENGINE=gigaam VAD=ten \
TEN_VAD_LIB=/opt/qsg/venv/lib/python3.13/site-packages/ten_vad/lib/Linux/x64/libten_vad.so \
GIGAAM_MODEL=v4_e2e_rnnt \
GIGAAM_QUANTIZATION=int8 \
GIGAAM_DEVICE=cpu \
GIGAAM_MODEL_DIR=/opt/orbita/models/gigaam-v4-onnx \
VAD_ENERGY_GATE_RATIO=0.3 VAD_ENERGY_GATE_MAX_RMS=900 \
cargo run -p orbita-asr --release
```

`examples/vad_segments.rs` dumps the VAD segments and first-final decision for
one WAV file, for segment-by-segment comparison with qsg:

```sh
TEN_VAD_LIB=/path/libten_vad.so \
cargo run -p orbita-asr --no-default-features --example vad_segments -- \
  --vad ten --threshold 0.3 --eou-silence-ms 600 \
  --gate-ratio 0.3 --gate-max-rms 900 file.wav
```

`v4_rnnt` selects the raw head (lowercase, numbers spelled out); `v4_e2e_rnnt`
adds case, punctuation and numeric formatting. v4 CTC is not implemented yet.

## Tests

`cargo test -p orbita-asr` runs the pure unit and WebSocket-contract tests
without a model. The real-model test is opt-in:

```sh
GIGAAM_MODEL_DIR=... GIGAAM_TEST_WAV=... GIGAAM_TEST_TEXT="..." \
GIGAAM_MODEL=v4_e2e_rnnt GIGAAM_QUANTIZATION=int8 \
cargo test -p orbita-asr --features gigaam recognises_the_reference_phrase -- --nocapture
```

## Licences

The crate is MPL-2.0. The model exports are MIT (`istupakov/gigaam-v3-onnx`,
`istupakov/gigaam-v4-onnx`); GigaAM itself is MIT (`salute-developers/GigaAM`).
TEN VAD (`ten-framework/ten-vad`) is Apache-2.0 with additional conditions; it
is loaded from the host at run time and not part of this repository.
