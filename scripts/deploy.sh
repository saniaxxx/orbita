#!/usr/bin/env bash
# Install a locally built Linux binary into its container and restart the unit.
#
#   scripts/deploy.sh quasar|adapter|agent|tv|asr|all
#   scripts/deploy.sh gpu-idle    # on the PVE host itself, not part of `all`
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
  agent)   targets=("agent") ;;
  tv)      targets=("tv") ;;
  asr)     targets=("asr") ;;
  gpu-idle) targets=("gpu-idle") ;;
  all)     targets=("quasar" "adapter" "agent" "tv" "asr") ;;
  *) echo "usage: $0 quasar|adapter|agent|tv|asr|gpu-idle|all" >&2; exit 2 ;;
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

for target in "${targets[@]}"; do
  case "$target" in
    gpu-idle) deploy_gpu_idle ;;
    quasar)
      deploy_one quasar 111 orbita-quasar /usr/local/bin/orbita-quasar \
        orbita-quasar.service http://127.0.0.1:31121/health
      ;;
    adapter)
      deploy_one adapter 111 orbita-station-adapter /usr/local/bin/orbita-station-adapter \
        orbita-station-adapter.service http://127.0.0.1:8081/health
      ;;
    agent)
      deploy_one agent 113 orbita-voice-agent /usr/local/bin/orbita-voice-agent \
        orbita-voice-agent.service http://127.0.0.1:8083/health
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
