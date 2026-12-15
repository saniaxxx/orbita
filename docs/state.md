# orbita — состояние на 14.12.2026

Целевая архитектура — `docs/spec.md`, план — `docs/plan.md`.

## 1. Стенд

PVE `192.168.250.10` (PVE 9.1.2, i3-7350K, 15 GiB), Tesla P4 8 ГБ на хосте.

| CT | Имя | IP | Роль |
|---|---|---|---|
| 111 | `orbita-rust` | `.105` | quasar :31120/:31121, ASR :8006, TTS :9172, adapter :8081, home-MCP :8897, TV :8898, search :8899, DDG :8888 |
| 113 | `orbita-llm` | `.114` | llama.cpp :8091 (`llama-server.service`), Nemotron-3.5-Bolt-E4B-Heretic UD-Q8_K_XL, `orbita-voice-agent` :8083, P4 |
| 103 | `nginxproxymanager` | `.149` | TLS/SNI и reverse proxy доменов станции |

Станция — `.112`; Wiren Board — `.110`; TCL — `.109`; Sber — `.111`.
Старые контейнеры LLM и gateway удалены 08.12.2026 вместе с Qwen-моделью;
прежний bridge-крейт удалён из workspace. Strata и её CT112 удалены
владельцем; ядро — llama.cpp в CT113.

## 2. Голосовой путь

```text
станция .112 → NPM .149 → Rust-quasar .105:31120
  → orbita-station-adapter .105:8081
  → orbita-voice-agent .114:8083
  → llama.cpp .114:8091 (Nemotron UD-Q8_K_XL, P4, только localhost CT113)
  → Rust TTS .105:9172 (Ogg Opus 48 кГц) → станция
```

- ASR: Rust `orbita-asr`, GigaAM-v4 e2e int8 + TEN VAD, CPU/ORT, `:8006`.
- TTS: Rust `alisa-rs-cpu`, Piper/ONNX CPU, голос `ru_RU-alisa-medium`,
  `:9172`, только Ogg Opus 48 кГц.
- Nemotron: GGUF UD-Q8_K_XL (7,6 ГиБ, `grumd0/Nemotron-3.5-Bolt-E4B-Heretic-GGUF`,
  SHA-256 сверен) в llama.cpp b12977 (CUDA 12.8 prebuilt), 1 слот, контекст
  65536, `enable_thinking=false`, `--cache-ram 512`, 8 checkpoints. Настройки —
  `/etc/orbita/llm.env` (копия `deploy/env/llm.env`). Модели лежат на хосте PVE
  в `/srv/models`, в CT113 — read-only bind-mount `/root/models`.
- Замер на P4 (14.12.2026, запросы к серверу в CT113): VRAM 6,4 из 8 ГБ, decode
  26 tok/s (Q5 — 31), на 51k контекста — 20. Чтение без кеша: 3,7k токенов —
  3 с, 15k — ~17 с, 51k — ~2 мин; следующий ход по кешу — 0,2 с. Факт из начала
  51k-контекста найден верно.
- Сравнение квантов (14.12.2026, контекст 65536, таблица per-layer embeddings в
  RAM): Q5 — 5,0 ГБ и 30 tok/s, Q6 — 6,2 ГБ и 26, Q8 — 6,4 ГБ и 26. Перенос
  таблицы в VRAM скорости не даёт: Q5 — 6,9 ГБ и те же 30 tok/s; Q6 влезает
  лишь с 49k (свободно 8 МБ), Q8 — с 1k. Качество ответов не сравнивали.
- Voice agent: все настройки и системный промпт — в `/etc/orbita/llm.env`;
  `AGENT_RAW_TEXT=1`, NDJSON `/turn`; `delta`-строки идут по мере генерации.
  Ответ — до 700 токенов, quasar ждёт его до 60 с (`30-timeout.conf`).
- История — весь день, пока влезает в контекст; заполнение пишется в журнал
  агента (`turn finished … context_used=`). Проверка 14.12.2026 (запросы к
  агенту, без станции): 126 реплик — 5,2k токенов, первый токен не дольше
  0,6 с, имя и цвет из первой реплики названы верно. Сказка — 8 предложений
  за 7,4 с, без смайликов.
- Кеш llama.cpp (prompt cache слота) переиспользует статический префикс
  системного промта: повторный ход с тем же префиксом даёт TTFT ~0,1 с.
  После старта `ExecStartPost` прогревает граф и системный промпт: первая
  фраза получает первый токен за 0,12 с.
