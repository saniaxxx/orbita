# orbita — состояние на 06.12.2026

Короткий снимок текущего стенда. Целевая архитектура — `docs/spec.md`,
план — `docs/plan.md`. История решений и старые замеры — в git-истории.

## 1. Стенд

PVE `192.168.250.10` (PVE 9.1.2, i3-7350K, 15 GiB), GPU Tesla P4 8 ГБ,
драйвер 580.126.09 на хосте, ядро `6.17.2-1-pve`.

| CT | Имя | IP | Роль |
|---|---|---|---|
| 106 | `orbita-llm` | `.102` | llama.cpp, `llama-hermes.service` (Qwen3.5-9B Q4_K_M, 64k, `-np 1`) |
| 111 | `orbita-rust` | `.105` | quasar :31120/:31121, ASR :8006, TTS :9172, adapter :8081, home-MCP :8897, TV :8898, search :8899, DDG :8888, dashboard :8901 |
| 103 | `nginxproxymanager` | `.149` | TLS/SNI и reverse proxy Yandex-доменов → Rust-quasar |
| 110 | `orbita-hermes` | `.106` | Hermes gateway + `orbita-hermes-bridge` :8082 |

Станция — `192.168.250.112`; Wiren Board — `.110`; TCL — `.109`;
Sber — `.111`. CT112 `orbita-strata` удалён; CT114 Inkling удалён.

LLM `llama-hermes` доступна **07:00–22:00 Europe/Moscow**: systemd-таймеры
CT106 останавливают и запускают сервис, на старте `llama-hermes-warmup`
греет llama и полный ход Hermes. CT106 при этом не останавливается; вне
окна P4 уходит в P8 (~7,5 Вт) примерно через 45 с, экономия ~17 Вт × 9 ч
(см. `deploy/systemd/llama-schedule/README.md`). `llama-hermes.service`
disabled на boot — запуском управляет `llama-hermes-boot.service` по окну.
Если CT106 перезапускали, у CT110 может остаться stale ARP на `.102`
(симптом: Hermes-ход висит ~700 с). Лечится
`pct exec 110 -- ip neigh del 192.168.250.102 dev eth0`.

Крейт `orbita-voice-agent` (07.12) — минимальный Rust-агент, пока только
`measure`: короткий системный промпт (49 токенов), OpenAI-совместимый
backend, Qwen3.5-9B. Замер: `привет` — 62 prompt-токена, TTFT 111–214 мс,
decode ~24 tok/s; `кто ты?` — 64 токена, ответ 25–32 токена за 1,3–1,4 с.
`enable_thinking=false` передаётся через `chat_template_kwargs`; без него
Qwen тратил весь `max_tokens` на рассуждения. Strata CT112: SQ-10 собран
под sm_61 (CUDA 12.9, selfcheck PASS), `--bench --prompt-len 64` даёт
prefill 35,8 tok/s и decode 6,5 tok/s. Host `strata-control` 0.1.76 поднял
OpenAI API на `127.0.0.1:8091` (модель
`inkling-2-mini-custom-inkling-sq10`): агент показал **66 prompt-токенов**
(49 системных), TTFT **2,56 с холодный / 0,25 с тёплый** (conversation cache
работает), decode **4,1–4,2 tok/s** (1 слот, контекст 2k; 512 токенов CLI не принимает). После 10 ГБ RAM и профиля без `--ssd-experts` (`--ram-experts-gb 5.50`) decode вырос до **7,5 tok/s**, TTFT 1,14 с / 0,14 с, ответы связные. `--serve` самого движка — stdio `GEN/BGEN`, host добавляет HTTP. Для голосового теста `orbita-voice-agent serve` поднят на CT112 `:8083`, адаптер временно переключён на него (`zz-strata-test.conf`).

Conversation cache Strata выключен (`conversation_cache_gb=0`): при статeless-агенте он не нужен, диск не занимает. Adapter получил `HERMES_RAW_TEXT=1`: раньше HermesCore добавлял в пользовательский текст инструкцию и `[сейчас ЧЧ:ММ]`, из-за чего Strata повторяла время и несла околесицу. После raw-режима: «привет» → «Привет! Чем могу помочь?» за 2,4 с; «кто ты?» → связный ответ за 6,1 с. RAM: RSS движка ~5,3 ГБ, host Python ~0,2 ГБ; 900 МБ — это не весь процесс, а host/часть mmap; файл модели учитывается как page cache.

