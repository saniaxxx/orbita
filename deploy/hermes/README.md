# Hermes на CT110

Ядро колонки (D-42): Hermes Agent в CT110 `orbita-hermes` (`.115`) и
`orbita-hermes-bridge` `:8082`, к которому ходит адаптер (`AGENT_URL`).
Модель — llama.cpp на CT113 (`:8091`, ключ `LLM_API_KEY`).

## Установка

Сайт Hermes из сети стенда отдаёт 403, установщик берётся с GitHub:

```bash
curl -fsSL https://raw.githubusercontent.com/NousResearch/hermes-agent/main/scripts/install.sh -o install.sh
bash install.sh --skip-setup
```

Секреты — в `/root/.hermes/.env` (0600), не в репозитории:
`LLM_API_KEY` (из `/etc/orbita/llm-key.env` на CT113) и `SEARCH_MCP_TOKEN`
(`MCP_TOKEN` из `/etc/orbita/mcp.env` на CT111).

## Настройки

```bash
hermes config set model.default Nemotron-3.5-Bolt-E4B-Heretic
hermes config set model.provider custom
hermes config set model.base_url http://192.168.250.114:8091/v1
hermes config set model.api_key '${env:LLM_API_KEY}'
# Hermes не узнаёт контекст у llama и берёт 131072 из каталога; сжатие на 50%
# тогда начиналось бы только на переполнении.
hermes config set model.context_length 65536
hermes config set compression.threshold 0.25
hermes config set plugins.enabled '[]'
hermes config set updates.check false
# Побочные вызовы модели занимали единственный слот llama на 10–13 с.
hermes config set auxiliary.title_generation.enabled false
hermes config set auxiliary.title_generation.model_upgrade_enabled false
hermes config set auxiliary.background_review.enabled false
hermes config set memory.nudge_interval 0
```

В конец `config.yaml`:

```yaml
mcp_servers:
  search:
    url: http://192.168.250.105:8899/mcp
    headers:
      Authorization: "Bearer ${env:SEARCH_MCP_TOKEN}"
```

`SOUL.md` из этого каталога → `/root/.hermes/SOUL.md` (голосовой промт).

## Службы

```bash
hermes gateway install --system --run-as-user root --start-now
# Только инструмент поиска в сессиях шлюза:
mkdir -p /etc/systemd/system/hermes-gateway.service.d
printf '[Service]\nEnvironment=HERMES_TUI_TOOLSETS=search\nEnvironment=LANG=C.UTF-8\n' \
  > /etc/systemd/system/hermes-gateway.service.d/10-orbita.conf
install -m 0644 orbita-hermes-bridge.service /etc/systemd/system/
systemctl daemon-reload && systemctl enable --now orbita-hermes-bridge
```

Бинарник моста: `scripts/build-linux.sh orbita-hermes-bridge`,
`scripts/deploy.sh bridge`.

## Контекст

Адаптер даёт ключ разговора; после 4 ч тишины — новый
(`SESSION_IDLE_SECS=14400`). Мост держит `ключ → сессия Hermes` в памяти
(рестарт моста — новая сессия) и одно соединение со шлюзом. Внутри сессии
Hermes сжимает середину разговора, когда промт доходит до 25% контекста
(~16 тыс. токенов), последние 20 сообщений сохраняются. Ежедневного сброса нет.
