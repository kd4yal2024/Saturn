#!/usr/bin/env bash
# fix-xdma.sh
# Direct maintenance only. The broker must have ended acquisition before
# activation. The stage-only path leaves the loaded module and owners alone.
# Usage:
#   sudo bash /home/pi/github/Saturn/scripts/fix-xdma.sh
#   sudo bash /home/pi/github/Saturn/scripts/fix-xdma.sh --stage-kernel <kernel-release>
# Author: Jerry DeLong, KD4YAL

set -euo pipefail

# shellcheck source=scripts/saturn-xdma-verify.sh
source "$(dirname "${BASH_SOURCE[0]}")/saturn-xdma-verify.sh"
STAGE_ONLY=0
TARGET_KERNELS=()
LOCK_FD=""
ROLLBACK_DIR=""
TRANSACTION_KERNEL=""

RED=$'\033[0;31m'; GRN=$'\033[0;32m'; YLW=$'\033[0;33m'; CYA=$'\033[0;36m'; NC=$'\033[0m'
info(){ printf "${CYA}[INFO]${NC} %s\n" "$*"; }
ok()  { printf "${GRN}[ OK ]${NC} %s\n" "$*"; }
warn(){ printf "${YLW}[WARN]${NC} %s\n" "$*"; }
die(){
  local rc=1
  printf "${RED}[ERR ] %s${NC}\n" "$*" >&2
  exit "$rc"
}
have(){ command -v "$1" >/dev/null 2>&1; }

usage(){
  cat <<'EOF'
Usage:
  sudo bash /home/pi/github/Saturn/scripts/fix-xdma.sh
  sudo bash /home/pi/github/Saturn/scripts/fix-xdma.sh --stage-kernel <kernel-release>

Options:
  Direct activation requires both services inactive and an approved maintenance window.
  --stage-kernel <kernel-release>  Build/install XDMA only for the named kernel
                                   without stopping p2app, unloading xdma, or
                                   touching the live running system.
  -h, --help                       Show this help text.
EOF
}

