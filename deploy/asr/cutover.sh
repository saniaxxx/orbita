#!/usr/bin/env bash
# Cut ASR over from Python qsg-asr to Rust orbita-asr on :8006.
#
# Safe by default: it preflights the Rust binary on a spare port while qsg is
# still serving, backs up the qsg unit/config, and automatically rolls back if
# the new service fails health or the WebSocket smoke test.
#
# This script does not install the model or TEN VAD library; run
# install-model.sh and install-ten-vad.sh --check first.
#
# Usage:
#   sudo deploy/asr/cutover.sh [--backup DIR] [--preflight-port PORT]
#                             [--skip-model-hash] [--skip-ten-hash]
#
# Environment:
#   ASR_TEST_WAV   mono 16-bit 16 kHz WAV used for the WS speech check
#   ASR_TEST_TEXT  expected substring in the final transcript
#   VERIFY_WS      orbita-asr-verify binary (default /usr/local/bin/orbita-asr-verify)
#   MODEL_DIR      model directory (default /opt/orbita/models/gigaam-v4-onnx)
#   TEN_VAD_LIB    TEN VAD library path (default /opt/orbita/lib/libten_vad.so)
#   TEN_VAD_SHA256 expected TEN VAD library hash (pinned tarball only)
#   BACKUP_ROOT    backup directory prefix (default /root/backup-qsg-before-orbita-asr)
set -euo pipefail
IFS=$'\n\t'

readonly SCRIPT_DIR=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
readonly SERVICE=orbita-asr
readonly QSG=qsg-asr
readonly ASR_PORT=8006
readonly BIN=/usr/local/bin/orbita-asr
MODEL_DIR=${MODEL_DIR:-/opt/orbita/models/gigaam-v4-onnx}
TEN_VAD_LIB=${TEN_VAD_LIB:-/opt/orbita/lib/libten_vad.so}
readonly TEN_VAD_SHA256_DEFAULT=5abfe6bf6e9a4fcea6b440240f0a9a0f431ab5006e48a4e16465ebe681ffd90f
readonly BACKUP_ROOT=${BACKUP_ROOT:-/root/backup-qsg-before-orbita-asr}
readonly LAST_POINTER=/root/orbita-asr-cutover.last
readonly UNIT_SRC="$SCRIPT_DIR/systemd/orbita-asr.service"
readonly DROPIN_SRC="$SCRIPT_DIR/systemd/orbita-asr.service.d/10-ten-vad.conf"
readonly UNIT_DST=/etc/systemd/system/orbita-asr.service
readonly DROPIN_DIR=/etc/systemd/system/orbita-asr.service.d
readonly QSG_DROPIN_DIR=/etc/systemd/system/qsg-asr.service.d
readonly VERIFY_WS=${VERIFY_WS:-/usr/local/bin/orbita-asr-verify}

PREFLIGHT_PORT=8016
BACKUP_DIR=${BACKUP_DIR:-}
SKIP_MODEL_HASH=0
SKIP_TEN_HASH=0
PREFLIGHT_PID=
PREFLIGHT_LOG=
QSG_STOPPED=0
QSG_WAS_ACTIVE=unknown
QSG_WAS_ENABLED=unknown
ORBITA_PREEXISTING=0

log() { printf '[cutover] %s\n' "$*"; }
warn() { printf '[cutover] WARNING: %s\n' "$*" >&2; }
die() { printf '[cutover] ERROR: %s\n' "$*" >&2; exit 1; }

usage() {
  cat <<'EOF'
Usage: cutover.sh [--backup DIR] [--preflight-port PORT]
                  [--skip-model-hash] [--skip-ten-hash]

  --backup DIR         backup directory (default: reuse last, else create
                       /root/backup-qsg-before-orbita-asr-YYYYmmdd-HHMMSS)
  --preflight-port N   spare port for the Rust preflight (default 8016)
  --skip-model-hash    do not re-hash the GigaAM files
  --skip-ten-hash      do not re-hash libten_vad.so
EOF
}

while [ "$#" -gt 0 ]; do
  case "$1" in
    --backup)
      [ "$#" -ge 2 ] || die "--backup needs a value"
      BACKUP_DIR=$2; shift ;;
    --preflight-port)
      [ "$#" -ge 2 ] || die "--preflight-port needs a value"
      PREFLIGHT_PORT=$2; shift ;;
    --skip-model-hash) SKIP_MODEL_HASH=1 ;;
    --skip-ten-hash) SKIP_TEN_HASH=1 ;;
    -h|--help) usage; exit 0 ;;
    *) die "unknown argument: $1" ;;
  esac
  shift
