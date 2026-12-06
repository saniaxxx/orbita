# orbita

Домашний агент на Proxmox: Яндекс Станция, Hermes, локальная LLM, Wiren Board,
телевизоры и веб-панель. Всё своё — Rust; внешние — llama.cpp, Hermes, NPM и
ffmpeg.

## Что уже работает

- **Станция** → Rust-quasar (`:31120`) → `orbita-station-adapter` (`:8081`) →
  Rust `orbita-hermes-bridge` (`:8082`) → Hermes gateway → локальная llama.cpp
  Qwen3.5-9B (64k, P4).
- **ASR** — Rust `orbita-asr`, GigaAM-v4 e2e int8 + TEN VAD, CPU/ORT, `:8006`.
- **TTS** — Rust `alisa-rs-cpu`, Piper/ONNX CPU, Ogg Opus 48 кГц, `:9172`.
- **Дом** — Wiren Board через MQTT и `orbita-home-mcp` (`:8897`); быстрые
  команды света не идут через LLM.
- **ТВ** — `orbita-tv` (`:8898`): TCL по Remote v2 (спарен), Sber по ADB.
  Включение/выключение и громкость — детерминированный fast path.
- **Поиск** — `orbita-ddg-search` (`127.0.0.1:8888`) + `orbita-mcp-search`
  (`:8899`); погода/курс/новости идут в MCP напрямую, без Hermes.
- **NAS** — статус, Wake-on-LAN и подтверждаемое выключение голосом.

## Стенд

PVE `192.168.250.10`, Tesla P4 8 ГБ.

| CT | Имя | IP | Роль |
|---|---|---|---|
| 106 | `orbita-llm` | `.102` | llama.cpp, `llama-hermes.service` (64k) |
| 111 | `orbita-rust` | `.105` | ASR, TTS, adapter, quasar, home-MCP, TV, search, dashboard |
| 103 | `nginxproxymanager` | `.149` | TLS/SNI и reverse proxy для доменов станции |
| 110 | `orbita-hermes` | `.106` | Hermes gateway + Rust voice bridge |

Станция — `192.168.250.112`; Wiren Board — `.110`; TCL — `.109`;
Sber — `.111`.

## Принципы

- Сначала детерминированные команды, потом LLM: свет, ТВ, поиск, NAS и
  громкость разбираются в адаптере за миллисекунды.
- Ядро (Hermes) получает только свободную речь, сложные вопросы и
  многошаговые сценарии.
- Опасные действия (NAS, замки, котёл) требуют подтверждения; голос не
  является аутентификацией.
- Весь прикладной код — Rust. Python/TypeScript/JavaScript в репозиторий не
  добавляем; shell — только deploy/install-обвязка.

## Крейты

| Крейт | Роль |
|---|---|
| `orbita-core` | env-конфиг, логи, общие ошибки |
| `orbita-proto` | prost-типы AAPI из вендоренных `.proto` |
| `orbita-quasar` | Rust-облако станции: sync, OAuth, директивы, HTTP/WS |
| `orbita-station-adapter` | `/process`, intent-модель, fast paths, планировщик, директивы |
| `orbita-hermes-bridge` | Hermes gateway WebSocket JSON-RPC → NDJSON `/turn` |
| `orbita-asr` | GigaAM v4 + TEN VAD, WebSocket `:8006` |
| `orbita-tts-piper` / `alisa-rs-cpu` | Rust Piper TTS, Opus 48 кГц |
| `orbita-home` / `orbita-home-mcp` | Wiren Board MQTT и MCP-фасад |
| `orbita-tv` | Android TV Remote v2 и ADB |
| `orbita-mcp-search` / `orbita-ddg-search` | MCP-поиск и DDG upstream |
| `orbita-dashboard` | веб-панель пайплайна |
| `orbita-station-sim` | симулятор станции |
| `orbita-agent`, `orbita-processor`, `orbita-tts`, `orbita-glagol` | legacy, не в проде |

## Сборка и проверки

```sh
cargo fmt --all --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
```

Полный workspace-прогон может требовать ONNX Runtime и модели; для быстрых
изменений проверяй затронутые пакеты. Прод обновляется через systemd в LXC,
без Docker.

## Документация

- `docs/spec.md` — целевая архитектура и требования.
- `docs/plan.md` — текущий план.
- `docs/state.md` — фактическое состояние стенда.
- `docs/README.md` — индекс.

История решений и старые замеры — в git-истории. Ветка `feat/yandex-search`
сохраняет Яндекс-вариант HTML-поиска; в `main` — DuckDuckGo.
