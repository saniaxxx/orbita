# orbita — состояние на 14.12.2026

Целевая архитектура — `docs/spec.md`, план — `docs/plan.md`.

## 1. Стенд

PVE `192.168.250.10` (PVE 9.1.2, i3-7350K, 15 GiB), Tesla P4 8 ГБ на хосте.

| CT | Имя | IP | Роль |
|---|---|---|---|
| 111 | `orbita-rust` | `.105` | quasar :31120/:31121, ASR :8006, TTS :9172, adapter :8081, home-MCP :8897, TV :8898, search :8899, DDG :8888 |
| 113 | `orbita-llm` | `.114` | llama.cpp :8091 (`llama-server.service`, в сети с `--api-key`, ключ `/etc/orbita/llm-key.env`), Nemotron-3.5-Bolt-E4B-Heretic UD-Q8_K_XL, P4 |
| 110 | `orbita-hermes` | `.115` | Hermes Agent v1.0.7 (`hermes-gateway.service`, `~/.hermes`), `orbita-hermes-bridge` :8082; ядро колонки с 18.12 (D-42) |
| 103 | `nginxproxymanager` | `.149` | TLS/SNI и reverse proxy доменов станции |

Станция — `.112`; Wiren Board — `.110`; TCL — `.109`; Sber — `.111`.
Старые контейнеры LLM и gateway удалены 08.12.2026 вместе с Qwen-моделью;
прежний bridge-крейт удалён из workspace. Strata и её CT112 удалены
владельцем; ядро — llama.cpp в CT113.

## 2. Голосовой путь