## 2. Голосовой путь

```text
станция .112 → NPM .149 → Rust-quasar .105:31120
  → orbita-station-adapter .105:8081
  → orbita-hermes-bridge .106:8082
  → Hermes gateway (WebSocket JSON-RPC)
  → llama-hermes .102:8090 (64k)
  → Rust TTS .105:9172 (Ogg Opus 48 кГц) → станция
```

- ASR: Rust `orbita-asr`, GigaAM-v4 e2e int8 + TEN VAD, CPU/ORT,
  `0.0.0.0:8006`; energy gate 0.3/900, `INPUT_GAIN=30`, `RECOGNIZE_GAIN=1`.
- TTS: Rust `alisa-rs-cpu`, Piper/ONNX CPU, голос `ru_RU-alisa-medium`,
  `0.0.0.0:9172`, только Ogg Opus 48 кГц.
- llama: production-юнит `llama-hermes.service` (64k, один слот, ~6000 МиБ
  VRAM). Старый `llama.service` (32k, `-np 2`) отключён и disabled.
- Hermes после cutover 05.12: Rust `orbita-hermes-bridge`; Python-мост удалён
  из репозитория и CT110. L3: `/health`, `delta/done/timing`, resume сессии.
- После перезагрузки хоста проверять `/dev/nvidia-uvm` и ARP `.102`/`.106`;
  при потере UVM перезапустить CT106 с загруженным `nvidia_uvm`.

## 3. Маршрутизация адаптера

Разбирает фразу multi-head модель (§4a), затем executor по domain:

1. громкость станции;
2. таймеры/напоминания — `NativeScheduler`;
3. свет — home-MCP;
4. шторы — home-MCP (`position`/`stop`);
5. телевизор — TV MCP;
6. погода/курс/новости/пробки/расписание/цены — search MCP;
7. NAS;
8. model `none`/низкая уверенность/нет executor — Hermes.

Свет, шторы, ТВ, поиск и NAS не должны попадать в Hermes только из-за
формулировки. Fast paths возвращают короткие фразы и не печатают
техническое состояние в речь; подробности — в journal.

«Что не так дома?» — read-only диагностика: `home.health_summary()` читает
home-MCP и сообщает недоступные/ошибочные устройства и включённый свет,
команд не отправляет. Фразы — точный список (`что не так дома`, `проверь
дом`, `статус дома`, `что с домом`), до появления отдельной метки модели.
L3 (06.12): «что не так дома» → «Включён свет: кабинет, коридор, столовая.»,
10 мс.

Планировщик — `NativeScheduler` адаптера: `/var/lib/orbita/commitments.json`,
Tokio-таймеры, восстановление после рестарта, доставка через quasar
`push/text` или Telegram (`TELEGRAM_BOT_TOKEN`). L3 (06.12): таймер на 40 с и
напоминание на 60 с пережили рестарт адаптера (`jobs=2` после загрузки) и
сработали, файл очистился; таймер на 15 с доставлен на реальный DUID станции.

## 4. Дом, ТВ, NAS

- **Свет:** `orbita-station-adapter::home` → `orbita-home-mcp`; комнаты из
  `home_devices`, одна лампа на комнату; неоднозначное уходит в ядро.
  «Поярче/потемнее» считается от кэша состояния.