parse_args(){
  while [[ $# -gt 0 ]]; do
    case "$1" in
      --stage-kernel)
        [[ $# -ge 2 ]] || die "--stage-kernel requires a kernel release argument"
        [[ -n "${2:-}" ]] || die "--stage-kernel requires a non-empty kernel release argument"
        [[ "${2}" =~ ^[0-9][A-Za-z0-9._+-]*$ ]] || die "--stage-kernel: invalid release format: ${2}"
        STAGE_ONLY=1
        TARGET_KERNELS+=("$2")
        shift 2
        ;;
      -h|--help)
        usage
        exit 0
        ;;
      *)
        die "Unknown argument: $1"
        ;;
    esac
  done
}

need_root(){ [[ $(id -u) -eq 0 ]] || die "Please run as root (sudo)."; }

resolve_user_home(){
  if [[ -n "${SUDO_USER:-}" && "${SUDO_USER}" != "root" ]]; then
    getent passwd "${SUDO_USER}" | cut -d: -f6
  else
    getent passwd "pi" | cut -d: -f6 || echo "${HOME}"
  fi
}

resolve_driver_dir(){
  local uh d
  if [[ -n "${SATURN_DRIVER_DIR:-}" ]]; then
    d="${SATURN_DRIVER_DIR}"
  elif [[ -n "${SATURN_REPO_DIR:-}" ]]; then
    d="${SATURN_REPO_DIR}/linuxdriver/xdma"
  else
    uh="$(resolve_user_home)"
    d="${uh}/github/Saturn/linuxdriver/xdma"
  fi
  [[ -d "$d" ]] || die "Driver directory not found: $d"
  printf "%s" "$d"
}

resolve_build_user(){
  local u
  if [[ -n "${SATURN_BUILD_USER:-}" ]]; then
    u="${SATURN_BUILD_USER}"
  elif [[ -n "${SUDO_USER:-}" && "${SUDO_USER}" != "root" ]]; then
    u="${SUDO_USER}"
  elif [[ -n "${SATURN_USER:-}" ]]; then
    u="${SATURN_USER}"
  else
    u="pi"
  fi

  getent passwd "${u}" >/dev/null 2>&1 || die "Build user not found: ${u}"
  printf "%s" "${u}"
}

resolve_build_home(){
  local user="$1"
  getent passwd "${user}" | cut -d: -f6
}

resolve_doctor_script(){
  local uh d
  if [[ -n "${SATURN_XDMA_DOCTOR_SCRIPT:-}" ]]; then
    d="${SATURN_XDMA_DOCTOR_SCRIPT}"
  elif [[ -n "${SATURN_REPO_DIR:-}" ]]; then
    d="${SATURN_REPO_DIR}/scripts/saturn-xdma-doctor.sh"
  else
    uh="$(resolve_user_home)"
    d="${uh}/github/Saturn/scripts/saturn-xdma-doctor.sh"
  fi
  printf "%s" "$d"
}

kernel_flavor(){
  local krel="$1"
  printf "%s" "${krel#*+rpt-}"
}

latest_installed_kernel(){
  local flavor="${1:-}"
  find /lib/modules -mindepth 1 -maxdepth 1 -type d -printf '%f\n' 2>/dev/null | \
    { if [[ -n "$flavor" ]]; then grep -F "+rpt-${flavor}" || true; else cat; fi; } | \
    sort -V | tail -n1
}

build_dir_for_kernel(){
  local krel="$1"
  local modules_build="/lib/modules/${krel}/build"
  local headers_dir="/usr/src/linux-headers-${krel}"
  if [[ -d "$modules_build" ]]; then
    printf "%s" "$modules_build"
  elif [[ -d "$headers_dir" ]]; then
    printf "%s" "$headers_dir"
  else
    printf "%s" "$modules_build"
  fi
}

module_updates_dir_for_kernel(){
  local krel="$1"
  printf "/lib/modules/%s/updates" "$krel"
}

repair_kernel_header_links(){
  local krel="$1"
  local modules_dir="/lib/modules/${krel}"
  local build_link="${modules_dir}/build"
  local source_link="${modules_dir}/source"
  local headers_dir="/usr/src/linux-headers-${krel}"
  local common_dir="/usr/src/linux-headers-${krel%-rpi*}-common-rpi"

  [[ -d "$modules_dir" ]] || return 0

  if [[ -d "$headers_dir" && ! -d "$build_link" ]]; then
    ln -sfn "../../../src/linux-headers-${krel}" "$build_link"
    ok "Repaired kernel build link for ${krel}."
  fi

  if [[ -d "$common_dir" && ! -d "$source_link" ]]; then
    ln -sfn "../../../src/$(basename "$common_dir")" "$source_link"
    ok "Repaired kernel source link for ${krel}."
  fi
}

ensure_headers(){
  local krel="$1" kbuild meta_pkg headers_dir
  headers_dir="/usr/src/linux-headers-${krel}"
  repair_kernel_header_links "$krel"
  kbuild="$(build_dir_for_kernel "$krel")"
  meta_pkg="linux-headers-$(kernel_flavor "$krel")"
  if [[ ! -d "$kbuild" ]]; then
    warn "Kernel headers for ${krel} not found. Installing…"
    apt-get update -y || die "apt update failed"
    if apt-cache show "linux-headers-${krel}" >/dev/null 2>&1; then
      apt-get install -y "linux-headers-${krel}" || die "linux-headers-${krel} install failed"
    elif apt-cache show "${meta_pkg}" >/dev/null 2>&1; then
      apt-get install -y "${meta_pkg}" || die "${meta_pkg} install failed"
    elif apt-cache show raspberrypi-kernel-headers >/dev/null 2>&1; then
      apt-get install -y raspberrypi-kernel-headers || die "raspberrypi-kernel-headers install failed"
    else
      die "No suitable kernel header package found for ${krel}"
    fi
    repair_kernel_header_links "$krel"
    kbuild="$(build_dir_for_kernel "$krel")"
    if [[ ! -d "$kbuild" && -d "$headers_dir" ]]; then
      kbuild="$headers_dir"
    fi
    [[ -d "$kbuild" ]] || die "Headers still missing after install."
  fi
  ok "Kernel headers present for ${krel}."
}

warn_if_newer_kernel_installed(){
  local running_krel latest_krel running_flavor
  running_krel="$(uname -r)"
  running_flavor="$(kernel_flavor "$running_krel")"
  latest_krel="$(latest_installed_kernel "$running_flavor")"
  [[ -n "$latest_krel" ]] || return 0
  [[ "$latest_krel" == "$running_krel" ]] && return 0

  warn "A newer kernel is installed (${latest_krel}) than the one currently running (${running_krel})."
  warn "XDMA will be built for the running kernel now and pre-staged for ${latest_krel} so it is ready after reboot."
}

target_kernels(){
  if [[ ${#TARGET_KERNELS[@]} -gt 0 ]]; then
    printf "%s\n" "${TARGET_KERNELS[@]}"
    return 0
  fi

  local running_krel latest_krel running_flavor
  running_krel="$(uname -r)"
  running_flavor="$(kernel_flavor "$running_krel")"
  latest_krel="$(latest_installed_kernel "$running_flavor")"

  printf "%s\n" "$running_krel"
  if [[ -n "$latest_krel" && "$latest_krel" != "$running_krel" ]]; then
    printf "%s\n" "$latest_krel"
  fi
}

build_for_kernel(){
  local krel="$1" driver_dir="$2" xdma_inc="$3" kbuild
  kbuild="$(build_dir_for_kernel "$krel")"

  info "Cleaning previous build for ${krel}…"
  run_make_as_build_user -C "${kbuild}" M="${driver_dir}" clean

  info "Building xdma.ko for ${krel}…"
  run_make_as_build_user -C "${kbuild}" M="${driver_dir}" \
    KCFLAGS="-I${xdma_inc} -Wno-empty-body -Wno-missing-prototypes -Wno-missing-declarations" \
    KBUILD_VERBOSE=0 \
    modules

}

install_built_for_kernel(){
  local krel="$1" driver_dir="$2" kbuild
  kbuild="$(build_dir_for_kernel "$krel")"

  check_direct_target "$krel"
  snapshot_direct_module "$krel"
  info "Installing module for ${krel}…"
  run_make -C "${kbuild}" M="${driver_dir}" INSTALL_MOD_DIR=updates DEPMOD=/bin/true modules_install
  normalize_installed_module_owner "${krel}"

  info "Running depmod for ${krel}…"
  depmod "${krel}"
  xdma_verify_selection "$krel" "$driver_dir/xdma.ko" || die "Direct selection verification failed"
}

build_and_install_for_kernel(){
  local krel="$1" driver_dir="$2" xdma_inc="$3"
  build_for_kernel "$krel" "$driver_dir" "$xdma_inc"
  install_built_for_kernel "$krel" "$driver_dir"
  commit_direct_module
}

# Emits logs to STDERR, returns include dir on STDOUT
ensure_xdma_header(){
  local driver_dir="$1"
  local sys_inc_dir="/usr/local/include/xdma"
  local sys_hdr="${sys_inc_dir}/libxdma_api.h"
  local repo_hdr
  repo_hdr="$(dirname "$driver_dir")/include/libxdma_api.h"
  [[ -f "$repo_hdr" ]] || die "Pinned repository header is missing: $repo_hdr"
  mkdir -p "$sys_inc_dir"
  install -m 0644 -o root -g root "$repo_hdr" "$sys_hdr"
  ok "Staged repository header: ${repo_hdr}" >&2
  printf "%s" "$sys_inc_dir"
}

run_make(){
  # Quiet the XVC_FLAGS and System.map chatter; set VERBOSE=1 to see everything.
  if [[ "${VERBOSE:-0}" == "1" ]]; then
    make "$@"
  else
    env MAKEFLAGS="${MAKEFLAGS:-} -s" make "$@" 2>&1 | \
      awk '!/Makefile:[0-9]+: XVC_FLAGS: \./ && !/Warning: modules_install: missing '\''System.map'\'' file\. Skipping depmod\./ { print }'
  fi
}

run_make_as_build_user(){
  local user="${BUILD_USER:-root}" home="${BUILD_HOME:-/root}"

  if [[ "$user" == "root" ]]; then
    run_make "$@"
    return
  fi

  if [[ "${VERBOSE:-0}" == "1" ]]; then
    runuser -u "$user" -- \
      env HOME="$home" USER="$user" LOGNAME="$user" PATH="$PATH" \
      make "$@"
  else
    runuser -u "$user" -- \
      env HOME="$home" USER="$user" LOGNAME="$user" PATH="$PATH" MAKEFLAGS="${MAKEFLAGS:-} -s" \
      make "$@" 2>&1 | \
      awk '!/Makefile:[0-9]+: XVC_FLAGS: \./ && !/Warning: modules_install: missing '\''System.map'\'' file\. Skipping depmod\./ { print }'
  fi
}

acquire_build_lock(){
  local lock_file="${SATURN_XDMA_BUILD_LOCK:-/var/lock/saturn-xdma-build.lock}"

  have flock || die "Missing flock"
  exec {LOCK_FD}>>"$lock_file"
  flock -w 60 "$LOCK_FD" || die "Another XDMA build holds the lock"
  info "Acquired XDMA build lock: ${lock_file}"
}

normalize_installed_module_owner(){
  local krel="$1" dir module
  dir="$(module_updates_dir_for_kernel "$krel")"
  for module in "$dir"/xdma.ko{,.xz,.gz,.zst}; do
    [[ ! -f "$module" ]] || chown root:root "$module"
  done
}

check_direct_target(){
  local krel="$1" dir selected
  xdma_supported_kernel "$krel" || die "Saturn XDMA requires Linux 5.18 or later"
  dir="$(module_updates_dir_for_kernel "$krel")"
  selected="$(modinfo -k "$krel" -n xdma 2>/dev/null || true)"
  if [[ -n "$selected" && ! "$(dirname "$selected")" -ef "$dir" ]]; then
    die "Another installer owns $selected. Use its update procedure."
  fi
  if compgen -G "$dir/dkms/xdma.ko*" >/dev/null || compgen -G "$dir/saturn-direct-trial/xdma.ko*" >/dev/null; then
    die "Competing trial or DKMS module for $krel. Resolve selection before direct maintenance."
  fi
}

acquire_radio_lock(){
  local dir=/run/lock/saturn-maintenance mode
  [[ -d "$dir" && ! -L "$dir" && "$(stat -c %u "$dir")" == 0 && ! -L "$dir/radio.lock" ]] ||
    die "Cannot verify the broker lock directory"
  mode="$(stat -c %a "$dir")"
  (( (8#$mode & 8#022) == 0 )) || die "Unsafe broker lock directory"
  exec {radio_fd}>>"$dir/radio.lock"
  flock -w 30 "$radio_fd" || die "Radio maintenance already in progress"
}

require_inactive_owners(){
  local service state
  for service in p2app.service saturn-bridge.service; do
    state="$(systemctl show -p ActiveState --value "$service")" ||
      die "Cannot verify $service"
    [[ "$state" == inactive ]] || die "$service is $state. End acquisition through the broker before direct maintenance."
  done
}

snapshot_direct_module(){
  local krel="$1" dir module
  dir="$(module_updates_dir_for_kernel "$krel")"
  ROLLBACK_DIR="$(mktemp -d /var/tmp/saturn-xdma-rollback.XXXXXX)"
  chmod 0700 "$ROLLBACK_DIR"
  for module in "$dir"/xdma.ko{,.xz,.zst,.gz}; do
    [[ ! -L "$module" ]] || die "Refusing a symlinked direct module"
    [[ ! -f "$module" ]] || cp -a "$module" "$ROLLBACK_DIR/"
  done
  TRANSACTION_KERNEL="$krel"
  trap rollback_on_error EXIT
  info "Saved direct XDMA files in $ROLLBACK_DIR"
}

rollback_on_error(){
  local rc="$?" dir module
  trap - EXIT
  dir="$(module_updates_dir_for_kernel "$TRANSACTION_KERNEL")"
  warn "Install failed. Preserving the backup in $ROLLBACK_DIR. No service will be started."
  # Never unload a possibly busy module on a failure path. Restore only the
  # direct files this transaction owns. Leave other kernels and DKMS intact.
  for module in "$dir"/xdma.ko{,.xz,.zst,.gz}; do
    if [[ -f "$ROLLBACK_DIR/${module##*/}" ]]; then
      cp -af "$ROLLBACK_DIR/${module##*/}" "$module" || warn "Restore failed for $module"
    else
      rm -f "$module" || warn "Cleanup failed for $module"
    fi
  done
  depmod "$TRANSACTION_KERNEL" || warn "Could not refresh the module index"
  warn "Verify the running and selected builds before any further activation."
  exit "$rc"
}

commit_direct_module(){
  trap - EXIT
  rm -rf "$ROLLBACK_DIR"
  ROLLBACK_DIR=""
}

activate_direct_module(){
  local kernel="$1" driver_dir="$2" selected stage
  acquire_radio_lock
  require_inactive_owners
  [[ -x "$DOCTOR_SCRIPT" ]] || die "Missing XDMA doctor"
  check_direct_target "$kernel"
  if [[ -d /sys/module/xdma ]]; then
    selected="$(modinfo -k "$kernel" -n xdma)"
    xdma_verify_loaded "$selected" || die "Cannot verify the previous module"
    [[ "$(< /sys/module/xdma/refcnt)" == 0 ]] || die "XDMA has outstanding references"
    stage="$("$DOCTOR_SCRIPT" --stage-only --skip-service-check)"
    [[ "$stage" == OK || "$stage" == XDMA_UDEV_SYMLINK_MISSING ]] ||
      die "Prior XDMA state unresolved ($stage)"
    modprobe -r xdma || die "XDMA removal failed. Direct module files unchanged."
  fi
  [[ ! -d /sys/module/xdma ]] || die "XDMA remains loaded"
  require_inactive_owners
  install_built_for_kernel "$kernel" "$driver_dir"
  require_inactive_owners
  modprobe xdma || die "XDMA activation failed"
  xdma_verify_loaded "$driver_dir/xdma.ko" || die "Loaded build identity mismatch"
  stage="$("$DOCTOR_SCRIPT" --stage-only --skip-service-check)"
  [[ "$stage" == OK || "$stage" == XDMA_UDEV_SYMLINK_MISSING ]] ||
    die "XDMA activation unresolved ($stage)"
  commit_direct_module
  ok "XDMA activated. Acquisition remains stopped pending broker handoff."
}

main(){
  parse_args "$@"
  need_root
  acquire_build_lock
  if (( ! STAGE_ONLY )); then
    warn_if_newer_kernel_installed
  fi

  local driver_dir running_krel
  local -a kernels=()
  driver_dir="$(resolve_driver_dir)"
  running_krel="$(uname -r)"
  BUILD_USER="$(resolve_build_user)"
  BUILD_HOME="$(resolve_build_home "${BUILD_USER}")"
  DOCTOR_SCRIPT="$(resolve_doctor_script)"

  info "Running kernel: ${running_krel}"
  info "Driver: ${driver_dir}"
  info "Building module as: ${BUILD_USER}"

  # Ensure API header
  local xdma_inc; xdma_inc="$(ensure_xdma_header "${driver_dir}")"
  info "Using include dir: ${xdma_inc}"

  local krel
  mapfile -t kernels < <(target_kernels)
  for krel in "${kernels[@]}"; do
    [[ -n "$krel" ]] || continue
    check_direct_target "$krel"
    ensure_headers "$krel"
  done

  if (( STAGE_ONLY )); then
    info "Stage-only mode: building/staging XDMA without touching the live module or service."
    cd "${driver_dir}"
    for krel in "${kernels[@]}"; do
      [[ -n "$krel" ]] || continue
      build_and_install_for_kernel "$krel" "${driver_dir}" "${xdma_inc}"
    done
    ok "XDMA staged for kernel(s): ${TARGET_KERNELS[*]}"
    return 0
  fi

  # Pre-stage non-running kernels without interrupting the active radio. Build
  # the running-kernel artifact last so it remains ready for the short swap.
  cd "${driver_dir}"
  for krel in "${kernels[@]}"; do
    [[ -n "$krel" && "$krel" != "$running_krel" ]] || continue
    build_and_install_for_kernel "$krel" "${driver_dir}" "${xdma_inc}"
  done
  build_for_kernel "$running_krel" "${driver_dir}" "${xdma_inc}"

  activate_direct_module "$running_krel" "$driver_dir"
}

main "$@"
