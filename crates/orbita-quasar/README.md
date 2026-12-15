# orbita-quasar

Rust port of the station-facing part of TypeScript `quasar-server`:

- management API (`:31121`) and station storage (SQLite);
- the small `quasar.yandex.net` / OAuth / glagol / metrics routers;
- AAPI over WebSocket at `/uniproxy.alice.yandex.net/uni.ws`:
  - text turns (`TextInput` → `/process` → TTS);
  - voice turns (`VoiceInput` → GigaAM WS → `/process` → TTS);
  - `SynchronizeStateRequest`, `LogSpotter`, `RequestStat`, stream cancel and
    close;
- boot endpoints `get_sync_info` and `glagol/device_list`, including the
  station's glagol certificate/private key;
- live connections registered in `ConnectionRegistry`, so the management API
  push endpoints (`/devices/:duid/push`, `/push/text`, `/push/raw`) work.

The crate is an offline-verified port, not a production cutover. Tests use
fake STT, processor and TTS services and recorded AAPI fixtures; a real
station has not been pointed at it (verification level L2 unless a separate
shadow run says otherwise). The boot HTTP surface (`get_sync_info`,
`glagol/device_list`, `register` and the other small routers) was diffed
against a TS capture with 0 errors and 0 warnings.

## Voice protocol

1. The station sends `AAPI || TClientMessage` with a `VoiceInput` event. Its
   event header carries the input `stream_id`; its request header carries
   `request_id`, `dialog_id` and `sequence_number`.
2. Audio arrives as binary frames: `stream_id: u32 big endian || Ogg page`.
   Pages 0 and 1 (`OpusHead`, `OpusTags`) are skipped; each segment of later
   pages is decoded with libopus to PCM16 mono 16 kHz.
3. The quasar opens one GigaAM WebSocket per utterance, sends
   `{"sample_rate":16000}` and then PCM16 little-endian binary frames.
   Partial transcripts become `AsrResult(endOfUtt=false)`; the final
   transcript becomes `AsrResult(endOfUtt=true)`.
4. The final text goes to `PROCESSOR_BASIC_URL` over WebSocket: `prepare`
   with `smart_speaker_*` functions, then `process`. Streamed
   `partialResponse` fragments are joined into one answer.
5. One `AliceResponse` carries the full text, `shouldListen` and directives.
   Streamed answer parts are synthesized as separate TTS streams (same order
   as the adapter sent them), but **only the last stream gets
   `StreamControl.Close`**: the station stops at the first close (D-19/D-25).
6. `StreamControl.Close` on the input stream with reason `CANCEL` aborts the
   turn; any other reason stops accepting audio and lets STT flush. Without a
   final transcript the last partial is used after `STT_FINAL_TIMEOUT_MS`.

`prepare` advertises the same 18 `smart_speaker_*` functions as
`src/routers/alice/base-provider.ts` (alarms, timers, player pause/rewind,
bluetooth, three volume actions, IoT sound). Volume and timer calls are fully
converted, so the adapter's deterministic intent path works. Music
play/next/previous are advertised for parity but only logged: the Rust port
has no music queue.

## Boot sync and push

- `GET /quasar.yandex.net/get_sync_info?device_id=…&platform=…` creates the
  station row if the database is clean and returns the TS-shaped
  `{alice_pro_subscription, config {account_config, device_config,
  system_config}, glagol {security {server_certificate, server_private_key}},
  status, subscription, tags}`.
- `GET /quasar.yandex.net/glagol/device_list` returns the same device config
  and security material per station.
- Glagol security is generated per station on first use (self-signed ECDSA
  certificate and key) and stored as JSON in `stations.glagol_security`.
  Rows created by the older Rust code with a UUID placeholder are migrated
  lazily.
- Config defaults are embedded from the TypeScript server
  (`src/fixtures/default_*.json`). `get_sync_info` reflects name, locale,
  DND, LED, standby, location and the common account fields after a
  management `PATCH /devices/:duid`; the rest of `system_config` stays at the
  TS defaults.
- Push: `/devices/:duid/push/text` sends a Push with a TTS semantic frame
  (same as TS `pushTts`); `/push` converts `{name, arguments}` calls;
  `/push/raw` accepts a JSON AAPI directive with `Name`/`Type`/`Payload`.

## Environment