- **Шторы Dooya:** `orbita-station-adapter::curtain` →
  `orbita-intents::curtain` → `orbita-home-mcp` (MQTT `.110`).
  - 5 устройств: `dooya_0x0101` спальня, `dooya_0x0201` детская,
    `dooya_0x0301` кабинет, `dooya_0x0401`/`dooya_0x0402` зал
    (левая/правая).
  - capabilities: `position` 0–100 %, `stop` (pushbutton). Open/Close не
    отдельные сущности: 100/0 в `position`. `ack=false` — команда
    принимается после публикации, позиция приходит с опросом драйвера
    (движение 10–15 с).
  - Группы: «все шторы» (5), «шторы в зале» (обе, два независимых мотора),
    комната, «левая/правая штора в зале»; «на N %»; «стоп».
  - Ответы: «Открываю шторы.», «Закрываю шторы.», «Ставлю шторы на N%.»,
    «Останавливаю шторы.»; при частичном отказе — честно «Не получилось…».
  - Конфиг в репозитории — `deploy/home/home.json`; на CT111 — merge в
    `/etc/orbita/home.json` (там были другие 20 устройств).
  - **Задеплоено 06.12.2026 (L3):** в `/etc/orbita/home.json` 25 устройств,
    5 curtain; backup `/root/backup-curtains-20261206/home.json.prev`;
    `orbita-home-mcp` и адаптер пересобраны/перезапущены, `curtains=true`,
    `home-mcp` active, MQTT connected. Через `/process`: dry-run «открой
    шторы в зале» → «Проверка: открыла бы шторы.», «останови все шторы» →
    «Останавливаю шторы.», 5 команд `stop` Executed; «шторы в спальне на
    98» → position Executed. Физическое движение и голос со станции — L4
    за владельцем. Откат: вернуть `home.json.prev` и `*.prev` бинарники из
    `/root/backup-curtains-20261206/`, перезапустить оба сервиса.
  - Уровень L2 (тесты) + L3 (живой `/process` и MQTT-команды); L4 — голос и
    реальное движение штор.
- **ТВ:** `orbita-station-adapter::tv` → `orbita-tv`.
  - TCL (гостиная) — Remote v2, сертификат спарен, громкость работает.
    `KEYCODE_POWER` TCL **игнорирует**: state остаётся «включён». Поэтому
    `set_power` после 6 с шлёт `KEYCODE_SLEEP` (off) / `KEYCODE_WAKEUP`
    (on) и ждёт ещё 6 с. L3 (06.12): «выключи телевизор в гостиной» →
    `tv_intent`/«Выключено.» за 2,3 с, следующий `статус` — timeout
    подключения к `.109`, то есть standby.
  - Sber (детская) — ADB `:5555`, включение/состояние работают; ADB-off
    теперь Err, если `mWakefulness` остался `Awake` (L2, live-off не
    перепроверялся).
  - «Включи телевизор» без комнаты выбирает TCL (станция привязана к
    гостиной); Sber — «в детской».
  - `power`/`volume` возвращают JSON `{ok, message}`; адаптер говорит
    «Включено.»/«Выключено.» только при `ok=true`, иначе короткую причину
    («Не получилось выключить телевизор.», «Телевизоров несколько…»,
    «Телевизор не отвечает…»). Blind-toggle исключён: перед POWER state
    вычитывается, при `is_on=None` команда не шлётся.
  - Wake-only ход (`text="Алиса."`) в LLM не уходит: ответ «Слушаю.»,
    `route=wake`, `shouldListen=true` (L3 через `/process`).
- **NAS:** TCP-статус Proxmox `:8006`, WoL, подтверждаемый SSH-poweroff.
  `NAS_ENABLED`, ключ `/root/.ssh/nas_ed25519`; адаптер на CT111 работает
  root. Подтверждение ограничено `session_key` и TTL 30 с.

## 4a. Intent-модель (model-only, задеплоено)

- Крейт `orbita-intent-model`: rubert-tiny2, три головы (intent/domain/BIO slots),
  ONNX int8 28 МБ; inference в Rust через `ort` + `tokenizers`.
- Данные: OHF-Voice/intents `sentences/ru` (CC BY 4.0), `home.json`,
  `tv.json`, `devices.generated.json`, синтетика и негативы; ~24,8k train.
- Обучение — offline Python на CT201 `orbita-intent-train` (pve3 `.60`,
  RTX 5060, torch 2.11+cu128, sm_120). Артефакты и SHA256 — в
  `deploy/intents/README.md`; сами веса в git не лежат.
- Метрики: test intent 99,81%, slots 99,81%, domain 99,72%; validation
  99,59/99,78/99,84. Включён confidence threshold
  `INTENT_MODEL_THRESHOLD=0.50` и regex-fallback.
- **Задеплоено 06.12.2026 (L3):** adapter model-only — regex-маршруты в
  `turn_in_session` удалены; модель → deterministic executor, иначе Hermes.
  Модель `/opt/orbita/models/intent-v1` (ONNX SHA256 `8fd85486…435144a`),
  drop-in `50-intent-model.conf`, `INTENT_MODEL_THRESHOLD=0.50`.
