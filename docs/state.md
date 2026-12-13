# orbita — состояние на 08.12.2026

Целевая архитектура — `docs/spec.md`, план — `docs/plan.md`.

## 1. Стенд

PVE `192.168.250.10` (PVE 9.1.2, i3-7350K, 15 GiB), Tesla P4 8 ГБ на хосте.

| CT | Имя | IP | Роль |
|---|---|---|---|
| 111 | `orbita-rust` | `.105` | quasar :31120/:31121, ASR :8006, TTS :9172, adapter :8081, home-MCP :8897, TV :8898, search :8899, DDG :8888 |
| 112 | `orbita-strata` | `.108` | Strata host :8091 (`strata-host.service`), Inkling-2-Mini SQ-10, `orbita-voice-agent` :8083, P4 |
| 103 | `nginxproxymanager` | `.149` | TLS/SNI и reverse proxy доменов станции |

Станция — `.112`; Wiren Board — `.110`; TCL — `.109`; Sber — `.111`.
Старые контейнеры LLM и gateway удалены 08.12.2026 вместе с Qwen-моделью;
прежний bridge-крейт удалён из workspace.

## 2. Голосовой путь

```text
станция .112 → NPM .149 → Rust-quasar .105:31120
  → orbita-station-adapter .105:8081
  → orbita-voice-agent .108:8083
  → Strata host .108:8091 (Inkling-2-Mini SQ-10, P4)
  → Rust TTS .105:9172 (Ogg Opus 48 кГц) → станция
```

- ASR: Rust `orbita-asr`, GigaAM-v4 e2e int8 + TEN VAD, CPU/ORT, `:8006`.
- TTS: Rust `alisa-rs-cpu`, Piper/ONNX CPU, голос `ru_RU-alisa-medium`,
  `:9172`, только Ogg Opus 48 кГц.
- Strata: SQ-10 (9,8 ГБ), 1 слот, контекст 2k, KV fp8, RAM-эксперты
  (`--ram-experts-gb 5.5`, без SSD), conversation cache выключен.
  Замер: decode 7,5 tok/s, TTFT 1,1 с холодный / 0,14 с тёплый.
- Voice agent: системный промпт ~190 токенов (стиль, дети, запрет выдуманных
  действий), `AGENT_RAW_TEXT=1`, NDJSON `/turn`; `delta`-строки идут по мере
  генерации. История — до 4 пар на сессию, сброс после 5 минут простоя
  (`AGENT_HISTORY_TURNS`, `AGENT_HISTORY_IDLE_SECS`).
- Кеш Strata переиспользует KV только как точное продолжение прошлого промта
  (промт + ответ + новая фраза): второй ход `cache_n=271`, `prompt_ms=355`;
  первый ход после рестарта холодный (~2 с на промт). Прогрев «system+ping»
  не помогает — это ветка, а не продолжение.
- `STREAM_REPLIES=true`: адаптер режет ответ по любому знаку препинания,
  как только в части набралось `STREAM_MIN_CHARS` (25, env); quasar
  синтезирует части в **один** TTS-поток и шлёт **один** `AliceResponse`
  (ранний, `shouldListen=false`). Второй финальный ответ оставлял станцию
  в режиме прослушивания до кнопки «стоп» — поэтому не отправляется.
  Замер: первый кусок 2,57 с (было 7,1 с при резке по точке).
- Strata host — systemd `strata-host.service`; после рестарта поднимается за
  ~35 с. API не закрывается: слушает LAN и доступен через NPM.
- Расписание питания: доступен **07:00–22:00 Europe/Moscow**, вне окна
  остановлен (P4 → P8). Таймеры `strata-host-on/off.timer`,
  `strata-host-boot.service` поднимает модель при загрузке только внутри
  окна; сам `strata-host.service` с автозапуска снят. Юниты —
  `deploy/systemd/strata-schedule/`.

## 3. Маршрутизация адаптера

Фразу разбирает multi-head модель (§4a), затем executor по domain:

1. громкость станции;
2. таймеры/напоминания — `NativeScheduler`;
3. свет — home-MCP;
4. шторы — home-MCP (`position`/`stop`);
5. телевизор — TV MCP;
6. погода/курс/новости/пробки/расписание/цены — search MCP;
7. NAS;
8. model `none`/низкая уверенность/нет executor — voice agent.

Свет, шторы, ТВ, поиск и NAS не попадают в LLM только из-за формулировки.
Fast paths не печатают техническое состояние в речь; подробности — в journal.

Планировщик — `NativeScheduler`: `/var/lib/orbita/commitments.json`,
Tokio-таймеры, восстановление после рестарта, доставка через quasar push или
Telegram (`TELEGRAM_BOT_TOKEN`). Доставка at-most-once.

«Что не так дома?» — read-only диагностика home-MCP: недоступные/ошибочные
устройства и включённый свет; команд не отправляет.

## 4. Дом, ТВ, NAS

- **Свет:** `orbita-station-adapter::home` → `orbita-home-mcp`; комнаты из
  `home_devices`, одна лампа на комнату; неоднозначное уходит в ядро.