| Variable | Default | Meaning |
|---|---|---|
| `HOST` | `0.0.0.0` | bind address |
| `PORT` | `31120` | AAPI/quasar HTTP port |
| `API_PORT` | `31121` | management API port |
| `SQLITE_PATH` | `/var/lib/quasar-server/database.sqlite` | station storage |
| `ALLOW_UPDATES` | `false` | update stubs |
| `UPDATES_CONFIG_PATH` | `updates-config.yml` | update config path |
| `PROCESSOR_BASIC_URL` | `http://192.168.250.105:8081` | processor `/process` base (`http` is rewritten to `ws`) |
| `PROCESSOR_TIMEOUT_MS` | `25000` | connect + turn timeout |
| `STT_GIGAAM_URL` | `ws://192.168.250.105:8006` | GigaAM streaming ASR |
| `STT_CONNECT_TIMEOUT_MS` | `5000` | ASR connect timeout |
| `STT_FINAL_TIMEOUT_MS` | `3000` | grace period for the final transcript after input closes |
| `TTS_OPENAI_BASE_URL` | `http://192.168.250.105:9172` | OpenAI-compatible TTS base |
| `TTS_OPENAI_API_KEY` | empty | bearer token for TTS |
| `TTS_OPENAI_MODEL` | empty | TTS model name |
| `TTS_OPENAI_SPEED` | `1.0` | TTS speed |
| `TTS_OPENAI_VOICE` | `IVONA 2 Tatyana OEM` | TTS voice |
| `TTS_TIMEOUT_MS` | `30000` | HTTP synthesis timeout |
| `AUDIO_METADATA_URLS` | empty | reserved |
| `FUNCTION_STATE_SERVER_PORT` | `31114` | reserved |
| `GLAGOL_JWT_KEY` | random per start | glagol token signing key |

Production wiring used by TS quasar:

```sh
PROCESSOR_BASIC_URL=http://192.168.250.105:8081
STT_GIGAAM_URL=ws://192.168.250.105:8006
TTS_OPENAI_BASE_URL=http://192.168.250.105:9172
```

## Build notes

`audiopus` links libopus. On macOS the bundled libopus is built statically.
On Linux the build first tries `pkg-config opus`; if there is no usable
libopus it falls back to the bundled source through CMake. The build host
therefore needs `pkg-config` + `libopus-dev`, or `cmake` and a C compiler.

```sh
cargo build -p orbita-quasar
cargo fmt --all --check
cargo clippy -p orbita-quasar --all-targets -- -D warnings
cargo test -p orbita-quasar
cargo test -p orbita-quasar --test quasar_parity_fixtures
```

`tests/fixtures/quasar-parity/` contains recorded client frames from the
parity harness (text, voice, acks and stream close). They are decoded without
sockets; `tests/voice_turn.rs` adds the fake-service end-to-end turns.

## What is not ported

These are deliberate gaps, not parity claims:

- music playback (`player_play`, `player_next_track`,
  `player_previous_track`) and the music queue; `player_pause` only sends
  `clear_queue`, and `player_rewind` is a client action without a queue;
- TV, radio, OTA/updates, `quasar/directives` push beyond TTS;
- raw (`PayloadRaw`) input semantic frames (music/TV typed callbacks),
  chiron/DivKit cards, speaker biometry, `audioMetadata`/speaker labels,
  alarms and timers parsed from the device state (only directive creation is
  ported);
- `get_sync_info` config mapping covers the common device/account fields and
  keeps `system_config` at the TS defaults; a management patch of an exotic
  system field is stored but not reflected in the response;
- alarm directives use UTC because the storage timezone is not wired into the
  directive context yet (timers do not need it);
- `/devices/:duid/push/raw` accepts `Payload` objects; binary `PayloadRaw` in
  JSON (base64) is not decoded;
- processor session reuse / `continue_session_stage1/2` streaming. The port
  waits for the finished response and sends one `AliceResponse`; a continue
  callback for an unknown session is ignored.

Directives implemented from `base-provider.ts`: volume
(`sound_louder`, `sound_quiter`, `sound_set_level`), alarms, timers,
bluetooth, IoT power sounds, player pause/rewind. Every response also gets
`tts_play_placeholder`. Unknown or invalid directive calls are logged and
skipped without breaking the turn. Lights/home are not station directives in
the TS quasar either: the adapter answers them with text; any AAPI directive
it emits is `smart_speaker_*` and goes through the same conversion.

## Shadow-port check

Do not switch `:31120/:31121` and do not restart the production TS quasar.
Run the Rust binary on spare ports and drive it with the simulator:

```sh
# On the build host
cargo build -p orbita-quasar
HOST=127.0.0.1 PORT=31122 API_PORT=31123 \
  SQLITE_PATH=/tmp/quasar-rust.sqlite \
  PROCESSOR_BASIC_URL=http://<adapter>:8081 \
  STT_GIGAAM_URL=ws://<asr>:8006 \
  TTS_OPENAI_BASE_URL=http://<tts>:9172 \
  ./target/debug/orbita-quasar

# Text turn
orbita-station-sim --url ws://127.0.0.1:31122/uniproxy.alice.yandex.net/uni.ws \
  --text "привет"

# Voice turn (the simulator wraps an Ogg/Opus file into station frames)
orbita-station-sim --url ws://127.0.0.1:31122/uniproxy.alice.yandex.net/uni.ws \
  --audio /tmp/phrase.ogg --duid <station-duid> --platform yandexmicro
```

`deploy/verify/run-directives.sh` accepts `QUASAR_WS`, so it can also target
the shadow port after the simulator is in place.

Risk: `/process` is a live processor. In shadow, text and voice turns can
execute real volume/timer/home behaviour. Use phrases that are read-only
("привет", "ты кто"), a fake processor, or the adapter's `dry_run` path
(not sent by this port yet).