- Вход модели нормализуется в нижний регистр с `ё→е` (как в датасете), иначе
  `статус NAS` давал confidence 0,38/domain none, а `статус nas` — 0,81/nas.
  Если domain-голова вернула `none`, семейство берётся из префикса intent
  (`nas_status` → `nas`).
- Журнал промахов `/var/lib/orbita/intent-misses.jsonl` (`INTENT_JOURNAL_PATH`):
  `model_none`, `low_confidence`, `no_canonical`, `no_executor`,
  `core_fallback`; `ReadWritePaths=/var/lib/orbita`. Проверено на
  `статус NAS` → «NAS выключен.», `закрой ворота` → `none` + `core_fallback`;
  dry run `включи свет в детской` и не пишет журнал.
- L3 (06.12, после передеплоя): живые `/process`-ходы не увеличивают журнал,
  кроме реальных промахов.
- Таймер из голоса (06.12, L3): модель может положить единицу в `DURATION`,
  а «минуту» в `AREA`; каноническая фраза проверяется парсером таймера и при
  ошибке берётся исходная реплика. «Поставь таймер на 1 минуту» → «Таймер на
  1 минуту.», job в `commitments.json`; раньше уходило в Hermes с «нет
  инструмента».
- Патч по голосовому журналу (06.12, L3): «минимальная громкость» → 1,
  «максимальная» → 10; ASR-омофон «нас» после статуса/включи/выключи
  нормализуется в `nas`; громкость уходит на ТВ только при явном
  «телевизор/телик/телек/тв», иначе остаётся у станции. Проверено живыми
  ходами: «минимальная громкость» → «Ставлю громкость 1.», «статус нас» →
  «NAS выключен.», «убавь громкость» → станция. «потише» по-прежнему
  `model_none` — в ретрейн.
- Адаптер держит `Arc<dyn IntentClassifier>`: прод — `IntentModel`, e2e-тесты
  — табличный stub с теми же метками; артефакт модели в git не входит.
- Контекстный гейт: если для сессии взведено подтверждение выключения NAS,
  «да/нет» разбирает `nas_turn` до модели — это состояние диалога, не парсинг
  фразы.
- Regex-код остаётся только внутри deterministic executors (они получают
  каноническую фразу от модели); routing и `dry_run` больше его не вызывают —
  dry run идёт тем же маршрутом модели и показывает план без побочных эффектов.

## 5. Поиск

- `orbita-ddg-search` — DuckDuckGo HTML upstream, SearXNG-совместимый JSON
  `:8888`, кэш 300 с, rate limit 20/мин; установлен на CT111.
- `orbita-mcp-search` — MCP `search` на `:8899`, смотрит на
  `127.0.0.1:8888`.
- Адаптер `search.rs`: «погода/курс/новости/пробки/расписание/цена» идёт
  напрямую в MCP (`SEARCH_MCP_URL`), без Hermes.
- Сниппет выбирается по оценке: цифры, температура/ветер/давление, курс;
  навигационные блurbs и cookie-плашки штрафуются. Для погоды запрос
  дополняется «сегодня», из сниппета берётся предложение с `°`/«градус»
  (предупреждения и описания страниц не озвучиваются); если прогноза нет —
  «не нашла прогноз, уточните город». Ответ ≤240 символов. L3: «какая
  погода» → «Сейчас -4°, пасмурно, ощущается как -10°.»; «погода в Москве» →
  «Сейчас в Москве пасмурно, температура воздуха −3°, ощущается как −7°.».
- Яндекс-вариант сохранён в ветке `feat/yandex-search` (коммит `96679fd`):
  с домашнего IP капча, поэтому в проде не используется.
- DDG влит в `main` коммитом `ffc2bd0`; worktree удалён.
- `mcp_servers.search` в Hermes остаётся, но явные поисковые фразы до него не
  доходят; модель `mcp__search__search` не вызывает.

## 6. Hermes и MCP

- `orbita-hermes-bridge` (`:8082`) — единственный клиент Hermes gateway для
  станции; `/turn` NDJSON, сериализация ходов, `session.create/resume`.
