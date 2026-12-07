# llama-hermes power schedule (CT106)

Availability window: **07:00–22:00 Europe/Moscow**. Outside it the service is
stopped; the P4 drops from P0 (~25 W idle) to P8 (~7.5 W) about 45 s later.
That is ~17 W × 9 h = ~155 Wh/day.

The timers only manage `llama-hermes.service`; CT106 itself stays running, so
Hermes/ARP and the rest of the stack stay up.

## Install

```sh
install -m 0755 llama-hermes-warmup /usr/local/sbin/llama-hermes-warmup
install -m 0644 llama-hermes-on.service llama-hermes-on.timer \
  llama-hermes-off.service llama-hermes-off.timer llama-hermes-boot.service \
  /etc/systemd/system/
systemctl daemon-reload
systemctl disable llama-hermes.service   # boot is handled by llama-hermes-boot
systemctl enable --now llama-hermes-on.timer llama-hermes-off.timer \
  llama-hermes-boot.service
```

`llama-hermes-boot.service` starts the LLM on boot only between 07:00 and
22:00; outside the window it logs and leaves it off. The old
`llama-hermes.service` is disabled so it does not start by itself at 03:00.

## Warmup

`llama-hermes-warmup start` starts the service, waits for `/health`, sends a
short llama completion, then sends one real turn through the Hermes bridge to
warm the prompt cache. Both steps are logged to the journal as
`llama-schedule`.

## CT restarts

If CT106 (or CT110) was restarted, CT110 may keep a stale neighbour entry
for `192.168.250.102`; Hermes then hangs on the first turn (observed ~700 s).
Flush it from the PVE host after starting CT106:

```sh
pct exec 110 -- ip neigh del 192.168.250.102 dev eth0
pct exec 110 -- curl -s http://192.168.250.102:8090/health
```

## Checks

```sh
systemctl list-timers 'llama-hermes-*'
systemctl status llama-hermes-on.service llama-hermes-off.service
systemctl start llama-hermes-off.service   # manual dry run
journalctl -t llama-schedule -n 20 --no-pager
nvidia-smi --query-gpu=power.draw,clocks.current.graphics,pstate,memory.used --format=csv
```

Manual start/stop remains available at any time; the next timer just
converges to the schedule. A manual `systemctl start llama-hermes` at night
works until 07:00 only if you also stop it manually, because the off timer
only fires at 22:00.

## Rollback

```sh
systemctl disable --now llama-hermes-on.timer llama-hermes-off.timer \
  llama-hermes-boot.service
systemctl enable llama-hermes.service
systemctl start llama-hermes.service
rm -f /etc/systemd/system/llama-hermes-on.service \
  /etc/systemd/system/llama-hermes-on.timer \
  /etc/systemd/system/llama-hermes-off.service \
  /etc/systemd/system/llama-hermes-off.timer \
  /etc/systemd/system/llama-hermes-boot.service \
  /usr/local/sbin/llama-hermes-warmup
systemctl daemon-reload
```
