# orbita-tts-piper

Rust-порт голоса Alisa: Piper VITS + Silero stress + espeak-ng. Отдельный
крейт/бинарник; не входит в workspace `orbita` и не линкуется в MIT-крейты,
потому что espeak-ng распространяется под GPL-3.

Проверено на стенде: текст после нормализации и фонемы совпадают с Python
символ-в-символ (73/73); VITS при `noise=0` даёт побитово тот же PCM, что
`piper-tts`. HTTP отдаёт только Ogg Opus (как ждёт quasar/станция).

## Две сборки

CPU (по умолчанию, без CUDA, ORT CPU):

```bash
crates/orbita-tts-piper/scripts/fetch-vendor.sh
cd crates/orbita-tts-piper
cargo build --release
# -> target/release/orbita-tts-piper
```

CUDA (VITS на CUDA, Silero остаётся на CPU):

```bash
cargo build --release --features cuda
# -> target/release/orbita-tts-piper (load-dynamic)
```

CUDA-сборке нужен ONNX Runtime GPU **1.23.2** (CUDA 12), загружаемый через
`ORT_DYLIB_PATH`; `scripts/fetch-ort-gpu.sh` кладёт его в
`/opt/alisa-rs/ort-gpu`. Без `ORT_DYLIB_PATH` CUDA-бинарник не стартует;
`--execution-provider cuda` при недоступном CUDA откатывается на CPU, но
только если сам ORT загрузился.

## Данные

Модели и словари — вне git. На стенде: `/opt/alisa-rs/mvp/data` и
`/opt/alisa-rs/mvp/espeak-ng-data`; checksums — `data/CHECKSUMS`.
Путь задаётся `PIPER_DATA_DIR` (по умолчанию `/opt/alisa-rs/mvp/data`),
данные espeak — `PIPER_ESPEAKNG_DATA_DIRECTORY`.

## HTTP

Только Ogg Opus, как у станции:

```bash
PIPER_ESPEAKNG_DATA_DIRECTORY=/opt/alisa-rs/mvp \
  ./target/release/orbita-tts-piper \
  --http-host 0.0.0.0 --http-port 9172 \
  --silero-dir /opt/alisa-rs/mvp/data \
  --execution-provider cuda
```

`POST /v1/audio/speech` (`input`/`text`, `response_format=opus|ogg`, `speed`)
→ `Content-Type: audio/opus`, Ogg Opus 48 кГц mono. WAV/PCM через API
запрещены (400); локальный WAV — только CLI `--out`. `GET /health` показывает
`provider` (`CUDAExecutionProvider`/`CPUExecutionProvider`).

## CLI

```bash
PIPER_ESPEAKNG_DATA_DIRECTORY=/opt/alisa-rs/mvp \
  ./target/release/orbita-tts-piper \
  --silero-dir /opt/alisa-rs/mvp/data \
  --text "Купи билеты на 3 января 2027 года и включи Spotify." \
  --out /tmp/out.wav
```

## systemd

`deploy/` содержит два юнита: `alisa-rs.service` (CUDA) и
`alisa-rs-cpu.service` (CPU). Одновременно включён только один — оба слушают
`0.0.0.0:9172`. На стенде включён **CPU**: разница в задержке мала, а CUDA
занимает ~500 MiB VRAM и требует отдельный ORT GPU. Скрипты запуска:
`deploy/run-cuda.sh`, `deploy/run-cpu.sh`.

Переключение на CPU:

```bash
systemctl disable --now alisa-rs.service
systemctl enable --now alisa-rs-cpu.service
```

Обратно — те же команды с `alisa-rs-cpu.service` / `alisa-rs.service`.

## Замеры на CT106 (P4, CUDA 12.6 / ORT GPU 1.23.2)

| | CPU | CUDA |
|---|---|---|
| cold Opus, 3.4 с аудио | 0.348 с, RTF 0.102 | 0.308 с, RTF 0.090 |
| warm Opus | 0.317 с, RTF 0.096 | 0.240 с, RTF 0.073 |
| RSS | 356 MiB | 862 MiB |

## Что ещё не портировано

- `yo.txt` (58k) и `VseYoficator` — ёфикация вне омографов;
- `user.txt` — пользовательские ударения;
- полный `eng_to_ipa` для незнакомой латиницы;
- полные правила `RussianNormalizer` (инициалы, диапазоны веков);
- пофразовый VITS и буферизация как в Wyoming-хендлере.

## Лицензия

Крейт — GPL-3.0-or-later, потому что статически линкует espeak-ng (GPL-3).
`piper-rs` — MIT, silero-stress — MIT, данные mitrokun — см. `NOTICE`.
