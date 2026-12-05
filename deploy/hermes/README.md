# Hermes native voice bridge

`orbita-hermes-bridge` — единственный клиент Hermes gateway для станции.
Rust-сервис держит нативные JSON-RPC-сессии Hermes (`session.create` /
`session.resume`, `prompt.submit`, `message.delta`, `message.complete`) и
отдаёт адаптеру построчный NDJSON `POST /turn`. OpenAI-совместимый
`/v1/chat/completions` не используется.

Python-версия удалена после cutover 05.12.2026; в репозитории и на CT110
остаётся только Rust-бинарь. Откат — из git-истории до коммита
`hermes-bridge: Rust port of the Hermes voice bridge`.

## Установка на CT110

```bash
install -m 0755 orbita-hermes-bridge /usr/local/bin/
install -m 0644 orbita-hermes-bridge.service /etc/systemd/system/
systemctl daemon-reload
systemctl enable --now orbita-hermes-bridge
```

Юнит не зависит от Python; Hermes gateway ставится отдельным сервисом:

```bash
HOME=/root hermes gateway install --system --run-as-user root --start-now
```

## Контракт

`POST /turn`:

```json
{"text": "который час?", "session_key": "station:<duid>:<time>"}
```

Ответ — NDJSON:

```json
{"type":"delta","text":"Сейчас "}
{"type":"done","text":"Сейчас 00:30.","session_id":"local-…"}
{"type":"timing","seconds":4.2}
```

`session_key` — ключ разговора станции; мост хранит соответствие
`session_key → Hermes session_id` и делает `session.resume` на следующем ходе.
Мост сериализует ходы: у llama один голосовой слот.

## Конфигурация

| Переменная | По умолчанию | Назначение |
|---|---|---|
| `HOST` / `PORT` | `0.0.0.0` / `8082` | HTTP-листенер |
| `HERMES_BIN` | `$HERMES_HOME/.local/bin/hermes` | CLI для `gateway attach` |
| `HERMES_HOME` | `$HOME`, затем `/root` | `HOME` для attach-процесса |
| `HERMES_PATH` | `$HERMES_HOME/.local/bin:/usr/local/bin:/usr/bin:/bin` | `PATH` для attach-процесса |
| `HERMES_ATTACH_TIMEOUT_SECS` | `90` | таймаут `gateway attach` |
| `HERMES_OPEN_TIMEOUT_SECS` | `15` | таймаут WebSocket handshake |
| `HERMES_RECV_TIMEOUT_SECS` | `180` | таймаут чтения кадра |

Ticket и текст запросов не логируются; ticket редактируется и в ошибках attach.

## Сборка и проверка

```bash
cargo fmt --all --check
cargo clippy -p orbita-hermes-bridge --all-targets -- -D warnings
cargo test -p orbita-hermes-bridge
cargo build --release -p orbita-hermes-bridge
```

Проверка на CT110:

```bash
curl -s http://192.168.250.106:8082/health
curl -sN -H 'Content-Type: application/json' \
  -d '{"text":"привет","session_key":"test"}' \
  http://192.168.250.106:8082/turn
```

05.12.2026, L3: `/health` 200; `/turn` вернул поток `delta`, `done` и
`timing`; второй ход с тем же `session_key` продолжил ту же Hermes-сессию.
Первый холодный ход — 5.3 с, второй — 3.5 с (llama-hermes 64k на P4).
