#!/usr/bin/env bash
set -euo pipefail

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
HELPER="$REPO_ROOT/update_manager/scripts/saturn-radio-backend-switch-root.sh"
INSTALLER="$REPO_ROOT/update_manager/install_saturn_go_nginx.sh"
TMP_DIR="$(mktemp -d)"
trap 'rm -rf "$TMP_DIR"' EXIT

mkdir -p "$TMP_DIR/bin" "$TMP_DIR/systemd" "$TMP_DIR/state" "$TMP_DIR/run" \
  "$TMP_DIR/mock"

cat >"$TMP_DIR/bin/systemctl" <<'EOF'
#!/usr/bin/env bash
set -euo pipefail

service_state() {
  printf '%s/%s.active' "$MOCK_STATE" "$1"
}

service_enabled_state() {
  printf '%s/%s.enabled' "$MOCK_STATE" "$1"
}

backend_from_dropin() {
  if [[ -f "$MOCK_BRIDGE_DROPIN" ]]; then
    sed -n 's/^Environment=SATURN_BRIDGE_RADIO_BACKEND=//p' \
      "$MOCK_BRIDGE_DROPIN" | tail -n 1
  else
    printf 'p2\n'
  fi
}

case "${1:-}" in
  is-active)
    shift
    [[ "${1:-}" == "--quiet" ]] && shift
    [[ -f "$(service_state "$1")" ]]
    ;;
  is-enabled)
    shift
    [[ "${1:-}" == "--quiet" ]] && shift
    [[ -f "$(service_enabled_state "$1")" ]]
    ;;
  show)
    if [[ "${2:-}" == "--property=MainPID" ]]; then
      if [[ -f "$(service_state "$4")" || -f "$MOCK_STATE/stale-pid" ]]; then
        printf '424242\n'
      else
        printf '0\n'
      fi
    elif [[ "${2:-}" == "--property=ActiveState" ]]; then
      [[ ! -f "$MOCK_STATE/unknown-status" ]] || exit 1
      if [[ -f "$(service_state "$4")" ]]; then
        echo active
      else
        echo inactive
      fi
    else
      printf 'SATURN_BRIDGE_RADIO_BACKEND=%s\n' "$(backend_from_dropin)"
    fi
    ;;
  stop)
    service="$2"
    if [[ "$service" == "p2app.service" && -f "$MOCK_STATE/refuse-p2-stop" ]]; then
      exit 0
    fi
    rm -f "$(service_state "$service")"
    printf 'stop %s\n' "$service" >>"$MOCK_STATE/calls"
    ;;
  start)
    service="$2"
    if [[ "$service" == "saturn-bridge.service" && -f "$MOCK_STATE/fail-bridge-once" ]]; then
      rm -f "$MOCK_STATE/fail-bridge-once"
      printf 'failed-start %s\n' "$service" >>"$MOCK_STATE/calls"
      exit 1
    fi
    if [[ "$service" == "p2app.service" && -f "$MOCK_STATE/fail-p2-once" ]]; then
      rm -f "$MOCK_STATE/fail-p2-once"
      printf 'failed-start %s\n' "$service" >>"$MOCK_STATE/calls"
      exit 1
    fi
    : >"$(service_state "$service")"
    if [[ "$service" == "saturn-bridge.service" \
      && "$(backend_from_dropin)" == "xdma" \
      && ! -f "$MOCK_STATE/suppress-xdma-ready" ]]; then
      mkdir -p "$(dirname "$MOCK_XDMA_READY_FILE")"
      printf '{"schema_version":1,"updated_at_ms":%s,"source":"saturn-bridge","backend":"xdma","status":"ready","rf_safe":true,"error":null,"metrics":{"dma_reads":8,"iq_pairs":2048,"tx_capable":true}}\n' \
        "$(date +%s%3N)" >"$MOCK_XDMA_READY_FILE"
      if [[ -f "$MOCK_STATE/shared-ready-kind" ]]; then
        python3 - "$MOCK_XDMA_READY_FILE" "$MOCK_STATE/shared-ready-kind" <<'PY'
import json,sys,time
kind=open(sys.argv[2]).read().strip()
value={'schema_version':1,'updated_at_ms':int(time.time()*1000),'source':'saturn-bridge',
       'backend':'xdma','status':'review-only','tx_owner':'shared','rf_safe':None,
       'rf_qualified':False,'phase':'shared-ready-off',
       'metrics':{'pid':424242,'source_pin':'a'*64},
       'shared_host':{'schema':'shared-owner-v1','clean_idle':True,'receive_ready':True,'rx_frames':8,'rx_iq_pairs':2048}}
