# qsg-asr EOU patch (`feat/asr-eou`)

Patch for the stand clone `github.com/v3rt3p/quasistreaming-gigam` at
`e1770f1` (`fix: make it runnable on macos`). It is not an upstream change.

## Why

Ten VAD on the gained station stream marks amplified room noise as speech.
The end-of-utterance silence never reaches 800 ms, so quasar receives its first
`end_of_utt=true` only at `max_utterance` (8 s) or later. Example: `Ты кто?`
partial at 11:32:01.7, final at 11:32:06.5.

The same patch also removes a second gain on the recognition path: the
streaming path already multiplies by `INPUT_GAIN`; `recognize_audio` multiplied
by it again, feeding GigaAM values far outside `[-1, 1]`. On the stand
recordings that double gain garbled the text (`Кто?` instead of
`Алиса, ты кто?`).

## Changes

- `asr_core/processors/vad_processor.py`
  - `VAD_ENERGY_GATE_RATIO` (0 = off): drop VAD segments whose int16 RMS is
    below `peak_segment_rms * ratio`; the peak is updated only from kept
    segments and reset per utterance.
  - `VAD_ENERGY_GATE_MAX_RMS` (default 900): caps the threshold so a loud
    transient cannot suppress quieter speech. It is raw int16 RMS **after**
    `INPUT_GAIN`; 900 is tuned for the station's `INPUT_GAIN=30`.
  - `VAD_ENERGY_GATE_DEBUG=1` logs `vad_energy_gate` decisions.
- `quasistreaming-server.py`
  - `INPUT_GAIN` is applied once, in the streaming path.
  - `RECOGNIZE_GAIN` (default 1) is used by `recognize_audio`; do not set it
    to `INPUT_GAIN` on this path.
  - Startup log prints both gains.

## Stand configuration

`/etc/systemd/system/qsg-asr.service.d/10-orbita-eou.conf`:

```ini
[Service]
Environment=RECOGNIZE_GAIN=1
Environment=VAD_ENERGY_GATE_RATIO=0.3
Environment=VAD_ENERGY_GATE_MAX_RMS=900
```

`INPUT_GAIN=30` and the rest stay in `qsg-asr.service`.

Apply:

```sh
cd /opt/qsg
git apply /path/to/deploy/asr/qsg-orbita.patch
systemctl daemon-reload
systemctl restart qsg-asr
journalctl -u qsg-asr -n 20 --no-pager   # started on :8006 (INPUT_GAIN=30.0 RECOGNIZE_GAIN=1.0)
```

Rollback:

```sh
cd /opt/qsg
git checkout -- asr_core/processors/vad_processor.py quasistreaming-server.py
rm -f /etc/systemd/system/qsg-asr.service.d/10-orbita-eou.conf
systemctl daemon-reload
systemctl restart qsg-asr
```

Backup on CT100: `/root/backup-qsg-eou-20261108/`.

## Verification

- **L2, CPU test instance, stand recordings:** `Алиса, ты кто?` final in
  2.98 s (full text); long 9 s phrase EOU detected about 1 s after the last
  speech instead of `max_utterance`; `Алиса, … pause … вопрос` keeps the full
  question; no premature `С.` final at `VAD_MIN_SPEECH_DURATION=1.5`.
- **L3, live `qsg-asr` on GPU, direct replay to `:8006`:** `Алиса, ты кто?`
  final 2.59 s; long phrase final 7.17 s with full text; pause phrase final
  3.84 s with full text; every final `reason=eou_silence`. `llama` stayed
  active, no new restarts.
- **Voice through the simulator (Vosk TTS → Ogg → quasar, warm OpenClaw):**
  short `Алиса, ты кто?` first audio 1.5 s on the second (warm) turn; long
  phrase 5.5 s (first audio 4.6 s); full question 7.7 s; question with a 0.5 s
  pause after `Алиса` 2.4 s. Each turn returned the full ASR text and an
  answer. The first empty response was quasar `MAX_WAIT=5 s` and a
  `continue`/`@@mm_semantic_frame` that `orbita-station-sim` does not handle,
  not ASR.