- Hermes gateway — Python-сторонний сервис на CT110; свой код моста — Rust.
- `mcp_servers.tv` из Hermes удалён: ТВ-команды идут через adapter fast path.
- Поиск в Hermes зарегистрирован, но adapter обходит его для явных тем.
- `tools.tool_search.enabled=auto`; MCP-инструменты могут быть deferred.

## 7. Репозиторий

- Один worktree: `/Volumes/DATA/projects/orbita`, ветка `main`.
- Сохранена ветка `feat/yandex-search` без worktree.
- В `git ls-files` нет Python/TypeScript/JavaScript; правило закреплено в
  `AGENTS.md`.
- `feat/ddg-search`, `feat/hermes-bridge-rust`, `feat/quasar-rust`,
  `feat/asr-gigaam-v4` влиты в `main`, их worktree/ветки удалены.
- `/Volumes/DATA/projects/orbita-legacy` — отдельный старый клон, не worktree;
  не трогать без решения владельца.

## 8. Известные ограничения

- Hermes/9B не вызывает MCP-инструменты сам; сложные TV/поисковые фразы могут
  уйти в ядро и получить отказ. Для явных команд есть fast paths.
- Поиск выбирает лучший сниппет по эвристике, но для сложных тем остаётся один источник; глубокий синтез ответа не делается.
- Планировщик `NativeScheduler`: JSON `/var/lib/orbita/commitments.json`,
  восстановление после рестарта, доставка push/Telegram. Доставка
  at-most-once: падение ровно между удалением job и push теряет напоминание
  (дубли исключены). Telegram требует `TELEGRAM_BOT_TOKEN`.
- Inkling на P4 (L3, 06.12): `AmSach/Inkling-2-Mini-MAPLE-Sub5GB-GGUF`
  64exp Work (4,85 ГБ) и 56exp Blended (4,39 ГБ) запускаются через
  llama.cpp b13032 CUDA 12.8: 4,99 / 4,75 ГиБ VRAM, загрузка ~75 с,
  генерация ~21 tok/s, prefill 50–165 tok/s. Русский и tool-calling
  деградируют в бессвязный текст/циклы; код с `--reasoning-budget 0`
  работает. Для голоса не годится; `lokal`-рантайм требует Ampere+.
- TCL после пересоздания CT111 требует сохранить
  `/etc/orbita/tv/tcl_gostinaya/` (cert/key), иначе pairing заново.
- Legacy-крейты `orbita-agent`, `orbita-processor`, `orbita-tts`,
  `orbita-glagol`, `orbita-cli` удалены 07.12.2026 вместе с их unit-файлами;
  в workspace остался новый `orbita-voice-agent` (пока только `measure`).
- Полный workspace `cargo test` требует ONNX Runtime/модели; локально
  проверяются затронутые пакеты.
- Telegram/mobile/web и Wyoming пока не подключены; аналитика дома —
  базовые health-правила (доступность, ошибки, включённый свет), история
  датчиков ещё не подключена.

## 9. Проверки и откат

```sh
cargo fmt --all --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
```

Быстрые проверки:

```sh
ssh root@192.168.250.10 'pct exec 106 -- curl -sS http://127.0.0.1:8090/health'
ssh root@192.168.250.10 'pct exec 110 -- curl -sS http://127.0.0.1:8082/health'
ssh root@192.168.250.10 'pct exec 111 -- curl -sS http://127.0.0.1:8897/health'
ssh root@192.168.250.10 'pct exec 111 -- curl -sS http://127.0.0.1:8898/health'
ssh root@192.168.250.10 'pct exec 111 -- curl -sS http://127.0.0.1:8899/health'
```

L3 (06.12, `/process`): приветствие через Hermes 3,8–5,0 с; свет 73–83 мс;
погода 12–18 мс из кэша / 760–890 мс свежий запрос; health 10 мс; NAS status
2,0 с; TTS-синтез короткой фразы 0,215 с. L4: barge-in подтверждён
владельцем; первый звук ещё не замерен. Таймер из голоса исправлен и
проверен через `/process` (job → доставка).

Откат Hermes-моста — из git-истории до Rust-порта; откат поиска — снять
drop-in `30-ddg-upstream.conf`; откат ТВ — drop-in `40-tv.conf`/`50-search.conf`
и бинарники из `/root/backup-tv-*`. Секреты и записи голоса не коммитить.