if kind=='wrong-pid':value['metrics']['pid']=424243
if kind=='fault':value['shared_host']['clean_idle']=False
if kind=='keyed':value['phase']='shared-keyed'
if kind=='stale':value['updated_at_ms']-=10000
if kind=='no-rx':value['shared_host']['rx_frames']=0
if kind=='unknown-schema':value['shared_host']['schema']='unknown'
with open(sys.argv[1],'w') as f:json.dump(value,f)
PY
      fi
    fi
    printf 'start %s\n' "$service" >>"$MOCK_STATE/calls"
    ;;
  enable)
    service="$2"
    : >"$(service_enabled_state "$service")"
    printf 'enable %s\n' "$service" >>"$MOCK_STATE/calls"
    ;;
  disable)
    service="$2"
    rm -f "$(service_enabled_state "$service")"
    printf 'disable %s\n' "$service" >>"$MOCK_STATE/calls"
    ;;
  daemon-reload)
    printf 'daemon-reload\n' >>"$MOCK_STATE/calls"
    ;;
  *)
    printf 'unexpected systemctl command: %s\n' "$*" >&2
    exit 1
    ;;
esac
EOF
chmod 0755 "$TMP_DIR/bin/systemctl"

write_config() {
  local xdma_enabled="$1"
  cat >"$TMP_DIR/config" <<EOF
XDMA_OPERATIONAL_ENABLED="$xdma_enabled"
STATE_FILE="$TMP_DIR/state/radio-backend.json"
TRANSACTION_FILE="$TMP_DIR/run/transaction.json"
LOCK_FILE="$TMP_DIR/run/radio.lock"
SYSTEMD_ROOT="$TMP_DIR/systemd"
BRIDGE_SERVICE="saturn-bridge.service"
P2APP_SERVICE="p2app.service"
BRIDGE_DROPIN_NAME="20-radio-backend.conf"
READY_TIMEOUT_SECONDS="1"
XDMA_READY_FILE="$TMP_DIR/run/xdma-ready.json"
STATE_GROUP="$(id -gn)"
EOF
}

run_helper() {
  env \
    PATH="$TMP_DIR/bin:/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin" \
    MOCK_STATE="$TMP_DIR/mock" \
    MOCK_BRIDGE_DROPIN="$TMP_DIR/systemd/saturn-bridge.service.d/20-radio-backend.conf" \
    MOCK_XDMA_READY_FILE="$TMP_DIR/run/xdma-ready.json" \
    SATURN_RADIO_BACKEND_CONFIG="$TMP_DIR/config" \
    SATURN_RADIO_BACKEND_TEST_MODE=1 \
    "$HELPER" "$@"
}

reset_fixture() {
  rm -rf "$TMP_DIR/systemd" "$TMP_DIR/state" "$TMP_DIR/run" "$TMP_DIR/mock"
  mkdir -p "$TMP_DIR/systemd" "$TMP_DIR/state" "$TMP_DIR/run" "$TMP_DIR/mock"
  : >"$TMP_DIR/mock/p2app.service.active"
  : >"$TMP_DIR/mock/saturn-bridge.service.active"
  : >"$TMP_DIR/mock/p2app.service.enabled"
  : >"$TMP_DIR/mock/saturn-bridge.service.enabled"
  : >"$TMP_DIR/mock/calls"
  write_config "$1"
}

assert_state_backend() {
  local expected="$1"
  python3 - "$TMP_DIR/state/radio-backend.json" "$expected" <<'PY'
import json
import sys

with open(sys.argv[1], encoding="utf-8") as handle:
    state = json.load(handle)
assert state["requested"] == sys.argv[2], state
assert state["active"] == sys.argv[2], state
assert state["status"] == "ready", state
PY
}

# Status is read-only and defaults safely to P2.
reset_fixture 0
run_helper status >"$TMP_DIR/status.json"
python3 - "$TMP_DIR/status.json" <<'PY'
import json
import sys

with open(sys.argv[1], encoding="utf-8") as handle:
    status = json.load(handle)
assert status["selected"] == "p2", status
assert status["requested"] == "p2", status
assert status["runtime"] == "p2", status
assert status["transaction_status"] == "idle", status
assert status["mutual_exclusion_ok"] is True, status
assert status["xdma_operational_enabled"] is False, status
PY
[[ ! -s "$TMP_DIR/mock/calls" ]]