done

[ "$(id -u)" -eq 0 ] || die "run as root"
for cmd in systemctl curl install sha256sum journalctl; do
  command -v "$cmd" >/dev/null 2>&1 || die "$cmd is required"
done
[ -x "$BIN" ] || die "$BIN is missing or not executable (build and install orbita-asr first)"
[ -f "$UNIT_SRC" ] || die "missing $UNIT_SRC"
[ -f "$DROPIN_SRC" ] || die "missing $DROPIN_SRC"
[ -x "$VERIFY_WS" ] || die "$VERIFY_WS not found (build with: cargo build --release -p orbita-asr --bin orbita-asr-verify --no-default-features)"

cleanup_preflight() {
  if [ -n "${PREFLIGHT_PID:-}" ] && kill -0 "$PREFLIGHT_PID" 2>/dev/null; then
    kill -TERM "$PREFLIGHT_PID" 2>/dev/null || true
    for _ in $(seq 1 20); do
      kill -0 "$PREFLIGHT_PID" 2>/dev/null || break
      sleep 0.25
    done
    kill -KILL "$PREFLIGHT_PID" 2>/dev/null || true
    wait "$PREFLIGHT_PID" 2>/dev/null || true
  fi
  PREFLIGHT_PID=
}
trap cleanup_preflight EXIT

sha256_of() {
  sha256sum "$1" | awk '{print $1}'
}

verify_model() {
  if [ "$SKIP_MODEL_HASH" -eq 1 ]; then
    log "model hash check skipped"
    return 0
  fi
  log "verifying model files in $MODEL_DIR"
  MODEL_DIR="$MODEL_DIR" "$SCRIPT_DIR/install-model.sh" --check >/dev/null \
    || die "model check failed; run $SCRIPT_DIR/install-model.sh"
  if [ "$MODEL_DIR" != "/opt/orbita/models/gigaam-v4-onnx" ]; then
    warn "MODEL_DIR=$MODEL_DIR differs from the unit's GIGAAM_MODEL_DIR; edit 10-ten-vad.conf"
  fi
}

verify_binary_features() {
  command -v strings >/dev/null 2>&1 || return 0
  local text
  text=$(strings "$BIN" 2>/dev/null || true)
  case "$text" in
    *VAD_ENERGY_GATE_RATIO*) ;;
    *) die "$BIN was built without the energy gate (VAD_ENERGY_GATE_RATIO is absent)" ;;
  esac
  case "$text" in
    *VAD_ENERGY_GATE_MAX_RMS*) ;;
    *) die "$BIN was built without the energy gate cap (VAD_ENERGY_GATE_MAX_RMS is absent)" ;;
  esac
  case "$text" in
    *TEN_VAD_LIB*) ;;
    *) die "$BIN was built without TEN VAD support (TEN_VAD_LIB is absent)" ;;
  esac
}

verify_ten() {
  if [ "$SKIP_TEN_HASH" -eq 1 ]; then
    log "TEN VAD hash check skipped"
    [ -f "$TEN_VAD_LIB" ] || die "$TEN_VAD_LIB is missing"
    return 0
  fi
  local expected=${TEN_VAD_SHA256:-$TEN_VAD_SHA256_DEFAULT}
  [ -f "$TEN_VAD_LIB" ] || die "$TEN_VAD_LIB is missing; run install-ten-vad.sh"
  local actual
  actual=$(sha256_of "$TEN_VAD_LIB")
  [ "$actual" = "$expected" ] \
    || die "TEN VAD hash mismatch at $TEN_VAD_LIB (expected $expected, got $actual)"
  log "TEN VAD library verified: $TEN_VAD_LIB"
  if command -v ldd >/dev/null 2>&1; then
    local missing
    missing=$(ldd "$TEN_VAD_LIB" 2>/dev/null | awk '/not found/ {print $1}' | sort -u | tr '\n' ' ' || true)
    [ -z "$missing" ] \
      || die "TEN VAD needs missing libraries: $missing (Debian: apt-get install libc++1)"
  fi
  if [ "$TEN_VAD_LIB" != "/opt/orbita/lib/libten_vad.so" ]; then
    warn "TEN_VAD_LIB=$TEN_VAD_LIB differs from the unit's TEN_VAD_LIB; edit 10-ten-vad.conf"
  fi
}

