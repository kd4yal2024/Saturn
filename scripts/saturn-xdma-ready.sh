#!/usr/bin/env bash
set -euo pipefail

SATURN_XDMA_DOCTOR_PATH="${SATURN_XDMA_DOCTOR_PATH:-/usr/local/bin/saturn-xdma-doctor.sh}"
SATURN_XDMA_READY_TIMEOUT_SECONDS="${SATURN_XDMA_READY_TIMEOUT_SECONDS:-20}"
SATURN_XDMA_READY_POLL_SECONDS="${SATURN_XDMA_READY_POLL_SECONDS:-1}"

log() {
  printf '[saturn-xdma-ready] %s\n' "$*" >&2
}

if [[ ! -x "$SATURN_XDMA_DOCTOR_PATH" ]]; then
  log "doctor script not found/executable: ${SATURN_XDMA_DOCTOR_PATH}"
  exit 1
fi

if [[ ! "$SATURN_XDMA_READY_TIMEOUT_SECONDS" =~ ^[0-9]+$ ]] || (( SATURN_XDMA_READY_TIMEOUT_SECONDS < 1 )); then
  log "invalid SATURN_XDMA_READY_TIMEOUT_SECONDS=${SATURN_XDMA_READY_TIMEOUT_SECONDS}"
  exit 2
fi
if [[ ! "$SATURN_XDMA_READY_POLL_SECONDS" =~ ^[0-9]+$ ]] || (( SATURN_XDMA_READY_POLL_SECONDS < 1 )); then
  log "invalid SATURN_XDMA_READY_POLL_SECONDS=${SATURN_XDMA_READY_POLL_SECONDS}"
  exit 2
fi

last_stage="UNKNOWN"
deadline=$(( SECONDS + SATURN_XDMA_READY_TIMEOUT_SECONDS ))
doctor_args=(--skip-service-check --stage-only)
try_modprobe_sent=0

while (( SECONDS < deadline )); do
  args=("${doctor_args[@]}")
  if [[ "$try_modprobe_sent" -eq 0 && "$(id -u)" -eq 0 ]]; then
    args+=(--try-modprobe)
  fi
  remaining=$((deadline - SECONDS))
  (( remaining > 0 )) || break
  if ! stage="$(timeout -k 1s "${remaining}s" "$SATURN_XDMA_DOCTOR_PATH" "${args[@]}")"; then
    log "XDMA diagnosis failed or timed out."
    exit 1
  fi
  if [[ "$stage" != PCIE_ENDPOINT_MISSING && "$stage" != XDMA_MODULE_NOT_INSTALLED_FOR_KERNEL ]]; then
    try_modprobe_sent=1
  fi

  stage="${stage:-UNKNOWN}"
  last_stage="$stage"

  case "$stage" in
    XDMA_QUARANTINED|XDMA_BUILD_MISMATCH|XDMA_ENDPOINT_AMBIGUOUS|XDMA_MODPROBE_FAILED|XDMA_LOAD_PLAN_INVALID)
      log "Acquisition blocked ($stage)."
      exit 1
      ;;
    OK)
      log "XDMA path is ready."
      exit 0
      ;;
    XDMA_UDEV_SYMLINK_MISSING)
      # p2app opens /dev/xdma0_user directly, so the missing friendly symlink
      # does not block app startup.
      log "kernel XDMA node is ready; friendly udev symlink is still missing."
      exit 0
      ;;
  esac

  remaining=$((deadline - SECONDS))
  (( remaining > 0 )) || break
  sleep "$((remaining < SATURN_XDMA_READY_POLL_SECONDS ? remaining : SATURN_XDMA_READY_POLL_SECONDS))"
done

log "timed out waiting for XDMA readiness (last stage: ${last_stage})"
exit 1
