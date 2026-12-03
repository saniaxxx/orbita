# orbita-tts-piper

Rust-порт голоса Alisa: Piper VITS + Silero stress + espeak-ng. Отдельный
крейт/бинарник; не входит в workspace `orbita` и не линкуется в MIT-крейты,
потому что espeak-ng распространяется под GPL-3.

Проверено на стенде: текст после нормализации и фонемы совпадают с Python
символ-в-символ (73/73); VITS при `noise=0` даёт побитово тот же PCM, что
`piper-tts`. HTTP отдаёт только Ogg Opus (как ждёт quasar/станция).

## Две сборки

CPU (стендовый вариант, без CUDA, ORT CPU):

```bash
crates/orbita-tts-piper/scripts/fetch-vendor.sh
cd crates/orbita-tts-piper
cargo build --release
# -> target/release/orbita-tts-piper
```

CUDA (опционально; VITS на CUDA, Silero остаётся на CPU):

```bash
cargo build --release --features cuda
# -> target/release/orbita-tts-piper (load-dynamic)
```

CUDA-сборке нужен ONNX Runtime GPU **1.23.2** (CUDA 12), загружаемый через
`ORT_DYLIB_PATH`; `scripts/fetch-ort-gpu.sh` кладёт его в
`/opt/alisa-rs/ort-gpu`, `scripts/fetch-cuda-libs.sh` — CUDA/cuDNN в
`/opt/alisa-rs/cuda-libs` (чтобы не зависеть от `/opt/tts`). Без CUDA-libs
`run-cuda.sh` сам переключается на CPU-бинарник.

## Данные

Модели и словари — вне git. На стенде: `/opt/alisa-rs/mvp/data` и
`/opt/alisa-rs/mvp/espeak-ng-data`; checksums — `data/CHECKSUMS`.
Путь задаётся `PIPER_DATA_DIR` (по умолчанию `/opt/alisa-rs/mvp/data`),
данные espeak — `PIPER_ESPEAKNG_DATA_DIRECTORY`. Модель голоса ищется явно:
`--model /opt/alisa-rs/mvp/data/ru_RU-alisa-medium.onnx --config ...json`.

## HTTP

Только Ogg Opus, как у станции:

```bash
PIPER_ESPEAKNG_DATA_DIRECTORY=/opt/alisa-rs/mvp \
  ./target/release/orbita-tts-piper \
  --http-host 0.0.0.0 --http-port 9172 \
  --silero-dir /opt/alisa-rs/mvp/data \
  --model /opt/alisa-rs/mvp/data/ru_RU-alisa-medium.onnx \
  --config /opt/alisa-rs/mvp/data/ru_RU-alisa-medium.onnx.json \
  --execution-provider cpu
```

`POST /v1/audio/speech` (`input`/`text`, `response_format=opus|ogg`, `speed` —
как в OpenAI: `2.0` быстрее, `0.5` медленнее) → `Content-Type: audio/opus`,
Ogg Opus 48 кГц mono. WAV/PCM через API запрещены (400); локальный WAV —
только CLI `--out`. Текст ограничен 2000 символами, тело — 1 МБ.
`GET /health` — провайдер, версия, uptime, счётчики; `GET /metrics` —
Prometheus-метрики. Готовый Opus кэшируется (LRU, до 32 МБ), повтор фразы
не запускает синтез/ffmpeg.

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
`0.0.0.0:9172`. На стенде включён **CPU**: разница в задержке мала, CUDA
опционален и занимает ~500 MiB VRAM. Юниты с `ProtectSystem=strict`,
`PrivateTmp`, `MemoryMax=2G`, `StartLimitBurst=5` и health-check в
`ExecStartPost`. Скрипты запуска: `deploy/run-cuda.sh`, `deploy/run-cpu.sh`.

Переключение на CUDA:

```bash
systemctl disable --now alisa-rs-cpu.service
systemctl enable --now alisa-rs.service
```

Обратно — те же команды с `alisa-rs.service` / `alisa-rs-cpu.service`.

## Что реализовано сверх базового порта

- ёфикация: `yo.txt` (58k), `user.txt` (имена/ударения), контекстные правила
  `все`/`всё`;
- латиница: бренды/исключения + CMU-словарь (приближение `eng_to_ipa`);
- числа: `num2words` 0–99 999, даты, годы, века, проценты, дроби, единицы;
- пофразовый синтез с буфером 25 символов и паузой 0.15 с;
- Opus-кэш, метрики, `speed`, лимиты запроса, privacy (фоновые логи фонем
  только при `PIPER_DEBUG=1`);
- ORT: intra=2/inter=1/spin off; CUDA arena 512 МБ, `SameAsRequested`;
- fallback CUDA→CPU при создании сессии и при ошибке warm-up.

## Замеры на CT106 (P4, CUDA 12.6 / ORT GPU 1.23.2)

| | CPU | CUDA |
|---|---|---|
| cold Opus, ~4 с аудио | 0.33–0.45 с | 0.39–0.46 с |
| warm Opus | 0.24–0.33 с | 0.39 с |
| cache hit (Opus) | ~0.001–0.08 с | ~0.08 с |
| RSS | ~480 MiB | ~870 MiB |

## Что ещё не портировано

- полный набор правил `VseYoficator` (сейчас основные контексты `все/всё`);
- точный `eng_to_ipa` для OOV-латиницы (сейчас CMU + буквенные правила);
- полные правила `RussianNormalizer` (инициалы, диапазоны веков);
- пофразовый VITS внутри буфера и streaming-ответ.

## Лицензия

Крейт — GPL-3.0-or-later, потому что статически линкует espeak-ng (GPL-3).
`piper-rs` — MIT, silero-stress — MIT, данные mitrokun — см. `NOTICE`.