health_ok() {
  local json
  json=$(curl -fsS --max-time 2 "http://127.0.0.1:${ASR_PORT}/health" 2>/dev/null) || return 1
  grep -q '"status"[[:space:]]*:[[:space:]]*"ok"' <<< "$json" || return 1
  grep -q '"vad"[[:space:]]*:[[:space:]]*"ten"' <<< "$json" || return 1
}

health_ok_port() {
  local port=$1 json
  json=$(curl -fsS --max-time 2 "http://127.0.0.1:${port}/health" 2>/dev/null) || return 1
  grep -q '"status"[[:space:]]*:[[:space:]]*"ok"' <<< "$json" || return 1
  grep -q '"vad"[[:space:]]*:[[:space:]]*"ten"' <<< "$json"
}

port_listening() {
  local port=$1
  if command -v ss >/dev/null 2>&1; then
    ss -ltn 2>/dev/null | awk 'NR > 1 {print $4}' | grep -E "[:.]${port}$" >/dev/null
  else
    (exec 3<>"/dev/tcp/127.0.0.1/${port}") 2>/dev/null
  fi
}

wait_port_free() {
  local port=$1 i
  for ((i = 0; i < 60; i++)); do
    port_listening "$port" || return 0
    sleep 0.5
  done
  return 1
}

wait_health() {
  local port=$1 i
  for ((i = 0; i < 180; i++)); do
    if [ "$port" = "$ASR_PORT" ]; then
      health_ok && return 0
    else
      health_ok_port "$port" && return 0
    fi
    systemctl is-active --quiet "$SERVICE" || return 1
    sleep 0.5
  done
  return 1
}

load_unit_env() {
  local file line
  for file in "$@"; do
    [ -f "$file" ] || continue
    while IFS= read -r line; do
      case "$line" in
        Environment=*) line=${line#Environment=}; export "$line" ;;
      esac
    done < "$file"
  done
}

run_ws_check() {
  local port=$1 label=$2
  local args=(--url "ws://127.0.0.1:${port}/" --connect-timeout 10)
  if [ -n "${ASR_TEST_WAV:-}" ]; then
    args+=(--wav "$ASR_TEST_WAV" --final-timeout 20)
    if [ -n "${ASR_TEST_TEXT:-}" ]; then
      args+=(--expect "$ASR_TEST_TEXT")
    fi
    log "$label: WebSocket speech check with $ASR_TEST_WAV"
  else
    args+=(--silence-seconds 1 --allow-no-transcript)
    warn "$label: ASR_TEST_WAV is not set; only the WS handshake/config is checked"
  fi
  "$VERIFY_WS" "${args[@]}"
}