- **Шторы Dooya:** `orbita-intents::curtain` → home-MCP (MQTT Wiren Board):
  `dooya_0x0101` спальня, `0x0201` детская, `0x0301` кабинет,
  `0x0401`/`0x0402` зал; `position`/`stop`, `ack=false`; группы «все»,
  «в зале», комната, левая/правая; «на N %», «стоп».
- **ТВ:** TCL Remote v2 (POWER игнорируется → SLEEP/WAKEUP), Sber ADB.
  `power`/`volume` возвращают `{ok,message}`; успех только при `ok=true`.
  Недоступный телевизор укладывается в бюджет хода: connect/TLS/handshake —
  300/500/800 мс, WoL-повторы — секунды, а MCP-клиент не повторяет вызов
  после таймаута (повторный `power` уводил ход за 25 с процессорного
  таймаута quasar — журнал 12.12).
- **NAS:** TCP-статус Proxmox `:8006`, WoL, подтверждаемый SSH-poweroff
  (TTL 30 с, `session_key`).

## 4a. Intent-модель

- `orbita-intent-model`: rubert-tiny2, три головы (intent/domain/BIO slots),
  ONNX int8 28 МБ; Rust inference через `ort` + `tokenizers`.
- Данные: OHF-Voice/intents `sentences/ru` (CC BY 4.0), home/TV configs,
  devices.generated.json, синтетика; ~24,8k train. Метрики test:
  intent 99,81%, slots 99,81%, domain 99,72%.
- Model-only: уверенный intent → deterministic executor, иначе voice agent.
  Журнал `/var/lib/orbita/intent-misses.jsonl`: `model_none`,
  `low_confidence`, `no_canonical`, `no_executor`, `core_fallback`.
- Нормализация входа: lower-case, `ё→е`, ASR-омофон «нас»→`nas` в NAS-контексте;
  domain при `none` берётся из префикса intent.
- Таймер: каноническая фраза проверяется парсером, иначе берётся исходная;
  «1 минуту»/«2 минуты» произносятся словами.

## 5. Поиск

- `orbita-ddg-search` — DuckDuckGo HTML, SearXNG-совместимый JSON `:8888`,
  кэш 300 с, rate limit 20/мин.
- `orbita-mcp-search` — MCP `search` на `:8899`.
- Сниппет выбирается по цифрам/температуре/курсу, навигационный мусор
  штрафуется; для погоды запрос дополняется «сегодня», озвучивается
  предложение с `°`/«градус», иначе «не нашла прогноз, уточните город».

## 6. Агент и модель

- `orbita-voice-agent`: Rust, OpenAI-совместимый backend, короткий промпт,
  `measure` и `serve` (стриминговый NDJSON `/turn`, `/health`).
- `enable_thinking=false` через `chat_template_kwargs`; без этого Qwen тратил
  весь `max_tokens` на reasoning.
- `AGENT_RAW_TEXT=1` убирает служебную инструкцию/время адаптера из вопроса.
- Strata host UI: `http://192.168.250.108:8091/`; API `/v1`; ключа нет,
  доступен всей LAN. Через NPM (`192.168.250.149`) — `https://strata.home.lan`
  (proxy host 100, wildcard `*.home.lan`, SSE без буферизации); имя разрешено
  в Strata через `STRATA_ALLOWED_HOSTS=strata.home.lan`.

## 7. Репозиторий

- Один worktree `main`; Rust-only enforced by `xtask policy`; CI —
  `.github/workflows/ci.yml`.
- Все legacy-крейты, старые LLM/gateway-контейнеры и их артефакты удалены.
- Ветка `feat/yandex-search` сохранена; DDG в `main`.

## 8. Ограничения

- Strata SQ-10 на P4: 7,5 tok/s decode, 2k контекст; для длинных ответов
  медленно, голос — только короткие реплики.
- Voice agent не хранит историю; каждый запрос — системный промпт + фраза.
- Telegram/mobile/web и Wyoming не подключены.

## 9. Проверки и откат

```sh
cargo run -p xtask -- policy
cargo run -p xtask -- gates
```

Сборки и тесты — только на локальной машине (Mac,
`CARGO_TARGET_DIR=/tmp/orbita-target`). На сервере не собираем: CT111 —
6 ГБ без swap, слабый и греющийся CPU. Linux-бинарники — кросс-сборка
`cargo zigbuild --release --target x86_64-unknown-linux-gnu`; контейнеры —
только запуск сервисов и деплой.

```sh
scripts/build-linux.sh              # quasar, adapter, voice agent -> dist/linux
scripts/deploy.sh quasar|adapter|agent|all
```

Быстро:

```sh
ssh root@192.168.250.10 'pct exec 111 -- curl -sS http://127.0.0.1:8081/health'
ssh root@192.168.250.10 'pct exec 112 -- curl -sS http://127.0.0.1:8083/health'
ssh root@192.168.250.10 'pct exec 112 -- curl -sS http://127.0.0.1:8091/v1/models'
```

Откат голосового ядра: вернуть `deploy/systemd/orbita-station-adapter.service.d/60-agent.conf`
на прежний URL и `STREAM_REPLIES=false`, перезапустить адаптер. Strata/agent
останавливаются через `systemctl stop orbita-voice-agent` и
`systemctl stop strata-host`; модель и профиль — `deploy/strata/sq-10-2k.json`.