- `STREAM_REPLIES=true`: адаптер режет ответ по любому знаку препинания,
  как только в части набралось `STREAM_MIN_CHARS` (25, env); quasar
  синтезирует части в **один** TTS-поток и шлёт **один** `AliceResponse`
  (ранний, `shouldListen=false`). Второй финальный ответ оставлял станцию
  в режиме прослушивания до кнопки «стоп» — поэтому не отправляется.
  Директивы финального ответа (громкость, таймеры) уходят отдельным `Push`
  после закрытия потока — один `AliceResponse` сохранён.
  Замер: первый кусок 2,57 с (было 7,1 с при резке по точке).
- llama-server — systemd `llama-server.service` в CT113, старт с прогревом
  ~72 с. Слушает только `127.0.0.1:8091` внутри CT113; voice-agent ходит
  локально. Работает круглосуточно, после перезагрузки поднимается сам.
- Сброс памяти — `agent-reset.timer` (раз в минуту сверяется с
  `AGENT_RESET_AT`, сейчас 04:00 МСК): перезапуск агента и прогрев промпта.
  Вручную — `agent-reset --now` с переменными из `llm.env`.
- `orbita-gpu-idle.service` на хосте PVE: после 3 с простоя форсирует P8,
  опрос нагрузки — 100 мс. Замер 14.12.2026 с загруженной моделью: 24–26 →
  7,5–7,8 Вт, первый токен 0,12 → 0,19–0,22 с, decode не изменился. После
  остановки и `kill -9` карта возвращается в P0. Использует
  недокументированный вызов NvAPI (драйвер 580.126.09): если новый драйвер его
  уберёт, служба не запустится, а карта останется на ~24 Вт.
- Журнал хода — `journalctl -u orbita-quasar` на CT111: `turn started`
  (вопрос), `audio sent` (байты, `audio_ms`), `spoken text`, `full answer`.
  Тексты пишутся только на уровне debug (`60-debug.conf`).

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
  300/500/800 мс, WoL — окно 2 с, ADB — 3 с на команду и 3 с на пробуждение,
  а MCP-клиент не повторяет вызов после таймаута (повторный `power` уводил
  ход за 25 с процессорного таймаута quasar — журнал 12.12), после ошибки
  инструмента и после некорректного ответа; повторяется только быстрый
  транспортный сбой на новой сессии. Окно
  подтверждения питания (6 с) не срезано: TCL сообщает standby позже 4 с.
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
- llama.cpp UI/API доступны только внутри CT113 (`127.0.0.1:8091`).

## 7. Репозиторий

- Один worktree `main`; Rust-only enforced by `xtask policy`; CI —
  `.github/workflows/ci.yml`.
- Все legacy-крейты, старые LLM/gateway-контейнеры и их артефакты удалены.
- Ветка `feat/yandex-search` сохранена; DDG в `main`.

## 8. Ограничения

- Nemotron-3.5-Bolt-E4B-Heretic — abliterated-вариант (отказы сняты;
  отдельных правил для детей в промпте нет — убраны владельцем). Русский в списке
  языков; в замере 14.12.2026 «небо» объяснил правильно, арифметику
  (17+25) в одном замере посчитал неверно.
- История диалога живёт только в памяти агента: рестарт её сбрасывает.
- История общая для всех, кто говорит со станцией. На вопрос о том, чего в
  ней нет, модель может придумать ответ (проверка после сброса, 14.12.2026).
- После рестарта одной модели длинная история читается заново: 15k токенов —
  ~17 с, 51k — ~2 мин, дольше ожидания quasar.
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
scripts/deploy.sh quasar|adapter|agent|tv|asr|all
scripts/deploy.sh gpu-idle          # хост PVE
```

Программы CT111 и CT113 лежат в `/usr/local/bin`, прежние версии — рядом с
суффиксом `.bak-20261214` (ТВ — в `/root/bak`), прежние юниты — в `/root/bak`.
Оба контейнера поднимаются при загрузке хоста (`onboot`).

Быстро:

```sh
ssh root@192.168.250.10 'pct exec 111 -- curl -sS http://127.0.0.1:8081/health'
ssh root@192.168.250.10 'pct exec 113 -- curl -sS http://127.0.0.1:8083/health'
ssh root@192.168.250.10 'pct exec 113 -- curl -sS http://127.0.0.1:8091/v1/models'
```

На хосте хранится только UD-Q8_K_XL. Смена модели: скачать GGUF в
`/srv/models` на PVE, сверить SHA-256, указать `LLM_MODEL_FILE` в
`/etc/orbita/llm.env` на CT113 и перезапустить `llama-server` и
`orbita-voice-agent`. Прежний quasar —
`/usr/local/bin/orbita-quasar.bak-20261210` на CT111.