- Edge case: an artificial 1.0 s pause after `Алиса` exceeds the 800 ms EOU
  and yields `Алиса, какая сейчас`; the comma pause and a 0.5 s pause are
  intact. That is the 800 ms EOU trade-off, not the energy gate.

### Synthesized TTS level

Vosk TTS is much louder than the quiet station microphone. After the
streaming `INPUT_GAIN=30` the synthesized signal can reach peak 1.0
(clipping), and about one simulator run in three came out empty. The live
microphone path is unaffected. Normalize the Ogg in the test harness, not in
qsg:

```sh
ffmpeg -y -i phrase.wav -af "volume=0.45,apad=pad_dur=2.0" \
  -ar 48000 -ac 1 -c:a libopus -b:a 32k phrase.ogg
# or: -af "loudnorm=I=-20:TP=-2:LRA=7,apad=pad_dur=2.0"
```

Keep the phrase unchanged otherwise: the harness should exercise EOU, not
the TTS level.

Voice recordings under `/tmp/asr-audio` are private and are not copied into
this repository. Test harness and calibration scripts live only on CT100.

## Rust `orbita-asr` with GigaAM v4 (installed 04.12.2026, L4)

Status: the branch is merged into `main`; the unit is installed and enabled
on :8006. Production runs Rust `orbita-asr` on CPU with GigaAM-v4 e2e int8
and TEN VAD. Python `qsg-asr` is stopped and disabled; its unit and drop-ins
are kept for rollback. TEN VAD and qsg's energy gate are ported: `VAD=ten`
loads `libten_vad.so` at run time via `libloading`, and the segmenter is
locked to Python by a fixture. L2/L3 replay matched qsg's VAD
segment-for-segment; L4 on the live station passed on 04.12.2026.

TEN VAD is **not vendored**. Install the pinned copy with
`install-ten-vad.sh`; it lands at `/opt/orbita/lib/libten_vad.so` and is
byte-identical to qsg's library (`ten_vad` 1.0.6.10 / native 2.1.0, SHA256
`5abfe6bf…`, Apache-2.0 with additional conditions). Install `libc++1` on
Linux. The unit sets `TEN_VAD_LIB` to that path; qsg's copy remains a
fallback discovery path. `VAD=energy` remains an explicit fallback with a
startup warning; it is threshold-sensitive on pauses (see `docs/state.md`
§4c).

### VAD parity (L2/L3, 04.12.2026)

- `VAD=ten` uses the same `libten_vad.so` as qsg. A missing library fails
  startup with a message naming `TEN_VAD_LIB`; it never silently falls back.
- The port follows `vad_processor.py`: energy gate `VAD_ENERGY_GATE_RATIO=0.3`
  with `VAD_ENERGY_GATE_MAX_RMS=900`, `VAD_MIN_SILENCE_DURATION=0.6`,
  `VAD_MIN_SPEECH_DURATION=1.5`, `INPUT_GAIN` once before VAD, and
  `RECOGNIZE_GAIN=1`.
- On the 75-file replay set (45 Golos + 30 files with inserted pauses),
  Python and Rust matched on every file at `INPUT_GAIN=1` and again at
  `INPUT_GAIN=30`: identical kept segment lists, kept samples, first final
  event (reason, voice time, fed samples) and peak. The committed fixture
  `crates/orbita-asr/tests/fixtures/ten_vad_python.json` locks segmentation
  and the gate to Python using real TEN VAD frame flags.
- Live WebSocket replay (Rust on `127.0.0.1:8016`, qsg on `:8006`, both with
  `INPUT_GAIN=30`): 45 Golos gave 38 final/7 no_final on both; 30 pause files
  gave 30/30 final and the same short/full classification on 30/30. Text
  differences are the v3 (Python) versus v4 e2e (Rust) models, not VAD.