# Production-default XDMA gating occurs before any service or state mutation.
if run_helper switch xdma >"$TMP_DIR/gated.log" 2>&1; then
  printf 'probe-only XDMA backend was incorrectly activated\n' >&2
  exit 1
fi
[[ ! -e "$TMP_DIR/state/radio-backend.json" ]]
[[ ! -e "$TMP_DIR/run/transaction.json" ]]
[[ ! -s "$TMP_DIR/mock/calls" ]]
[[ -f "$TMP_DIR/mock/p2app.service.active" ]]
[[ -f "$TMP_DIR/mock/saturn-bridge.service.active" ]]

# P2 transaction persists after P2app is ready and the browser bridge is
# stopped and disabled for the next boot.
run_helper switch p2 >/dev/null
assert_state_backend p2
grep -Fq 'Environment=SATURN_BRIDGE_RADIO_BACKEND=p2' \
  "$TMP_DIR/systemd/saturn-bridge.service.d/20-radio-backend.conf"
if grep -Fq 'Conflicts=p2app.service' \
  "$TMP_DIR/systemd/saturn-bridge.service.d/20-radio-backend.conf"; then
  printf 'P2 backend retained the XDMA-only systemd conflict\n' >&2
  exit 1
fi
[[ -f "$TMP_DIR/mock/p2app.service.active" ]]
[[ ! -f "$TMP_DIR/mock/saturn-bridge.service.active" ]]
[[ -f "$TMP_DIR/mock/p2app.service.enabled" ]]
[[ ! -f "$TMP_DIR/mock/saturn-bridge.service.enabled" ]]
[[ ! -e "$TMP_DIR/run/transaction.json" ]]

# In P2 mode the browser bridge can be stopped and started without touching
# P2app, so Thetis remains connected to the radio owner.
run_helper stop bridge >/dev/null
[[ -f "$TMP_DIR/mock/p2app.service.active" ]]
[[ ! -f "$TMP_DIR/mock/saturn-bridge.service.active" ]]
run_helper status >"$TMP_DIR/p2-bridge-stopped-status.json"
python3 - "$TMP_DIR/p2-bridge-stopped-status.json" <<'PY'
import json
import sys

with open(sys.argv[1], encoding="utf-8") as handle:
    status = json.load(handle)
assert status["selected"] == "p2", status
assert status["operational_status"] == "ready", status
assert status["services"] == {"p2app": "active", "saturn_bridge": "inactive"}, status
PY
run_helper start bridge >/dev/null
[[ -f "$TMP_DIR/mock/p2app.service.active" ]]
[[ -f "$TMP_DIR/mock/saturn-bridge.service.active" ]]
assert_state_backend p2

# Fixture-enabled XDMA proves exclusive ownership and persistence.
reset_fixture 1
run_helper switch xdma >/dev/null
assert_state_backend xdma
grep -Fq 'Environment=SATURN_BRIDGE_RADIO_BACKEND=xdma' \
  "$TMP_DIR/systemd/saturn-bridge.service.d/20-radio-backend.conf"
grep -Fq 'Conflicts=p2app.service' \
  "$TMP_DIR/systemd/saturn-bridge.service.d/20-radio-backend.conf"
grep -Fq 'ExecStartPre=/usr/local/bin/saturn-xdma-ready.sh' \
  "$TMP_DIR/systemd/saturn-bridge.service.d/20-radio-backend.conf"
[[ ! -f "$TMP_DIR/mock/p2app.service.active" ]]
[[ -f "$TMP_DIR/mock/saturn-bridge.service.active" ]]
[[ ! -f "$TMP_DIR/mock/p2app.service.enabled" ]]
[[ -f "$TMP_DIR/mock/saturn-bridge.service.enabled" ]]

# In XDMA mode Saturn Bridge is the radio owner, so its dedicated control uses
# the complete stopped-state and readiness transaction.
run_helper stop bridge >/dev/null
[[ ! -f "$TMP_DIR/mock/p2app.service.active" ]]
[[ ! -f "$TMP_DIR/mock/saturn-bridge.service.active" ]]
run_helper status >"$TMP_DIR/xdma-bridge-stopped-status.json"
python3 - "$TMP_DIR/xdma-bridge-stopped-status.json" <<'PY'
import json
import sys

