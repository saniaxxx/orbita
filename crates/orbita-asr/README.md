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

`config.json` is the `onnx-asr` file; when present its `features_size` (64)
and `subsampling_factor` (4) are validated against the engine.

## Example: v4 e2e on CPU/int8

```sh
PORT=8016 ENGINE=gigaam VAD=energy \
GIGAAM_MODEL=v4_e2e_rnnt \
GIGAAM_QUANTIZATION=int8 \
GIGAAM_DEVICE=cpu \
GIGAAM_MODEL_DIR=/opt/orbita/models/gigaam-v4-onnx \
cargo run -p orbita-asr --release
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
