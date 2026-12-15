#!/bin/sh
# Forget yesterday's conversation at AGENT_RESET_AT (/etc/orbita/llm.env): it
# lives in the agent's RAM, so a restart is enough. Then read the system prompt
# into the model cache, so the first phrase of the day is warm.
# agent-reset.timer runs this every minute; --now resets at once.
set -eu
now=$(TZ="${AGENT_RESET_TZ:-Europe/Moscow}" date +%H:%M)
if [ "${1:-}" != "--now" ] && [ "$now" != "${AGENT_RESET_AT:-}" ]; then exit 0; fi
echo "forgetting the conversation"
systemctl restart orbita-voice-agent.service
exec /usr/local/bin/orbita-voice-agent measure --text Привет