with open(sys.argv[1], encoding="utf-8") as handle:
    status = json.load(handle)
assert status["selected"] == "xdma", status
assert status["persisted_status"] == "stopped", status
assert status["operational_status"] == "stopped", status
PY
run_helper start bridge >/dev/null
assert_state_backend xdma
[[ ! -f "$TMP_DIR/mock/p2app.service.active" ]]
[[ -f "$TMP_DIR/mock/saturn-bridge.service.active" ]]

# The same test-gated transaction returns ownership cleanly to P2.
run_helper switch p2 >/dev/null
assert_state_backend p2
grep -Fq 'Environment=SATURN_BRIDGE_RADIO_BACKEND=p2' \
  "$TMP_DIR/systemd/saturn-bridge.service.d/20-radio-backend.conf"
if grep -Fq 'Conflicts=p2app.service' \
  "$TMP_DIR/systemd/saturn-bridge.service.d/20-radio-backend.conf"; then
  printf 'P2 round trip retained the XDMA-only systemd conflict\n' >&2
  exit 1
fi
[[ -f "$TMP_DIR/mock/p2app.service.active" ]]
[[ ! -f "$TMP_DIR/mock/saturn-bridge.service.active" ]]
[[ -f "$TMP_DIR/mock/p2app.service.enabled" ]]
[[ ! -f "$TMP_DIR/mock/saturn-bridge.service.enabled" ]]
[[ ! -e "$TMP_DIR/run/transaction.json" ]]

# A bridge that starts but never proves a fresh RX stream is rolled back.
reset_fixture 1
run_helper switch p2 >/dev/null
cp "$TMP_DIR/state/radio-backend.json" "$TMP_DIR/original-state"
: >"$TMP_DIR/mock/suppress-xdma-ready"
if run_helper switch xdma >"$TMP_DIR/readiness-rollback.log" 2>&1; then
  printf 'missing direct XDMA readiness was incorrectly accepted\n' >&2
  exit 1
fi
cmp "$TMP_DIR/original-state" "$TMP_DIR/state/radio-backend.json"
[[ -f "$TMP_DIR/mock/p2app.service.active" ]]
[[ ! -f "$TMP_DIR/mock/saturn-bridge.service.active" ]]
[[ ! -e "$TMP_DIR/run/transaction.json" ]]

# A bridge start failure restores the prior service, drop-in, and state.
reset_fixture 1
printf 'healthy\n' >"$TMP_DIR/mock/shared-ready-kind"
run_helper switch p2 >/dev/null
run_helper switch xdma >/dev/null
assert_state_backend xdma
run_helper switch p2 >/dev/null
run_helper start xdma >/dev/null
assert_state_backend xdma
python3 - "$TMP_DIR/run/xdma-ready.json" <<'PY'
import json,sys
d=json.load(open(sys.argv[1]))
assert d['status']=='review-only' and d['rf_safe'] is None and d['rf_qualified'] is False
PY

for failure in wrong-pid fault keyed stale no-rx unknown-schema; do
  reset_fixture 1
  run_helper switch p2 >/dev/null
  cp "$TMP_DIR/state/radio-backend.json" "$TMP_DIR/original-state"
  printf '%s\n' "$failure" >"$TMP_DIR/mock/shared-ready-kind"
  if run_helper switch xdma >"$TMP_DIR/shared-$failure.log" 2>&1; then
    printf 'invalid shared readiness accepted: %s\n' "$failure" >&2
    exit 1
  fi
  cmp "$TMP_DIR/original-state" "$TMP_DIR/state/radio-backend.json"
  [[ -f "$TMP_DIR/mock/p2app.service.active" ]]
  [[ ! -f "$TMP_DIR/mock/saturn-bridge.service.active" ]]
done

reset_fixture 1
mkdir -p "$TMP_DIR/systemd/saturn-bridge.service.d"
printf '%s\n' \
  '[Service]' \
  'Environment=SATURN_BRIDGE_RADIO_BACKEND=p2' \
  >"$TMP_DIR/systemd/saturn-bridge.service.d/20-radio-backend.conf"
run_helper switch p2 >/dev/null
cp "$TMP_DIR/systemd/saturn-bridge.service.d/20-radio-backend.conf" \
  "$TMP_DIR/original-dropin"
cp "$TMP_DIR/state/radio-backend.json" "$TMP_DIR/original-state"
: >"$TMP_DIR/mock/fail-bridge-once"
if run_helper switch xdma >"$TMP_DIR/rollback.log" 2>&1; then
  printf 'failed bridge start was incorrectly accepted\n' >&2
  exit 1