backup_qsg() {
  if [ -n "$BACKUP_DIR" ] && [ -d "$BACKUP_DIR" ]; then
    log "reusing backup $BACKUP_DIR"
    return 0
  fi
  if [ -z "$BACKUP_DIR" ] && [ -f "$LAST_POINTER" ]; then
    local previous
    previous=$(cat "$LAST_POINTER")
    if [ -n "$previous" ] && [ -d "$previous" ]; then
      BACKUP_DIR=$previous
      log "reusing backup $BACKUP_DIR (from $LAST_POINTER)"
      return 0
    fi
  fi
  if [ -z "$BACKUP_DIR" ]; then
    BACKUP_DIR="${BACKUP_ROOT}-$(date +%Y%m%d-%H%M%S)"
  fi
  install -d -m 0700 "$BACKUP_DIR" "$BACKUP_DIR/files"

  QSG_WAS_ACTIVE=$(systemctl is-active "$QSG" 2>/dev/null || true)
  QSG_WAS_ENABLED=$(systemctl is-enabled "$QSG" 2>/dev/null || true)
  [ -n "$QSG_WAS_ACTIVE" ] || QSG_WAS_ACTIVE=inactive
  [ -n "$QSG_WAS_ENABLED" ] || QSG_WAS_ENABLED=disabled

  systemctl cat "$QSG" > "$BACKUP_DIR/qsg-asr.systemctl-cat.txt" 2>/dev/null || true
  systemctl show "$QSG" -p FragmentPath -p DropInPaths -p EnvironmentFiles \
    -p ExecStart -p WorkingDirectory -p User > "$BACKUP_DIR/qsg-asr.show.txt" 2>/dev/null || true

  local paths=()
  local p
  for p in /etc/systemd/system/qsg-asr.service \
           /run/systemd/system/qsg-asr.service \
           /usr/lib/systemd/system/qsg-asr.service \
           /lib/systemd/system/qsg-asr.service \
           "$QSG_DROPIN_DIR" \
           /run/systemd/system/qsg-asr.service.d \
           /usr/lib/systemd/system/qsg-asr.service.d \
           /lib/systemd/system/qsg-asr.service.d \
           /etc/default/qsg-asr \
           /opt/qsg/.env; do
    [ -e "$p" ] && paths+=("$p")
  done
  if [ "${#paths[@]}" -gt 0 ]; then
    cp -a --parents "${paths[@]}" "$BACKUP_DIR/files/"
  fi

  # EnvironmentFile= targets are part of the qsg configuration. Read them from
  # the drop-ins and from any qsg unit file that exists on this host.
  while IFS= read -r p; do
    p=${p#-}
    [ -n "$p" ] || continue
    if [ -e "$p" ]; then
      cp -a --parents "$p" "$BACKUP_DIR/files/"
    fi
  done < <(
    {
      grep -h '^EnvironmentFile=' "$QSG_DROPIN_DIR"/*.conf 2>/dev/null || true
      grep -h '^EnvironmentFile=' \
        /etc/systemd/system/qsg-asr.service \
        /run/systemd/system/qsg-asr.service \
        /usr/lib/systemd/system/qsg-asr.service \
        /lib/systemd/system/qsg-asr.service 2>/dev/null || true
    } | sed 's/^EnvironmentFile=//'
  )

  ORBITA_PREEXISTING=0
  if [ -e "$UNIT_DST" ] || [ -d "$DROPIN_DIR" ]; then
    ORBITA_PREEXISTING=1
    local existing=()
    [ -e "$UNIT_DST" ] && existing+=("$UNIT_DST")
    [ -d "$DROPIN_DIR" ] && existing+=("$DROPIN_DIR")
    cp -a --parents "${existing[@]}" "$BACKUP_DIR/files/"
  fi

  cat > "$BACKUP_DIR/state.env" <<EOF
QSG_WAS_ACTIVE=$QSG_WAS_ACTIVE
QSG_WAS_ENABLED=$QSG_WAS_ENABLED
ORBITA_PREEXISTING=$ORBITA_PREEXISTING
BACKUP_CREATED_AT=$(date -Is)
EOF
  chmod 0600 "$BACKUP_DIR/state.env"
  printf '%s\n' "$BACKUP_DIR" > "$LAST_POINTER"
  chmod 0600 "$LAST_POINTER"
  log "backup written to $BACKUP_DIR"
}

check_extra_dropins() {
  local extra
  extra=$(find "$DROPIN_DIR" -maxdepth 1 -type f -name '*.conf' \
            ! -name '10-ten-vad.conf' ! -name '90-energy-fallback.conf' -print 2>/dev/null || true)
  if [ -n "$extra" ]; then
    warn "extra orbita-asr drop-ins found (they may override VAD):"
    printf '%s\n' "$extra" >&2
    if [ "${ALLOW_EXTRA_DROPINS:-0}" != "1" ]; then
      die "refusing to start with unknown drop-ins; set ALLOW_EXTRA_DROPINS=1 to accept"
    fi
  fi
}

install_units() {
  install -d -m 0755 /opt/orbita/asr "$DROPIN_DIR"
  install -m 0644 "$SCRIPT_DIR/README.md" /opt/orbita/asr/README.md || return 1
  # Remove the optional emergency energy drop-in so VAD=ten wins.
  rm -f "$DROPIN_DIR/90-energy-fallback.conf"
  install -m 0644 "$UNIT_SRC" "$UNIT_DST.tmp" || return 1
  mv -f "$UNIT_DST.tmp" "$UNIT_DST" || return 1
  install -m 0644 "$DROPIN_SRC" "$DROPIN_DIR/10-ten-vad.conf.tmp" || return 1
  mv -f "$DROPIN_DIR/10-ten-vad.conf.tmp" "$DROPIN_DIR/10-ten-vad.conf" || return 1
  return 0
}

rollback_now() {
  local reason=$1
  warn "$reason"
  if [ "$QSG_STOPPED" -eq 1 ]; then
    warn "rolling back to $QSG"
    bash "$SCRIPT_DIR/rollback.sh" --backup "$BACKUP_DIR" --quiet \
      || warn "automatic rollback failed; run rollback.sh manually"
  fi
  exit 1
}

# ---- 1. prerequisites -----------------------------------------------------
verify_model
verify_ten
verify_binary_features
check_extra_dropins

# Idempotent rerun: service already active and healthy.
if systemctl is-active --quiet "$SERVICE" && health_ok; then
  log "$SERVICE is already active and healthy on :$ASR_PORT"
  backup_qsg
  install_units || die "failed to install unit files"
  systemctl daemon-reload
  systemctl restart "$SERVICE"
  if ! wait_health "$ASR_PORT"; then
    QSG_STOPPED=1
    rollback_now "$SERVICE did not become healthy after restart"
  fi
  if ! run_ws_check "$ASR_PORT" "already-cut-over"; then
    QSG_STOPPED=1
    rollback_now "WebSocket check failed on the already-cut-over service"
  fi
  if ! systemctl disable "$QSG" >/dev/null 2>&1; then
    warn "could not disable $QSG; check 'systemctl is-enabled $QSG' before the next boot"
  fi
  log "already cut over; verification passed"
  exit 0
fi

# ---- 2. preflight on a spare port, qsg untouched --------------------------
port_listening "$PREFLIGHT_PORT" \
  && die "preflight port $PREFLIGHT_PORT is already in use; choose --preflight-port"
load_unit_env "$UNIT_SRC" "$DROPIN_SRC"
export PORT="$PREFLIGHT_PORT"

PREFLIGHT_LOG=$(mktemp /tmp/orbita-asr-preflight.XXXXXX.log)
log "preflight: starting $BIN on :$PREFLIGHT_PORT (qsg stays on :$ASR_PORT)"
"$BIN" >"$PREFLIGHT_LOG" 2>&1 &
PREFLIGHT_PID=$!

preflight_ok=0
for _ in $(seq 1 180); do
  if health_ok_port "$PREFLIGHT_PORT"; then preflight_ok=1; break; fi
  if ! kill -0 "$PREFLIGHT_PID" 2>/dev/null; then break; fi
  sleep 0.5
done
if [ "$preflight_ok" -ne 1 ]; then
  echo "----- preflight log -----" >&2
  tail -n 80 "$PREFLIGHT_LOG" >&2 || true
  cleanup_preflight
  die "preflight failed: no healthy VAD=ten service on :$PREFLIGHT_PORT (TEN VAD port/energy gate may not be merged yet)"
fi
log "preflight health OK: $(curl -fsS "http://127.0.0.1:${PREFLIGHT_PORT}/health")"

set +e
run_ws_check "$PREFLIGHT_PORT" "preflight"
ws_rc=$?
set -e
if [ "$ws_rc" -ne 0 ]; then
  echo "----- preflight log -----" >&2
  tail -n 80 "$PREFLIGHT_LOG" >&2 || true
  cleanup_preflight
  die "preflight WebSocket check failed"
fi
cleanup_preflight
rm -f "$PREFLIGHT_LOG"
PREFLIGHT_LOG=

# ---- 3. backup and stop qsg ----------------------------------------------
backup_qsg
log "stopping $QSG"
systemctl stop "$QSG" || true
QSG_STOPPED=1
if ! wait_port_free "$ASR_PORT"; then
  rollback_now "port $ASR_PORT is still occupied after stopping $QSG"
fi

# ---- 4. install and start the Rust service --------------------------------
install_units || rollback_now "failed to install $SERVICE unit files"
systemctl daemon-reload
systemctl enable "$SERVICE" >/dev/null || rollback_now "failed to enable $SERVICE"
log "starting $SERVICE"
if ! systemctl restart "$SERVICE"; then
  journalctl -u "$SERVICE" -n 80 --no-pager >&2 || true
  rollback_now "failed to start $SERVICE"
fi
if ! wait_health "$ASR_PORT"; then
  journalctl -u "$SERVICE" -n 80 --no-pager >&2 || true
  rollback_now "$SERVICE did not become healthy on :$ASR_PORT"
fi
log "health OK: $(curl -fsS "http://127.0.0.1:${ASR_PORT}/health")"

if ! run_ws_check "$ASR_PORT" "cutover"; then
  journalctl -u "$SERVICE" -n 80 --no-pager >&2 || true
  rollback_now "WebSocket check failed after cutover"
fi

systemctl stop "$QSG" >/dev/null 2>&1 || true
if ! systemctl disable "$QSG" >/dev/null 2>&1; then
  warn "could not disable $QSG; check 'systemctl is-enabled $QSG' before the next boot"
fi

cat <<EOF

[cutover] DONE
  service:  $SERVICE (enabled, active on :$ASR_PORT)
  qsg:      stopped and disabled; unit files kept for rollback
  backup:   $BACKUP_DIR
  rollback: sudo $SCRIPT_DIR/rollback.sh

Next: run the L4 checks in CUTOVER-CHECKLIST.md (live station voice), watch
journalctl -u $SERVICE -f, and keep the backup until L4 passes.
EOF
