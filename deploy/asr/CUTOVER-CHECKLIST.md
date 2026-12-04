# ASR cutover checklist: qsg-asr (Python/torch) → orbita-asr (Rust/CPU)

Status: **prepared, not executed**. This package is L0 (static files and shell
syntax only). Nothing below has been run on CT106 in this step. Production is
still Python `qsg-asr` on `:8006`; `:9172` (TTS) and `:8090` (llama) are not
touched by these scripts.

## 0. What must be true before scheduling the window

- [ ] The TEN VAD port is merged and its final commit is recorded. At the
      prepared branch HEAD `f037d07`, `orbita-asr` accepts only `VAD=energy`
      and ignores `VAD_ENERGY_GATE_RATIO` / `VAD_ENERGY_GATE_MAX_RMS`.
      `cutover.sh` will stop at preflight until `VAD=ten` starts and serves
      `/health` with `"vad":"ten"`.
- [ ] The energy gate is implemented in the Rust streaming path, after
      `INPUT_GAIN`, with the same semantics as `deploy/asr/qsg-orbita.patch`
      (peak updated only from kept segments, reset per utterance, cap 900).
- [ ] `cargo fmt --all --check`, `cargo clippy --workspace --all-targets --
      -D warnings`, `cargo test --workspace` are green on the final commit.
- [ ] `install-model.sh --check` and `install-ten-vad.sh --check` pass on
      CT106. The latter also runs `ldd`; install Debian `libc++1` if it reports
      missing `libc++.so.1`/`libc++abi.so.1`.
- [ ] A maintenance window is agreed with the owner; the station is idle.
      Rollback is expected to take < 2 minutes (qsg model load is ~16 s).
- [ ] Free RAM on CT106 is at least 1.5 GiB before starting: Rust RSS is
      ~0.45 GiB plus the existing llama/TTS. `nvidia-smi` is checked before
      and after: llama must stay active and its VRAM unchanged.
- [ ] A public test phrase WAV (mono 16-bit 16 kHz, no household recordings)
      is available on the host, e.g. `/tmp/asr-test-16k.wav`. Set
      `ASR_TEST_WAV` and `ASR_TEST_TEXT` for the cutover preflight.

## 1. Install prerequisites (idempotent, no qsg changes)

```sh
cd /path/to/orbita-asr-cutover/deploy/asr

# Model: istupakov/gigaam-v4-onnx @ a1aca9f..., MIT. Weights stay out of git.
sudo ./install-model.sh
sudo ./install-model.sh --check

# TEN VAD: TEN-framework/ten-vad @ 8e96899 (v1.0-ONNX), Apache-2.0 + Agora.
# Installs libten_vad.so, ten_vad.h and the licence files.
sudo ./install-ten-vad.sh
sudo ./install-ten-vad.sh --check
```

Build and install the binary separately from the final port commit:

```sh
cargo build -p orbita-asr --release
sudo install -m 0755 target/release/orbita-asr /usr/local/bin/orbita-asr
sudo install -d /opt/orbita/asr
```

## 2. L3 preflight on a spare port (qsg untouched)

The cutover script performs this automatically on `:8016` while qsg still owns
`:8006`. To run it manually:

```sh
sudo env PORT=8016 \
  ENGINE=gigaam VAD=ten VAD_THRESHOLD=0.3 \
  VAD_ENERGY_GATE_RATIO=0.3 VAD_ENERGY_GATE_MAX_RMS=900 \
  INPUT_GAIN=30 GIGAAM_MODEL=v4_e2e_rnnt GIGAAM_QUANTIZATION=int8 \
  GIGAAM_DEVICE=cpu ASR_THREADS=3 \
  GIGAAM_MODEL_DIR=/opt/orbita/models/gigaam-v4-onnx \
  TEN_VAD_LIB=/opt/orbita/lib/libten_vad.so \
  /usr/local/bin/orbita-asr

curl -fsS http://127.0.0.1:8016/health
# expect: {"status":"ok","service":"asr",...,"vad":"ten"}

python3 verify-ws.py --url ws://127.0.0.1:8016/ \
  --wav /tmp/asr-test-16k.wav --expect "Алиса"

# Stop the test instance before touching :8006.
```

Acceptance on the L3 replay set (45 public Golos phrases, same harness as the
Stage 2 measurements):

- [ ] final/no_final is at least as good as qsg's baseline 38/7.
- [ ] WER on the common finalized subset is ≤ qsg's 14.36% (target ≤ 10%).
- [ ] Every final for a short phrase has `reason=eou_silence`; no final is
      triggered only by `max_utterance` where qsg finalized normally.
- [ ] Pauses of 0.5 s and 0.7 s after «Алиса» keep the full question. The
      0.9 s case is a known EOU trade-off; the unit uses
      `VAD_MIN_SILENCE_DURATION=0.6` to match the live qsg unit (the qsg patch
      default is 0.8, docs historically say 800 ms). Record the real value.
- [ ] No premature final such as «С.» at `VAD_MIN_SPEECH_DURATION=1.5`.
- [ ] p95 final latency is within 0.2 s of qsg on the same phrases.

## 3. Cutover

