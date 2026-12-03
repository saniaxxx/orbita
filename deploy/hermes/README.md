# Hermes native voice bridge

`hermes-voice-bridge` — единственный клиент Hermes gateway для станции. Он
держит нативные JSON-RPC-сессии Hermes (`session.create` / `session.resume`,
`prompt.submit`, `message.delta`, `message.complete`) и отдаёт адаптеру
построчный NDJSON `POST /turn`. OpenAI-совместимый
`/v1/chat/completions` не используется.

## Установка в CT110

```bash
install -d /opt/hermes-bridge
install -m 755 voice_bridge.py /opt/hermes-bridge/voice_bridge.py
install -m 644 hermes-voice-bridge.service /etc/systemd/system/
apt-get install -y python3-websockets
systemctl daemon-reload
systemctl enable --now hermes-voice-bridge.service
```

Gateway ставится отдельным сервисом:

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

## Проверка

```bash
curl -s http://192.168.250.106:8082/health
curl -sN -H 'Content-Type: application/json' \
  -d '{"text":"привет","session_key":"test"}' \
  http://192.168.250.106:8082/turn
```