```text
станция .112 → NPM .149 → Rust-quasar .105:31120
  → orbita-station-adapter .105:8081
  → orbita-hermes-bridge .115:8082 → Hermes gateway (CT110)
  → llama.cpp .114:8091 (Nemotron UD-Q8_K_XL, P4, вход по `LLM_API_KEY`)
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
- Hermes: установка и настройки — `deploy/hermes/README.md`, промпт —
  `deploy/hermes/SOUL.md`. Из инструментов только MCP `search`. Адаптер шлёт
  сырой текст (`AGENT_RAW_TEXT=1`), мост отдаёт NDJSON `/turn` по мере
  генерации; quasar ждёт ответ до 60 с (`30-timeout.conf`).
- Контекст: новый разговор после 4 ч тишины (`SESSION_IDLE_SECS=14400`);
  внутри Hermes сжимает середину разговора на 25% контекста (~16 тыс.
  токенов). Ежедневного сброса нет. Замер 18.12.2026 (запросы к мосту, не
  голосом): разговор 0,8–1,3 с, первый ход после старта 2,2 с, поиск ~8 с.
- Кеш llama.cpp (prompt cache слота) переиспользует статический префикс
  системного промта: повторный ход с тем же префиксом даёт TTFT ~0,1 с.
  После старта `ExecStartPost` прогревает граф; промпт Hermes (~800
  токенов) читается на первом ходе, около 1 с.
- `STREAM_REPLIES=true`: адаптер режет ответ по любому знаку препинания,
  как только в части набралось `STREAM_MIN_CHARS` (25, env); quasar
  синтезирует части в **один** TTS-поток и шлёт **один** `AliceResponse`
  (ранний, `shouldListen=false`). Второй финальный ответ оставлял станцию
  в режиме прослушивания до кнопки «стоп» — поэтому не отправляется.
  Директивы финального ответа (громкость, таймеры) уходят отдельным `Push`
  после закрытия потока — один `AliceResponse` сохранён.
  Замер: первый кусок 2,57 с (было 7,1 с при резке по точке).
- llama-server — systemd `llama-server.service` в CT113, старт с прогревом
  ~72 с. Слушает сеть (`0.0.0.0:8091`) с `--api-key`: ключ в
  `/etc/orbita/llm-key.env` (0600), его же знает Hermes. Работает
  круглосуточно, после перезагрузки поднимается сам.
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

Текст до последнего «Алиса» отбрасывается. Затем по порядку (D-39):

1. таймеры/напоминания — `NativeScheduler` (грамматика времени в коде);
2. один разбор `commands.json`: громкость станции, ТВ (TV MCP), NAS, свет,
   шторы, дверь (home-MCP)
   («стоп/хватит/замолчи» целиком — молчаливый ответ раньше всех правил);
3. остальное — Hermes; погоду, курс, новости, цены он ищет сам
   инструментом `search`.

Свет, шторы, ТВ и NAS не попадают в LLM только из-за формулировки.
Fast paths не печатают техническое состояние в речь; подробности — в journal.

Планировщик — `NativeScheduler`: `/var/lib/orbita/commitments.json`,
Tokio-таймеры, восстановление после рестарта, доставка через quasar push или
Telegram (`TELEGRAM_BOT_TOKEN`). Доставка at-most-once.

«Что не так дома?» — read-only диагностика home-MCP: недоступные/ошибочные
устройства и включённый свет; команд не отправляет.

## 4. Дом, ТВ, NAS

- **Дом:** `orbita-intents::catalogue` по `/etc/orbita/commands.json` и
  устройствам home-MCP (`/etc/orbita/home.json`). «Свет в комнате» — верхний
  свет (без `name`), лампы по имени: «прикроватный 1/2» (спальня, какой левый
  — не проверено), «над островом» (кухня); «весь свет [в комнате]», «все
  шторы»; «зал» = гостиная. Команда уходит всем адресованным устройствам
  параллельно; «Не получилось» / «Не все устройства ответили», если кто-то не
  принял. Шторы Dooya: `dooya_0x0101` спальня, `0x0201` детская, `0x0301`
  кабинет, `0x0401` левая / `0x0402` правая в гостиной; `position`/`stop`,
  `ack=false`. Дверь: команда есть, устройства нет — «Не нашла такое
  устройство».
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

## 5. Поиск

- `orbita-ddg-search` — DuckDuckGo HTML, SearXNG-совместимый JSON `:8888`,
  кэш 300 с, rate limit 20/мин.
- `orbita-mcp-search` — MCP `search` на `:8899`; вызывает его Hermes на CT110
  (токен `SEARCH_MCP_TOKEN` в `/root/.hermes/.env`). Город по умолчанию —
  Кострома, сказано в `SOUL.md`.
- При частых запросах DDG выдаёт проверку на бота (503); Hermes тогда
  отвечает, что не нашёл.

## 6. Ядро

- Hermes Agent v1.0.7 в CT110 и `orbita-hermes-bridge` (Rust, `:8082`): мост
  держит одно соединение со шлюзом (`hermes gateway attach` — процесс Python,
  ~1 с) и сессию Hermes на ключ разговора; `prompt.cancel`, когда колонку
  перебили.
- `enable_thinking` выключен: `reasoning: none` в сессии моста.
- Rust voice agent удалён 18.12.2026 (D-42), вернуть — из git-истории.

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
scripts/build-linux.sh              # quasar, adapter, hermes bridge -> dist/linux
scripts/deploy.sh quasar|adapter|bridge|tv|asr|all
scripts/deploy.sh gpu-idle          # хост PVE
```

Программы CT111 и CT113 лежат в `/usr/local/bin`, прежние версии — рядом с
суффиксом `.bak-20261214` (ТВ — в `/root/bak`), прежние юниты — в `/root/bak`.
Оба контейнера поднимаются при загрузке хоста (`onboot`).

Быстро:

```sh
ssh root@192.168.250.10 'pct exec 111 -- curl -sS http://127.0.0.1:8081/health'
ssh root@192.168.250.10 'pct exec 110 -- curl -sS http://127.0.0.1:8082/health'
ssh root@192.168.250.10 'pct exec 113 -- curl -sS http://127.0.0.1:8091/health'
```

На хосте хранится только UD-Q8_K_XL. Смена модели: скачать GGUF в
`/srv/models` на PVE, сверить SHA-256, указать `LLM_MODEL_FILE` в
`/etc/orbita/llm.env` на CT113, перезапустить `llama-server` и поменять
`model.default` у Hermes. Прежний quasar —
`/usr/local/bin/orbita-quasar.bak-20261210` на CT111.
