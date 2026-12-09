# Strata power schedule (CT112)

Availability window: **07:00–22:00 Europe/Moscow**. Outside it `strata-host`
is stopped and the P4 drops to P8 (~7.5 W) until the morning start.

The timers manage only `strata-host.service`; CT112 itself stays up, so the
voice agent, MCP and the rest of the stack keep running (free-speech turns
fail while the model is down, deterministic commands still work).

## Install (inside CT112)

```sh
install -m 0755 strata-wait-ready strata-boot /usr/local/sbin/
install -m 0644 strata-host-on.service strata-host-on.timer \
  strata-host-off.service strata-host-off.timer strata-host-boot.service \
  /etc/systemd/system/
systemctl daemon-reload
systemctl disable strata-host.service
systemctl enable --now strata-host-on.timer strata-host-off.timer \
  strata-host-boot.service
```

`strata-host-boot.service` starts the model on boot only between 07:00 and
22:00. `strata-host.service` is disabled so it does not start by itself at
03:00.

## Checks

```sh
systemctl list-timers 'strata-host-*'
systemctl status strata-host-on.service strata-host-off.service
journalctl -t strata-schedule -n 20 --no-pager
curl -s http://127.0.0.1:8091/v1/models | head -c 80
```

Manual start/stop stays available; the next timer converges to the schedule.
