#!/usr/bin/env bash
# Install a locally built Linux binary into its container and restart the unit.
#
#   scripts/deploy.sh quasar|adapter|bridge|tv|asr|all
#   scripts/deploy.sh gpu-idle    # on the PVE host itself, not part of `all`
#   scripts/deploy.sh home-config # home.json + commands.json, restarts home-MCP and adapter
#
# Expects dist/linux/<package> from scripts/build-linux.sh. Stops the unit,
# replaces the binary, starts it and waits for /health.
set -euo pipefail
cd "$(dirname "$0")/.."

PVE=${PVE:-192.168.250.10}
what=${1:-all}

targets=()
case "$what" in
  quasar)  targets=("quasar") ;;
  adapter) targets=("adapter") ;;
  bridge)  targets=("bridge") ;;
  tv)      targets=("tv") ;;
  asr)     targets=("asr") ;;
  gpu-idle) targets=("gpu-idle") ;;
  home-config) targets=("home-config") ;;
  all)     targets=("quasar" "adapter" "bridge" "tv" "asr") ;;
  *) echo "usage: $0 quasar|adapter|bridge|tv|asr|gpu-idle|home-config|all" >&2; exit 2 ;;
esac

deploy_one() {
  local name=$1 ct=$2 package=$3 dest=$4 unit=$5 health=$6
  local binary="dist/linux/$package"
  [ -f "$binary" ] || { echo "missing $binary; run scripts/build-linux.sh" >&2; exit 1; }

  echo "deploying $package -> CT$ct:$dest"
  ssh -o ConnectTimeout=10 "root@$PVE" "pct exec $ct -- systemctl stop $unit"
  ssh -o ConnectTimeout=10 "root@$PVE" "pct push $ct /dev/stdin $dest" < "$binary"
  ssh -o ConnectTimeout=10 "root@$PVE" "pct exec $ct -- sh -c 'chmod 755 $dest; systemctl start $unit'"

  for _ in $(seq 1 30); do
    if ssh -o ConnectTimeout=10 "root@$PVE" "pct exec $ct -- curl -sf -m 2 $health" >/dev/null; then
      echo "$name healthy"
      return 0
    fi
    sleep 1
  done
  echo "$name did not become healthy; check: pct exec $ct -- journalctl -u $unit -n 50" >&2
  exit 1
}

deploy_gpu_idle() {
  local binary=dist/linux/orbita-gpu-idle unit=orbita-gpu-idle.service
  [ -f "$binary" ] || { echo "missing $binary; run scripts/build-linux.sh orbita-gpu-idle" >&2; exit 1; }
  echo "deploying orbita-gpu-idle -> PVE host"
  ssh -o ConnectTimeout=10 "root@$PVE" 'cat > /usr/local/bin/orbita-gpu-idle.new && chmod 755 /usr/local/bin/orbita-gpu-idle.new' < "$binary"
  ssh -o ConnectTimeout=10 "root@$PVE" "cat > /etc/systemd/system/$unit" < "deploy/systemd/$unit"
  ssh -o ConnectTimeout=10 "root@$PVE" "mv /usr/local/bin/orbita-gpu-idle.new /usr/local/bin/orbita-gpu-idle; systemctl daemon-reload; systemctl enable -q $unit; systemctl restart $unit; sleep 2; systemctl is-active $unit"
}

# Device catalogue and voice commands: no rebuild, a restart reads them. A
# broken file stops the adapter, so the health wait below catches it.
deploy_home_config() {
  for file in home.json commands.json; do
    ssh -o ConnectTimeout=10 "root@$PVE" "pct push 111 /dev/stdin /etc/orbita/$file.new" < "deploy/home/$file"
  done
  ssh -o ConnectTimeout=10 "root@$PVE" "pct exec 111 -- sh -c 'cd /etc/orbita && chmod 600 home.json.new commands.json.new && mv home.json.new home.json && mv commands.json.new commands.json && systemctl restart orbita-home-mcp orbita-station-adapter'"
  for _ in $(seq 1 30); do
    if ssh -o ConnectTimeout=10 "root@$PVE" "pct exec 111 -- curl -sf -m 2 http://127.0.0.1:8081/health" >/dev/null; then
      echo "home-config applied"
      return 0
    fi
    sleep 1
  done
  echo "adapter did not become healthy; check: pct exec 111 -- journalctl -u orbita-station-adapter -n 50" >&2
  exit 1
}

for target in "${targets[@]}"; do
  case "$target" in
    gpu-idle) deploy_gpu_idle ;;
    home-config) deploy_home_config ;;
    quasar)
      deploy_one quasar 111 orbita-quasar /usr/local/bin/orbita-quasar \
        orbita-quasar.service http://127.0.0.1:31121/health
      ;;
    adapter)
      deploy_one adapter 111 orbita-station-adapter /usr/local/bin/orbita-station-adapter \
        orbita-station-adapter.service http://127.0.0.1:8081/health
      ;;
    bridge)
      deploy_one bridge 110 orbita-hermes-bridge /usr/local/bin/orbita-hermes-bridge \
        orbita-hermes-bridge.service http://127.0.0.1:8082/health
      ;;
    tv)
      deploy_one tv 111 orbita-tv /usr/local/bin/orbita-tv \
        orbita-tv.service http://127.0.0.1:8898/health
      ;;
    asr)
      deploy_one asr 111 orbita-asr /usr/local/bin/orbita-asr \
        orbita-asr.service http://127.0.0.1:8006/health
      ;;
  esac
done
