# Hermes native voice bridge

`hermes-voice-bridge` — единственный клиент Hermes gateway для станции. Он
держит нативные JSON-RPC-сессии Hermes (`session.create` / `session.resume`,
`prompt.submit`, `message.delta`, `message.complete`) и отдаёт адаптеру
построчный NDJSON `POST /turn`. OpenAI-совместимый
`/v1/chat/completions` не используется.

С 05.12.2026 есть Rust-реализация `crates/orbita-hermes-bridge`; контракт
`POST /turn`, `/health` и номер порта не меняются. Python-версия остаётся
для отката. На CT110 Rust-бинарь **не установлен** и production не
переключался.

## Python-версия (legacy, откат)

```bash
install -d /opt/hermes-bridge
install -m 755 voice_bridge.py /opt/hermes-bridge/voice_bridge.py
install -m 644 hermes-voice-bridge.service /etc/systemd/system/
apt-get install -y python3-websockets
systemctl daemon-reload
systemctl enable --now hermes-voice-bridge.service
```

Откат с Rust: удалить drop-in
`/etc/systemd/system/hermes-voice-bridge.service.d/10-rust-binary.conf`,
`systemctl daemon-reload && systemctl restart hermes-voice-bridge`; файлы
Python и оригинальный юнит не трогаются.

## Rust-версия

Сборка Linux release на CT106 (там есть Rust toolchain):

```bash
# Источник — worktree/дерево с этим крейтом.
cd /opt/hermes-bridge-src
export CARGO_TARGET_DIR=/opt/orbita-target
nice -n 19 /root/.cargo/bin/cargo build --release -p orbita-hermes-bridge
/root/.cargo/bin/cargo fmt --all --check
/root/.cargo/bin/cargo clippy --workspace --all-targets -- -D warnings
/root/.cargo/bin/cargo test -p orbita-hermes-bridge
ldd /opt/orbita-target/release/orbita-hermes-bridge
```

Бинарь — `target/release/orbita-hermes-bridge` (или
`/opt/orbita-target/release/...` при общем target). Он не линкуется с
Python и не требует `python3-websockets`; Hermes gateway остаётся Python.

Варианты установки (не выполнялись):

```bash
# A. Отдельный юнит с собственным именем.
install -m 0755 orbita-hermes-bridge /usr/local/bin/orbita-hermes-bridge
install -m 0644 orbita-hermes-bridge.service /etc/systemd/system/
systemctl daemon-reload
systemctl enable --now orbita-hermes-bridge

# B. Drop-in поверх существующего hermes-voice-bridge.service (рекомендуется
# для cutover: имя юнита, порт и маршрут адаптера не меняются).
install -m 0755 orbita-hermes-bridge /usr/local/bin/orbita-hermes-bridge
install -d /etc/systemd/system/hermes-voice-bridge.service.d
install -m 0644 hermes-voice-bridge.service.d/10-rust-binary.conf \
  /etc/systemd/system/hermes-voice-bridge.service.d/
systemctl daemon-reload
systemctl restart hermes-voice-bridge
```

Gateway ставится отдельным сервисом (не меняется):

```bash
HOME=/root hermes gateway install --system --run-as-user root --start-now
```

### Конфигурация Rust-версии

| Переменная | По умолчанию | Назначение |
|---|---|---|
| `HOST` / `PORT` | `0.0.0.0` / `8082` | HTTP-листенер |
| `HERMES_BIN` | `$HERMES_HOME/.local/bin/hermes` | CLI для `gateway attach` |
| `HERMES_HOME` | `$HOME`, затем `/root` | `HOME` для attach-процесса |
| `HERMES_PATH` | `$HERMES_HOME/.local/bin:/usr/local/bin:/usr/bin:/bin` | `PATH` для attach-процесса |
| `HERMES_ATTACH_TIMEOUT_SECS` | `90` | таймаут `gateway attach` |
| `HERMES_OPEN_TIMEOUT_SECS` | `15` | таймаут WebSocket handshake |
| `HERMES_RECV_TIMEOUT_SECS` | `180` | таймаут чтения кадра |

Attach-процесс получает только `HOME`/`PATH`, как Python-версия. Ticket и
текст запросов не логируются; ticket редактируется и в ошибках attach.

### Отличия, важные для cutover

- Rust-версия **отдаёт `done`** (`{"type":"done","text":...,"session_id":...}`),
  как описано в контракте ниже. Python-версия его не отправляла (адаптер
  собирал текст из `delta`), поэтому адаптер совместим с обеими.
- Ходы по-прежнему сериализуются глобально: один turn на мост.
- При обрыве HTTP-клиента мост закрывает WebSocket и, если известен
  `admission_id`, best-effort шлёт `prompt.cancel`.
- `/health` не ходит в Hermes, как и раньше.

### Проверка на CT110 (L3, 05.12.2026)

Rust-бинарь запускался на тестовом порту `127.0.0.1:18082`; production
`hermes-voice-bridge.service` (`:8082`) не останавливался. `/health` — 200;
attach, WebSocket handshake с `hermes-gateway-v1`, `session.create` и
`prompt.submit` прошли; мост оставался подключён и ждал события хода.

Сравнить latency с Python-мостом не удалось: `llama.service` на CT106
(`192.168.250.102:8090`) не запущен (`inactive`, порт закрыт), поэтому
Hermes уходит в `APIConnectionError`/auto-recovery и не присылает
`message.complete` ни одному мосту. Для замера нужен поднятый llama; цифры
не подставлялись. Тестовый процесс остановлен, файлы из `/tmp` удалены.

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

## Проверка

```bash
curl -s http://192.168.250.106:8082/health
curl -sN -H 'Content-Type: application/json' \
  -d '{"text":"привет","session_key":"test"}' \
  http://192.168.250.106:8082/turn
```