```sh
cd /path/to/orbita-asr-cutover/deploy/asr
export ASR_TEST_WAV=/tmp/asr-test-16k.wav
export ASR_TEST_TEXT="Алиса"
sudo -E ./cutover.sh
```

The script:

1. verifies model and TEN VAD hashes;
2. starts the binary on `:8016` with the exact unit environment, checks
   `/health` (`vad=ten`) and the WS contract, then stops the test instance;
3. backs up `systemctl cat qsg-asr`, unit files, drop-ins and
   `EnvironmentFile=` targets under `/root/backup-qsg-before-orbita-asr-*`;
4. stops qsg, installs `orbita-asr.service` + `10-ten-vad.conf`, starts it;
5. checks `/health` and WS on `:8006`; on failure it calls `rollback.sh`;
6. disables qsg (`stop` + `disable`), keeping its unit files for rollback.

If the preflight says `VAD=ten is not implemented`, the TEN VAD/energy-gate
commit is not in the binary. Stop; do not force the cutover.

## 4. L4 live checks after cutover

Watch the service and the station:

```sh
journalctl -u orbita-asr -f
journalctl -u orbita-asr -n 100 --no-pager
systemctl status orbita-asr --no-pager
curl -fsS http://127.0.0.1:8006/health
ss -ltnp | grep ':8006'
systemctl is-active llama qsg-asr orbita-asr orbita-tts-piper
free -m
nvidia-smi
```

Expected log lines: `gigaam ready` with `model=v4_e2e_rnnt`,
`quantization=Int8`, `providers=["CPUExecutionProvider"]`, `vad=ten`; no
`libten_vad` load error; no restarts. Remember to confirm qsg is inactive.

Voice checks on the live station (owner present):

- [ ] «Алиса, ты кто?» — final text is complete, `reason=eou_silence`, answer
      starts normally. Compare first-audio and final latency with the qsg
      baseline (L3: final 2.59 s; live L4 first audio 1.5 s on a warm stack).
- [ ] A long ~9 s phrase — final arrives about 1 s after the last speech with
      the full text, not at `max_utterance`.
- [ ] «Алиса, … пауза 0.5 s … вопрос» — the whole question is recognized.
- [ ] «Алиса, включи свет в гостиной» — ASR final is correct and the adapter
      `home_intent` path still answers in tens of milliseconds.
- [ ] Two consecutive turns work; the second turn does not wait for a
      background llama job.
- [ ] TTS `:9172` still synthesizes; llama `:8090` has no new restarts and its
      VRAM is unchanged.
- [ ] `systemctl show orbita-asr -p NRestarts` is 0 after the checks.

## 5. What to look for in the logs

```sh
journalctl -u orbita-asr -n 200 --no-pager | grep -Ei \
  'gigaam|ten_vad|vad|energy|error|warn|panic|restart'
```

- `TEN_VAD_LIB` load failure, `VAD=ten is not implemented`, wrong model file
  or hash → service should not have started; roll back.
- `reason=max_utterance` where qsg emitted `eou_silence` → EOU regression.
- Repeated `ASR websocket receive failed` or empty final transcripts → WS or
  gain/VAD regression.
- `NRestarts` > 0, OOM, or llama/TTS latency growth → resource regression.
- The energy gate debug output (if the port adds one) should show kept/dropped
  segments, not a constant drop of all speech.

## 6. Rollback criteria

Roll back immediately if any of these holds:

- [ ] `/health` or the WS check fails after cutover, or the service restarts
      more than once in 5 minutes.
- [ ] L4 phrase tests produce missing/truncated finals, no final, or false
      early finals where qsg worked.
- [ ] Final rate on the replay set drops by more than 10% relative to qsg, or
      WER rises by more than 2 percentage points.
- [ ] EOU p95 is more than 1.5x qsg, or `max_utterance` replaces normal EOU.
- [ ] llama or TTS latency/VRAM/RAM regresses enough to threaten the voice
      turn; any OOM on CT106.
- [ ] The owner asks to stop.

```sh
cd /path/to/orbita-asr-cutover/deploy/asr
sudo ./rollback.sh
# or: sudo ./rollback.sh --backup /root/backup-qsg-before-orbita-asr-YYYYmmdd-HHMMSS
```

Rollback stops/disables `orbita-asr`, restores the qsg unit/drop-ins/config
from the backup, enables and restarts qsg, and waits for `:8006`. It verifies
the port and tries the WS handshake; `/health` is optional for qsg. The Rust
binary, model, TEN VAD library and backup are kept.

Emergency Rust-only fallback (only if qsg cannot start): enable
`systemd/orbita-asr.service.d/90-energy-fallback.conf.disabled` as
`90-energy-fallback.conf`, `daemon-reload`, restart `orbita-asr`. This uses
energy VAD at `VAD_THRESHOLD=0.0002`, which is **not** station-calibrated.

## 7. After a successful L4

- [ ] Keep the backup directory and the qsg unit files for at least 7 days.
- [ ] Record in `docs/state.md`: final TEN VAD commit, model/TEN hashes,
      service RSS, final/EOU/WER numbers, first-audio latency, and the exact
      verification level (L4 only after the owner's live checks).
- [ ] Update `docs/spec.md` D-31 from "candidate" to the measured target.
- [ ] Do not delete the Python qsg environment until the rollback window is
      closed by the owner.
