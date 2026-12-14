#!/bin/sh
# Keep llama-server in line with LLM_OFF_AT/LLM_ON_AT from /etc/orbita/llm.env.
# Run every minute by llama-schedule.timer, so a reboot or an edited schedule
# needs nothing else. Going off also restarts the agent: its memory of the day
# lives in RAM. For manual work: systemctl stop llama-schedule.timer.
set -eu

minutes() {
  case "$1" in
    [0-2][0-9]:[0-5][0-9]) ;;
    *) echo "bad time '$1', expected HH:MM" >&2; exit 1 ;;
  esac
  h=${1%:*}; m=${1#*:}
  echo $(( ${h#0} * 60 + ${m#0} ))
}

off=$(minutes "${LLM_OFF_AT:-00:00}")
on=$(minutes "${LLM_ON_AT:-00:00}")
now=$(minutes "${LLM_NOW:-$(TZ="${LLM_TZ:-Europe/Moscow}" date +%H:%M)}")

want=on
if [ "$off" -lt "$on" ]; then
  if [ "$now" -ge "$off" ] && [ "$now" -lt "$on" ]; then want=off; fi
elif [ "$off" -gt "$on" ]; then
  if [ "$now" -ge "$off" ] || [ "$now" -lt "$on" ]; then want=off; fi
fi

if [ "${1:-}" = "--print" ]; then echo "$want"; exit 0; fi

state=$(systemctl is-active llama-server.service || true)
case "$want:$state" in
  on:inactive|on:failed)
    echo "day: starting the model"
    systemctl start llama-server.service
    ;;
  off:active|off:activating)
    echo "night: stopping the model, forgetting the conversation"
    systemctl stop llama-server.service
    systemctl restart orbita-voice-agent.service
    ;;
esac