fi
cmp "$TMP_DIR/original-dropin" \
  "$TMP_DIR/systemd/saturn-bridge.service.d/20-radio-backend.conf"
cmp "$TMP_DIR/original-state" "$TMP_DIR/state/radio-backend.json"
[[ -f "$TMP_DIR/mock/p2app.service.active" ]]
[[ ! -f "$TMP_DIR/mock/saturn-bridge.service.active" ]]
[[ ! -e "$TMP_DIR/run/transaction.json" ]]

# A failed return from XDMA to P2 restores exclusive XDMA ownership.
reset_fixture 1
run_helper switch xdma >/dev/null
cp "$TMP_DIR/systemd/saturn-bridge.service.d/20-radio-backend.conf" \
  "$TMP_DIR/original-dropin"
cp "$TMP_DIR/state/radio-backend.json" "$TMP_DIR/original-state"
: >"$TMP_DIR/mock/fail-p2-once"
if run_helper switch p2 >"$TMP_DIR/p2-rollback.log" 2>&1; then
  printf 'failed P2 return was incorrectly accepted\n' >&2
  exit 1
fi
cmp "$TMP_DIR/original-dropin" \
  "$TMP_DIR/systemd/saturn-bridge.service.d/20-radio-backend.conf"
cmp "$TMP_DIR/original-state" "$TMP_DIR/state/radio-backend.json"
[[ ! -f "$TMP_DIR/mock/p2app.service.active" ]]
[[ -f "$TMP_DIR/mock/saturn-bridge.service.active" ]]
[[ ! -e "$TMP_DIR/run/transaction.json" ]]

# A P2 service that remains active blocks XDMA ownership and rolls back.
reset_fixture 1
run_helper switch p2 >/dev/null
cp "$TMP_DIR/state/radio-backend.json" "$TMP_DIR/original-state"
: >"$TMP_DIR/mock/refuse-p2-stop"
if run_helper switch xdma >"$TMP_DIR/exclusion.log" 2>&1; then
  printf 'concurrent P2 and XDMA ownership was incorrectly accepted\n' >&2
  exit 1
fi
cmp "$TMP_DIR/original-state" "$TMP_DIR/state/radio-backend.json"
[[ -f "$TMP_DIR/mock/p2app.service.active" ]]
[[ ! -f "$TMP_DIR/mock/saturn-bridge.service.active" ]]
[[ ! -e "$TMP_DIR/run/transaction.json" ]]

# Never start another owner when systemd cannot confirm the old reader exited.
for failure in stale-pid unknown-status; do
  reset_fixture 1
  run_helper switch xdma >/dev/null
  : >"$TMP_DIR/mock/calls"
  : >"$TMP_DIR/mock/$failure"
  if run_helper switch p2 >"$TMP_DIR/$failure.log" 2>&1; then
    printf 'unresolved shutdown accepted: %s\n' "$failure" >&2
    exit 1
  fi
  [[ -f "$TMP_DIR/run/transaction.json" ]]
  if run_helper start p2 >>"$TMP_DIR/$failure.log" 2>&1 || grep -q '^start ' "$TMP_DIR/mock/calls"; then
    printf 'restart permitted during unresolved shutdown: %s\n' "$failure" >&2
    exit 1
  fi
done

# Test mode normally skips the owner guard. Use the real dispatch logic with
# its production checks enabled only after validating the isolated test paths.
check_guard_dispatch() (
  reset_fixture 1
  sed -e '/^  validate_configuration$/a\  TEST_MODE=0' \
      -e "s|^ISOLATED_PROFILE=.*|ISOLATED_PROFILE=\"\$MOCK_STATE/profile\"|" \
      "$HELPER" >"$TMP_DIR/bin/broker"
  HELPER="$TMP_DIR/bin/broker"
  cat >"$TMP_DIR/bin/saturn-radio-owner-guard.py" <<'EOF'
#!/usr/bin/env bash
set -eu
case "$1" in
  status) echo guarded-status ;;
  legacy-check)
    # A different open file description must be unable to take the lock.
    if flock -n "$MOCK_STATE/../run/radio.lock" true; then
      echo 'owner guard ran outside the radio lock' >&2
      exit 1
    fi
    echo legacy-check >>"$MOCK_STATE/guard-calls"
    exit 74
    ;;
  *) exit 1 ;;