- L4 on the real station passed; the production cutover is done and
  rollback remains available.

### Model files (not committed)

Pinned export: `istupakov/gigaam-v4-onnx`, commit
`a1aca9f54f4e6bb5703836d8978548e2fdab1583`, MIT.

```sh
install -d /opt/orbita/models/gigaam-v4-onnx
cd /opt/orbita/models/gigaam-v4-onnx
base=https://huggingface.co/istupakov/gigaam-v4-onnx/resolve/a1aca9f54f4e6bb5703836d8978548e2fdab1583
for f in config.json v4_rnnt_encoder.int8.onnx \
         v4_rnnt_e2e_decoder.int8.onnx v4_rnnt_e2e_joint.int8.onnx \
         v4_rnnt_e2e_vocab.txt; do
  curl -fsSLO "$base/$f"
done
sha256sum -c <<'EOF'
b59c9ed104261ee91ae634e545cded67dd351c9cb80613b54d1fcdd7965eb1a3  config.json
3abfdcb3eb0d5577b217c3e5ccb7ce7a758aa3d44e8f4b5e3ebe27d03d39c157  v4_rnnt_encoder.int8.onnx
2a99ad1b0628ed070c1abacfa96625580b9bdc53c698191a4946855e3c42bd5a  v4_rnnt_e2e_decoder.int8.onnx
e1071b3d31206d9afcc4e9f9e13fea4f8e2fe3f32aaecce1195d1a886849372b  v4_rnnt_e2e_joint.int8.onnx
4af4f59269ff664ea6a55838b12fa0cb5e07bd5e019202b4d38b3fbc9275e923  v4_rnnt_e2e_vocab.txt
EOF
```

The export is MIT (`deploy/asr/LICENSE.istupakov-gigaam-v4-onnx`); GigaAM
itself is MIT. The model weights are not part of this repository.

### Build and test on a spare port

```sh
cargo build -p orbita-asr --release
install -m 0755 target/release/orbita-asr /usr/local/bin/orbita-asr
install -d /opt/orbita/asr
```

Test on `:8016` with the same environment as the unit but `PORT=8016` and
`HOST=127.0.0.1`, and drive it with a WebSocket client (config
`{"sample_rate":16000}`, PCM16 frames). Compare transcripts, EOU and p95 with
`qsg-asr`; keep the test instance off `:8006`. Preflight `free -m` ≥ 2 GiB,
set `CUDA_VISIBLE_DEVICES=` and keep `GIGAAM_DEVICE=cpu` so llama is not
touched. `examples/vad_segments` dumps the Rust VAD timeline for
segment-by-segment comparison with Python.

### Cutover (after the VAD gate and owner approval)

```sh
backup=/root/backup-qsg-before-orbita-asr-$(date +%Y%m%d-%H%M)
install -d "$backup"
systemctl cat qsg-asr > "$backup/qsg-asr.unit.txt"
cp -a /etc/systemd/system/qsg-asr.service* "$backup/"
cp -a /etc/systemd/system/qsg-asr.service.d "$backup/" 2>/dev/null || true
systemctl disable --now qsg-asr
install -m 0644 deploy/asr/orbita-asr.service /etc/systemd/system/
systemctl daemon-reload
systemctl enable --now orbita-asr
systemctl status orbita-asr --no-pager
journalctl -u orbita-asr -n 30 --no-pager
```

Verify `uni.ws`/station voice and the `:8006` health/WS contract; watch
`free -m` (Rust RSS ~0.45 GiB) and `nvidia-smi` (llama untouched).

### Rollback

```sh
systemctl disable --now orbita-asr
rm -f /etc/systemd/system/orbita-asr.service
systemctl daemon-reload
systemctl enable --now qsg-asr
systemctl status qsg-asr --no-pager
```

Keep the backup directory until the new service has passed L4. `qsg-asr` was
not restarted or modified during Stage 2; all Rust tests ran on `:8016`.