esac
EOF
  chmod 0755 "$HELPER" "$TMP_DIR/bin/saturn-radio-owner-guard.py"
  : >"$TMP_DIR/mock/guard-calls"
  ln -s missing-profile "$TMP_DIR/mock/profile"
  [[ "$(run_helper status)" == guarded-status ]]
  if run_helper switch xdma >"$TMP_DIR/isolated.log" 2>&1; then
    echo 'switch accepted despite isolated ownership' >&2
    exit 1
  fi
  grep -Fq 'guarded by an isolated ownership profile' "$TMP_DIR/isolated.log"
  rm "$TMP_DIR/mock/profile"
  : >"$TMP_DIR/run/transaction.json"
  if run_helper start p2 >"$TMP_DIR/blocked.log" 2>&1; then
    echo 'start accepted during unresolved ownership transaction' >&2
    exit 1
  fi
  grep -Fq 'Previous ownership transaction unresolved' "$TMP_DIR/blocked.log"
  [[ ! -s "$TMP_DIR/mock/guard-calls" ]]
  rm "$TMP_DIR/run/transaction.json"
  for owner in p2 xdma; do
    if run_helper switch "$owner"; then
      echo "switch to $owner ignored the guard refusal" >&2
      exit 1
    else
      [[ $? == 74 ]]
    fi
  done
  [[ "$(cat "$TMP_DIR/mock/guard-calls")" == $'legacy-check\nlegacy-check' ]]
  [[ ! -s "$TMP_DIR/mock/calls" && ! -e "$TMP_DIR/run/transaction.json" ]]
  [[ ! -e "$TMP_DIR/state/radio-backend.json" ]]
)
check_guard_dispatch

grep -Fq "\"\$SOURCE_DIR/scripts/saturn-radio-owner-guard.py\"" "$INSTALLER"
grep -Fq "\"\$SOURCE_DIR/scripts/\$SATURN_RADIO_BACKEND_SWITCH_NAME\"" "$INSTALLER"
grep -Fq "\${PRIVILEGED_SCRIPTS_DIR}/\${SATURN_RADIO_BACKEND_SWITCH_NAME} status" \
  "$INSTALLER"
grep -Fq "\${PRIVILEGED_SCRIPTS_DIR}/\${SATURN_RADIO_BACKEND_SWITCH_NAME} switch p2" \
  "$INSTALLER"
grep -Fq "\${PRIVILEGED_SCRIPTS_DIR}/\${SATURN_RADIO_BACKEND_SWITCH_NAME} switch xdma" \
  "$INSTALLER"
grep -Fq "\${PRIVILEGED_SCRIPTS_DIR}/\${SATURN_RADIO_BACKEND_SWITCH_NAME} start bridge" \
  "$INSTALLER"
grep -Fq "\${PRIVILEGED_SCRIPTS_DIR}/\${SATURN_RADIO_BACKEND_SWITCH_NAME} stop bridge" \
  "$INSTALLER"
if grep -Fq 'After=network-online.target p2app.service' \
  "$REPO_ROOT/update_manager/scripts/install-saturn-bridge.sh"; then
  printf 'bridge base unit still carries an implicit P2 dependency\n' >&2
  exit 1
fi
grep -Fq 'RuntimeDirectory=saturn-bridge' \
  "$REPO_ROOT/update_manager/scripts/install-saturn-bridge.sh"
grep -Fq 'SATURN_BRIDGE_XDMA_READY_PATH=/run/saturn-bridge/xdma-ready.json' \
  "$REPO_ROOT/update_manager/scripts/install-saturn-bridge.sh"
grep -Fq 'capture_selected_backend' \
  "$REPO_ROOT/update_manager/scripts/install-saturn-bridge.sh"
grep -Fq "switch \"\$SATURN_BRIDGE_PRESERVED_BACKEND\"" \
  "$REPO_ROOT/update_manager/scripts/install-saturn-bridge.sh"
grep -Fq 'LimitRTPRIO=22' \
  "$REPO_ROOT/update_manager/scripts/install-saturn-bridge.sh"
grep -Fq 'LimitMEMLOCK=16M' \
  "$REPO_ROOT/update_manager/scripts/install-saturn-bridge.sh"
grep -Fq 'verify_service_contract' \
  "$REPO_ROOT/update_manager/scripts/install-saturn-bridge.sh"

printf 'Saturn radio backend transaction tests passed\n'
