#!/usr/bin/env bash
# uninstall_saturn_go_nginx.sh
# Remove Saturn Rust + NGINX deployment created by install_saturn_go_nginx.sh.
#
# Usage:
#   sudo bash uninstall_saturn_go_nginx.sh [--purge] [--no-purge] [--keep-auth] [--remove-auth] [--remove-packages] [--dry-run] [--yes]

set -euo pipefail

PURGE=0
# The default nginx password file can serve other sites on the same host.
# Removing Saturn's site must not delete those sites' credentials.
KEEP_AUTH=1
REMOVE_PACKAGES=0
DRY_RUN=0
ASSUME_YES=0

for arg in "$@"; do
  case "$arg" in
    --purge) PURGE=1 ;;
    --no-purge) PURGE=0 ;;
    --keep-auth) KEEP_AUTH=1 ;;
    --remove-auth) KEEP_AUTH=0 ;;
    --remove-packages) REMOVE_PACKAGES=1 ;;
    --dry-run) DRY_RUN=1 ;;
    --yes) ASSUME_YES=1 ;;
    *) echo "[ERROR] Unknown argument: $arg" >&2; exit 1 ;;
  esac
done

ROOT_PREFIX=""
if [[ -n "${SATURN_UNINSTALL_TEST_ROOT:-}" ]]; then
  if (( EUID == 0 )); then
    echo "[ERROR] Root execution refuses the uninstall test-root override." >&2
    exit 1
  fi
  [[ "$SATURN_UNINSTALL_TEST_ROOT" == /* && "$SATURN_UNINSTALL_TEST_ROOT" != "/" && -d "$SATURN_UNINSTALL_TEST_ROOT" && ! -L "$SATURN_UNINSTALL_TEST_ROOT" ]] \
    || { echo "[ERROR] Test root must be a real absolute directory." >&2; exit 1; }
  ROOT_PREFIX="$(realpath -e -- "$SATURN_UNINSTALL_TEST_ROOT")"
  [[ "$ROOT_PREFIX" == "$SATURN_UNINSTALL_TEST_ROOT" && "$(stat -c '%u' "$ROOT_PREFIX")" == "$EUID" ]] \
    || { echo "[ERROR] Test root must be canonical and owned by the caller." >&2; exit 1; }
  for fixture_command in systemctl pgrep nginx apt-get; do
    [[ -f "$ROOT_PREFIX/bin/$fixture_command" && -x "$ROOT_PREFIX/bin/$fixture_command" && ! -L "$ROOT_PREFIX/bin/$fixture_command" ]] \
      || { echo "[ERROR] Missing isolated command fixture: $fixture_command" >&2; exit 1; }
  done
  export PATH="$ROOT_PREFIX/bin:/usr/sbin:/usr/bin:/sbin:/bin"
elif (( EUID != 0 )); then
  echo "[ERROR] Run as root (sudo)." >&2
  exit 1
else
  export PATH="/usr/sbin:/usr/bin:/sbin:/bin"
fi

SYSTEMD_SERVICE="$ROOT_PREFIX/etc/systemd/system/saturn-go.service"
BRIDGE_SERVICE="$ROOT_PREFIX/etc/systemd/system/saturn-bridge.service"
WATCHDOG_SERVICE="$ROOT_PREFIX/etc/systemd/system/saturn-go-watchdog.service"
WATCHDOG_TIMER="$ROOT_PREFIX/etc/systemd/system/saturn-go-watchdog.timer"
FFTW_WISDOM_SERVICE="$ROOT_PREFIX/etc/systemd/system/saturn-fftw-wisdom.service"
FFTW_WISDOM_TIMER="$ROOT_PREFIX/etc/systemd/system/saturn-fftw-wisdom.timer"
NGINX_SITE_AVAILABLE="$ROOT_PREFIX/etc/nginx/sites-available/saturn"
NGINX_SITE_ENABLED="$ROOT_PREFIX/etc/nginx/sites-enabled/saturn"
NGINX_SSE_MAP="$ROOT_PREFIX/etc/nginx/conf.d/saturn_sse_map.conf"
BASIC_AUTH_FILE="$ROOT_PREFIX/etc/nginx/.htpasswd"
SATURN_ROOT="$ROOT_PREFIX/opt/saturn-go"
WEB_ROOT="$ROOT_PREFIX/var/lib/saturn-web"
WATCHDOG_SCRIPT_NEW="$ROOT_PREFIX/usr/local/lib/saturn-go/saturn-health-watchdog.sh"
WATCHDOG_SCRIPT_OLD="$ROOT_PREFIX/opt/saturn-go/scripts/saturn-health-watchdog.sh"
WATCHDOG_SCRIPT_DIR="$ROOT_PREFIX/usr/local/lib/saturn-go"
FFTW_WISDOM_HELPER="$WATCHDOG_SCRIPT_DIR/scripts/saturn-fftw-wisdom.sh"
FFTW_WISDOM_CACHE_DIR="$ROOT_PREFIX/var/cache/saturn-bridge"
PRIVILEGED_SCRIPTS_DIR="$WATCHDOG_SCRIPT_DIR/scripts"
SATURN_STATE_DIR="$ROOT_PREFIX/var/lib/saturn-state"
SUDOERS_FILE="$ROOT_PREFIX/etc/sudoers.d/saturn-go-maintenance"
MAINTENANCE_LOCK_DIR="$ROOT_PREFIX/run/lock/saturn-maintenance"
ACTIVATION_LOCK="$ROOT_PREFIX/run/lock/saturn-release-activate.lock"
ACTIVATION_CONFIG="$ROOT_PREFIX/etc/default/saturn-release-activate"
PRIVILEGED_HELPERS=(
  "$PRIVILEGED_SCRIPTS_DIR/saturn-appliance-power-root.sh"
  "$PRIVILEGED_SCRIPTS_DIR/fix-LED-power-button.sh"
  "$PRIVILEGED_SCRIPTS_DIR/saturn-boot-config.sh"
  "$PRIVILEGED_SCRIPTS_DIR/install-shutdown-waiter-service.sh"
  "$PRIVILEGED_SCRIPTS_DIR/shutdown-waiter.sh"
  "$PRIVILEGED_SCRIPTS_DIR/setup-eth-fallback.sh"
)
AUTH_CHECK_PATHS=()
if (( ! KEEP_AUTH )); then AUTH_CHECK_PATHS+=("$BASIC_AUTH_FILE"); fi

# Read policy as data, never as shell. The same helper validates it before
# service changes and atomically disables it once uninstall can commit. This
# prevents a queued managed update from recreating the removed deployment.
activation_policy() {
  python3 - "$ACTIVATION_CONFIG" "$ROOT_PREFIX" "$1" "$ACTIVATION_LOCK" <<'PY'
import os
from pathlib import Path
import re
import stat
import sys
import tempfile
path, prefix, action, expected_lock = sys.argv[1:]
lock = "/run/lock/saturn-release-activate.lock"
try:
    descriptor = os.open(path, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK)
except FileNotFoundError:
    if action == "inspect": print(prefix + lock)
    raise SystemExit(0)  # An absent activation configuration defaults to disabled.
with os.fdopen(descriptor, "rb") as handle:
    metadata = os.fstat(handle.fileno())
    if (not stat.S_ISREG(metadata.st_mode) or metadata.st_uid != os.geteuid()
            or metadata.st_mode & 0o022 or metadata.st_nlink != 1):
        raise SystemExit("[ERROR] Unsafe activation policy ownership, mode, or file type.")
    content = handle.read()
lines = content.decode("utf-8").splitlines(keepends=True)
updated = []
found = False
for line in lines:
    text = line.rstrip("\n")
    if not text or text.startswith("#"):
        updated.append(line)
        continue
    match = re.fullmatch(r"([A-Z][A-Z0-9_]*)=(.*)", text)
    if not match or "\r" in text or "\x00" in text:
        raise SystemExit("[ERROR] Invalid activation policy; files retained.")
    key, value = match.groups()
    for quote in ('"', "'"):
        if value.startswith(quote): value = value[1:]
        if value.endswith(quote): value = value[:-1]
    if key == "LOCK_FILE": lock = value
    if key == "ACTIVATION_ENABLED":
        if value not in ("0", "1"):
            raise SystemExit("[ERROR] Invalid ACTIVATION_ENABLED policy; files retained.")
        line = 'ACTIVATION_ENABLED="0"' + ("\n" if line.endswith("\n") else "")
        found = True
    updated.append(line)
if (not lock.startswith("/") or str(Path(lock)) != lock
        or any(part in (".", "..") for part in lock.split("/"))
        or any(character.isspace() for character in lock) or lock == "/"):
    raise SystemExit("[ERROR] Activation lock must be a canonical absolute file path.")
lock = prefix + lock
if action == "inspect":
    print(lock)
    raise SystemExit(0)
if lock != expected_lock:
    raise SystemExit("[ERROR] Activation lock policy changed during uninstall; files retained.")
if not found:
    if updated and not updated[-1].endswith("\n"): updated[-1] += "\n"
    updated.append('ACTIVATION_ENABLED="0"\n')
output = "".join(updated).encode("utf-8")
if output == content: raise SystemExit(0)
parent = str(Path(path).parent)
descriptor, temporary = tempfile.mkstemp(prefix=".saturn-activation-disabled.", dir=parent)
try:
    with os.fdopen(descriptor, "wb") as handle:
        os.fchown(handle.fileno(), metadata.st_uid, metadata.st_gid)
        os.fchmod(handle.fileno(), stat.S_IMODE(metadata.st_mode))
        handle.write(output)
        handle.flush()
        os.fsync(handle.fileno())
    current = os.lstat(path)
    if (current.st_dev, current.st_ino) != (metadata.st_dev, metadata.st_ino):
        raise SystemExit("[ERROR] Activation policy changed during uninstall; files retained.")
    os.replace(temporary, path)
    directory = os.open(parent, os.O_RDONLY | os.O_DIRECTORY)
    try: os.fsync(directory)
    finally: os.close(directory)
finally:
    if os.path.exists(temporary): os.unlink(temporary)
PY
}

# Reject redirected policy ancestors before reading privileged configuration.
python3 - "$ROOT_PREFIX" "$ACTIVATION_CONFIG" <<'PY'
from pathlib import Path
import sys
root, path = Path(sys.argv[1] or "/"), Path(sys.argv[2])
current = root
for part in path.relative_to(root).parts:
    current /= part
    if current.is_symlink():
        raise SystemExit(f"[ERROR] Refusing redirected activation policy: {current}")
PY
ACTIVATION_LOCK="$(activation_policy inspect)"

# All mutations below use fixed paths. Reject redirected ancestors before any
# command can remove data, and preserve the one intentional nginx leaf link.
python3 - "$ROOT_PREFIX" "$NGINX_SITE_ENABLED" \
  "$SYSTEMD_SERVICE" "$BRIDGE_SERVICE" "$WATCHDOG_SERVICE" "$WATCHDOG_TIMER" \
  "$FFTW_WISDOM_SERVICE" "$FFTW_WISDOM_TIMER" "$NGINX_SITE_AVAILABLE" \
  "$NGINX_SITE_ENABLED" "$NGINX_SSE_MAP" "$SATURN_ROOT" "${AUTH_CHECK_PATHS[@]}" \
  "$WEB_ROOT" "$WATCHDOG_SCRIPT_DIR" "$FFTW_WISDOM_CACHE_DIR" \
  "$SATURN_STATE_DIR" "$SUDOERS_FILE" "$MAINTENANCE_LOCK_DIR" "$ACTIVATION_LOCK" "$ACTIVATION_CONFIG" \
  "${PRIVILEGED_HELPERS[@]}" <<'PY'
from pathlib import Path
import sys
root = Path(sys.argv[1] or "/")
nginx_link = Path(sys.argv[2])
for value in sys.argv[3:]:
    path = Path(value)
    try:
        parts = path.relative_to(root).parts
    except ValueError:
        raise SystemExit(f"[ERROR] Uninstall path escaped its root: {path}")
    current = root
    for part in parts:
        current /= part
        if current.is_symlink() and current != nginx_link:
            raise SystemExit(f"[ERROR] Refusing redirected uninstall path: {current}")
nginx_directory = root / "etc/nginx"
if nginx_directory.is_dir():
    for pending in nginx_directory.glob(".saturn-uninstall.*"):
        raise SystemExit(f"[ERROR] Previous nginx recovery material must be reconciled first: {pending}")
PY

run_cmd() {
  if [[ $DRY_RUN -eq 1 ]]; then
    echo "[DRY] $*"
  else
    "$@"
  fi
}

echo "This will uninstall the Saturn Rust + NGINX deployment."
echo "Options: purge=$PURGE keep-auth=$KEEP_AUTH remove-packages=$REMOVE_PACKAGES dry-run=$DRY_RUN"
if [[ $ASSUME_YES -ne 1 ]]; then
  read -rp "Proceed? [y/N] " confirm
  [[ "$confirm" =~ ^[Yy]$ ]] || { echo "[INFO] Cancelled."; exit 0; }
fi

# Managed updates and restore/backend operations use these same locks. Keep
# their inodes in place while holding them; deleting locks would split owners.
declare -a LOCK_FDS=()
if (( ! DRY_RUN )); then
  # Match the installer's shared maintenance-lock permissions. In particular,
  # an unsuccessful uninstall must not leave new root:root0644 locks that a
  # still-installed, unprivileged manager cannot open.
  python3 - "$MAINTENANCE_LOCK_DIR" "$ACTIVATION_LOCK" "$SATURN_STATE_DIR" <<'PY'
import os
from pathlib import Path
import stat
import sys
directory, activation, state = map(Path, sys.argv[1:])
if not directory.exists():
    group = state.stat().st_gid if state.is_dir() else os.getegid()
    directory.mkdir(mode=0o750, parents=True)
    os.chown(directory, -1, group)
    directory.chmod(0o750)
metadata = directory.stat()
if not stat.S_ISDIR(metadata.st_mode) or metadata.st_uid != os.geteuid() or metadata.st_mode & 0o022:
    raise SystemExit("[ERROR] Maintenance lock directory has unsafe ownership or permissions.")
activation.parent.mkdir(parents=True, exist_ok=True)
for path, mode, group in [
    *((directory / (name + ".lock"), 0o660, metadata.st_gid)
      for name in ("release", "repository", "disk", "fpga", "package", "network", "radio")),
    (activation, 0o644, activation.parent.stat().st_gid),
]:
    try:
        fd = os.open(path, os.O_RDWR | os.O_CREAT | os.O_EXCL | os.O_NOFOLLOW, mode)
    except FileExistsError:
        entry = path.lstat()
        if not stat.S_ISREG(entry.st_mode) or entry.st_uid != os.geteuid() or entry.st_nlink != 1:
            raise SystemExit(f"[ERROR] Unsafe lock file: {path}")
    else:
        try:
            os.fchown(fd, -1, group)
            os.fchmod(fd, mode)
        finally:
            os.close(fd)
PY
  for lock_name in release repository disk fpga package network radio; do
    lock_path="$MAINTENANCE_LOCK_DIR/$lock_name.lock"
    [[ ! -L "$lock_path" ]] || { echo "[ERROR] Symlink lock refused: $lock_path" >&2; exit 1; }
    exec {lock_fd}>>"$lock_path"
    flock -n "$lock_fd" || { echo "[ERROR] Another Saturn maintenance operation is running." >&2; exit 75; }
    LOCK_FDS+=("$lock_fd")
  done
  exec {lock_fd}>>"$ACTIVATION_LOCK"
  flock -n "$lock_fd" || { echo "[ERROR] A release activation is running." >&2; exit 75; }
  LOCK_FDS+=("$lock_fd")
fi

# An unavailable service manager is a refusal, never evidence that services
# are absent. Query both installed and loaded units before changing anything.
unit_files="$(systemctl list-unit-files --no-legend --no-pager)" \
  || { echo "[ERROR] Cannot enumerate service unit files." >&2; exit 1; }
loaded_units="$(systemctl list-units --all --plain --no-legend --no-pager)" \
  || { echo "[ERROR] Cannot enumerate loaded service units." >&2; exit 1; }
for unit in saturn-go-watchdog.timer saturn-go-watchdog.service \
  saturn-fftw-wisdom.timer saturn-fftw-wisdom.service \
  saturn-bridge.service saturn-go.service; do
  if awk -v unit="$unit" '$1 == unit { found=1 } END { exit !found }' <<<"$unit_files
$loaded_units"; then
    echo "[INFO] Stopping and disabling $unit"
    run_cmd systemctl stop "$unit" \
      || { echo "[ERROR] Could not stop $unit; files retained." >&2; exit 1; }
    if (( ! DRY_RUN )); then
      stopped="$(systemctl show "$unit" --property=ActiveState --property=MainPID --property=ControlPID --property=ControlGroup)" \
        || { echo "[ERROR] Cannot verify that $unit stopped; files retained." >&2; exit 1; }
      active="$(awk -F= '$1 == "ActiveState" { print $2 }' <<<"$stopped")"
      [[ "$active" == "inactive" || "$active" == "failed" ]] \
        || { echo "[ERROR] $unit is still active; files retained." >&2; exit 1; }
      if [[ "$unit" == *.service ]]; then
        main_pid="$(awk -F= '$1 == "MainPID" { print $2 }' <<<"$stopped")"
        control_pid="$(awk -F= '$1 == "ControlPID" { print $2 }' <<<"$stopped")"
        [[ "$main_pid" == "0" && "$control_pid" == "0" ]] \
          || { echo "[ERROR] $unit still owns a process; files retained." >&2; exit 1; }
        # MainPID/ControlPID omit leftover workers after some failed stops.
        # cgroup v2's populated field includes the group's descendants too.
        [[ "$(awk -F= '$1 == "ControlGroup" { n++ } END { print n+0 }' <<<"$stopped")" == "1" ]] \
          || { echo "[ERROR] Cannot inspect $unit control group; files retained." >&2; exit 1; }
        control_group="$(awk -F= '$1 == "ControlGroup" { print $2 }' <<<"$stopped")"
        python3 - "$ROOT_PREFIX" "$unit" "$control_group" <<'PY'
import os
from pathlib import Path
import sys
prefix, unit, group = sys.argv[1:]
if not group:
    raise SystemExit(0)  # systemd has already removed the unit's control group.
def refuse(reason):
    raise SystemExit(f"[ERROR] Cannot establish that {unit} has no remaining workers: {reason}; files retained.")
if (not group.startswith("/") or group == "/" or str(Path(group)) != group
        or any(part in (".", "..") for part in group.split("/"))
        or any(ord(character) < 32 for character in group)):
    refuse("invalid control-group path")
base = Path(prefix or "/") / "sys/fs/cgroup"
target = base / group.lstrip("/")
try:
    if base.resolve(strict=True) != base:
        refuse("redirected control-group filesystem")
    with (base / "cgroup.controllers").open("rb") as handle:
        handle.read(1)  # A referenced group requires an accessible cgroup v2 mount.
    current = base
    for part in target.relative_to(base).parts:
        current /= part
        if current.is_symlink(): refuse("redirected control-group path")
    if not target.exists():
        raise SystemExit(0)  # Successful stopping may remove the cgroup first.
    descriptor = os.open(target / "cgroup.events", os.O_RDONLY | os.O_NOFOLLOW)
    with os.fdopen(descriptor) as handle:
        rows = [line.split() for line in handle.read(4096).splitlines()]
    populated = [row for row in rows if row and row[0] == "populated"]
    if populated != [["populated", "0"]]:
        refuse("control group is populated or its status is malformed")
except FileNotFoundError:
    # Disappearing between inspection and open is normal. A present group
    # without readable events (or an unavailable mount) is not proof of exit.
    if not base.is_dir() or not (base / "cgroup.controllers").is_file() or target.exists():
        refuse("control-group status is unavailable")
except OSError as error:
    refuse(f"unreadable control-group status ({error.strerror})")
PY
      fi
    fi
    run_cmd systemctl disable "$unit" \
      || { echo "[ERROR] Could not disable $unit; files retained." >&2; exit 1; }
  fi
done

# Never signal arbitrary matching processes. An unmanaged legacy server is
# a reason to retain its files until its owner stops it deliberately.
if (( ! DRY_RUN )); then
  if pgrep -f '^/opt/saturn-go/bin/saturn-go([[:space:]]|$)' >/dev/null 2>&1; then
    echo "[ERROR] An unmanaged legacy Saturn Go process remains; files retained." >&2
    exit 1
  else
    pgrep_status="$?"
    [[ "$pgrep_status" == "1" ]] \
      || { echo "[ERROR] Could not check for an unmanaged server; files retained." >&2; exit 1; }
  fi
fi

# Remove only Saturn's nginx entries in a reversible transaction. Rename
# preserves their bytes, ownership, modes and symlink targets. Failed nginx
# validation or reload restores them before any unit/helper/runtime deletion.
NGINX_BACKUP_DIR=""
NGINX_TRANSACTION_COMMITTED=0
NGINX_WAS_ACTIVE=0
NGINX_RELOADED=0
declare -a NGINX_ORIGINALS=() NGINX_BACKUPS=()
restore_nginx_entries() {
  local i original backup rc=0
  for ((i=${#NGINX_ORIGINALS[@]}-1; i>=0; i--)); do
    original="${NGINX_ORIGINALS[$i]}"; backup="${NGINX_BACKUPS[$i]}"
    if [[ -e "$backup" || -L "$backup" ]]; then
      if [[ -e "$original" || -L "$original" ]]; then
        echo "[ERROR] Refusing to overwrite a changed nginx entry; recovery copy: $backup" >&2
        rc=1
      else
        mv -- "$backup" "$original" || rc=1
      fi
    fi
  done
  return "$rc"
}
finish_nginx_transaction() {
  local rc="$?"
  if [[ -n "$NGINX_BACKUP_DIR" ]]; then
    if (( ! NGINX_TRANSACTION_COMMITTED )); then
      if restore_nginx_entries; then
        rm -f -- "$NGINX_BACKUP_DIR/manifest.json"
        if (( NGINX_RELOADED )); then
          if ! nginx -t || ! systemctl reload nginx; then
            echo "[ERROR] Restored nginx configuration could not be reloaded." >&2
            rc=1
          fi
        fi
      else
        rc=1
      fi
    fi
    if (( NGINX_TRANSACTION_COMMITTED )); then
      rm -rf -- "$NGINX_BACKUP_DIR"
    else
      rmdir -- "$NGINX_BACKUP_DIR" 2>/dev/null \
        || echo "[ERROR] Preserved nginx recovery files: $NGINX_BACKUP_DIR" >&2
    fi
  fi
  exit "$rc"
}
trap finish_nginx_transaction EXIT
nginx_entries=("$NGINX_SITE_ENABLED" "$NGINX_SITE_AVAILABLE" "$NGINX_SSE_MAP")
if (( ! KEEP_AUTH )); then nginx_entries+=("$BASIC_AUTH_FILE"); fi
for nginx_entry in "${nginx_entries[@]}"; do
  if [[ -e "$nginx_entry" || -L "$nginx_entry" ]]; then
    if (( DRY_RUN )); then
      run_cmd rm -f -- "$nginx_entry"
    else
      if [[ -z "$NGINX_BACKUP_DIR" ]]; then
        command -v nginx >/dev/null 2>&1 \
          || { echo "[ERROR] nginx is unavailable; configuration retained." >&2; exit 1; }
        nginx_state="$(systemctl show nginx --property=ActiveState --value)" \
          || { echo "[ERROR] Cannot inspect nginx state; configuration retained." >&2; exit 1; }
        case "$nginx_state" in
          active) NGINX_WAS_ACTIVE=1 ;;
          inactive|failed) NGINX_WAS_ACTIVE=0 ;;
          *) echo "[ERROR] nginx is in an unresolved state; configuration retained." >&2; exit 1 ;;
        esac
        NGINX_BACKUP_DIR="$(mktemp -d "$ROOT_PREFIX/etc/nginx/.saturn-uninstall.XXXXXX")"
      fi
      backup="$NGINX_BACKUP_DIR/${#NGINX_ORIGINALS[@]}"
      NGINX_ORIGINALS+=("$nginx_entry"); NGINX_BACKUPS+=("$backup")
      python3 - "$NGINX_BACKUP_DIR/manifest.json" "$nginx_entry" "$backup" <<'PY'
import json, os
from pathlib import Path
import sys
path, original, backup = map(Path, sys.argv[1:])
value = json.loads(path.read_text()) if path.exists() else {"format": "saturn-uninstall-nginx-v1", "entries": []}
value["entries"].append({"original": str(original), "backup": str(backup)})
temporary = path.with_suffix(".tmp")
with temporary.open("w") as handle:
    json.dump(value, handle, indent=2)
    handle.write("\n")
    handle.flush()
    os.fsync(handle.fileno())
os.replace(temporary, path)
PY
      mv -- "$nginx_entry" "$backup"
    fi
  fi
done
if [[ -n "$NGINX_BACKUP_DIR" ]]; then
  if ! nginx -t; then
    echo "[ERROR] nginx validation failed; restoring configuration. Saturn services remain stopped." >&2
    exit 1
  fi
  if (( NGINX_WAS_ACTIVE )) && ! systemctl reload nginx; then
    echo "[ERROR] nginx reload failed; restoring configuration. Saturn services remain stopped." >&2
    if restore_nginx_entries && nginx -t; then
      systemctl reload nginx \
        || echo "[ERROR] Restored configuration could not be reloaded; services remain stopped." >&2
    fi
    exit 1
  fi
  if (( NGINX_WAS_ACTIVE )); then NGINX_RELOADED=1; fi
elif (( DRY_RUN )); then
  echo "[DRY] validate and reload nginx after configuration removal"
fi

# Keep the policy file (including its custom settings, owner and mode), but
# revoke activation while both update and activation locks are still held.
if (( DRY_RUN )); then
  echo "[DRY] disable managed activation in $ACTIVATION_CONFIG if present"
else
  activation_policy disable
fi
NGINX_TRANSACTION_COMMITTED=1

# 3) Remove systemd unit
if [[ -f "$SYSTEMD_SERVICE" ]]; then
  echo "[INFO] Removing unit file: $SYSTEMD_SERVICE"
  run_cmd rm -f "$SYSTEMD_SERVICE"
fi
if [[ -f "$BRIDGE_SERVICE" ]]; then
  echo "[INFO] Removing bridge unit file: $BRIDGE_SERVICE"
  run_cmd rm -f "$BRIDGE_SERVICE"
fi
if [[ -f "$WATCHDOG_SERVICE" ]]; then
  echo "[INFO] Removing watchdog unit file: $WATCHDOG_SERVICE"
  run_cmd rm -f "$WATCHDOG_SERVICE"
fi
if [[ -f "$WATCHDOG_TIMER" ]]; then
  echo "[INFO] Removing watchdog timer file: $WATCHDOG_TIMER"
  run_cmd rm -f "$WATCHDOG_TIMER"
fi
if [[ -f "$FFTW_WISDOM_SERVICE" ]]; then
  echo "[INFO] Removing FFTW wisdom service: $FFTW_WISDOM_SERVICE"
  run_cmd rm -f "$FFTW_WISDOM_SERVICE"
fi
if [[ -f "$FFTW_WISDOM_TIMER" ]]; then
  echo "[INFO] Removing FFTW wisdom timer: $FFTW_WISDOM_TIMER"
  run_cmd rm -f "$FFTW_WISDOM_TIMER"
fi
if [[ -f "$FFTW_WISDOM_HELPER" ]]; then
  echo "[INFO] Removing FFTW wisdom helper: $FFTW_WISDOM_HELPER"
  run_cmd rm -f "$FFTW_WISDOM_HELPER"
fi
if [[ -d "$FFTW_WISDOM_CACHE_DIR" ]]; then
  echo "[INFO] Removing derived FFTW wisdom cache: $FFTW_WISDOM_CACHE_DIR"
  run_cmd rm -rf "$FFTW_WISDOM_CACHE_DIR"
fi
if [[ -f "$SUDOERS_FILE" ]]; then
  echo "[INFO] Removing sudoers policy: $SUDOERS_FILE"
  run_cmd rm -f "$SUDOERS_FILE"
fi
for watchdog_script in "$WATCHDOG_SCRIPT_NEW" "$WATCHDOG_SCRIPT_OLD"; do
  if [[ -f "$watchdog_script" ]]; then
    echo "[INFO] Removing watchdog script: $watchdog_script"
    run_cmd rm -f "$watchdog_script"
  fi
done
for helper_script in "${PRIVILEGED_HELPERS[@]}"; do
  if [[ -f "$helper_script" ]]; then
    echo "[INFO] Removing privileged helper script: $helper_script"
    run_cmd rm -f "$helper_script"
  fi
done
if [[ -d "$PRIVILEGED_SCRIPTS_DIR" ]]; then
  if [[ $DRY_RUN -eq 1 ]]; then
    echo "[DRY] rmdir $PRIVILEGED_SCRIPTS_DIR (if empty)"
  else
    rmdir "$PRIVILEGED_SCRIPTS_DIR" >/dev/null 2>&1 || true
  fi
fi
if [[ -d "$WATCHDOG_SCRIPT_DIR" ]]; then
  if [[ $DRY_RUN -eq 1 ]]; then
    echo "[DRY] rmdir $WATCHDOG_SCRIPT_DIR (if empty)"
  else
    rmdir "$WATCHDOG_SCRIPT_DIR" >/dev/null 2>&1 || true
  fi
fi
run_cmd systemctl daemon-reload

# 7) Optional purge of runtime dirs
if [[ $PURGE -eq 1 ]]; then
  for dir in "$SATURN_ROOT" "$WEB_ROOT" "$SATURN_STATE_DIR"; do
    if [[ -e "$dir" ]]; then
      echo "[INFO] Purging: $dir"
      run_cmd rm -rf "$dir"
    fi
  done
else
  echo "[INFO] Keeping runtime directories (default, or --no-purge): $SATURN_ROOT, $WEB_ROOT, $SATURN_STATE_DIR"
fi

# 8) Optional package cleanup
if [[ $REMOVE_PACKAGES -eq 1 ]]; then
  echo "[INFO] Removing install-time packages (best effort)"
  run_cmd apt-get remove --purge -y \
    nginx apache2-utils rustc cargo build-essential pkg-config python3-venv python3-psutil || true
  run_cmd apt-get autoremove -y || true
  run_cmd apt-get clean || true
fi

echo
echo "[SUMMARY]"
echo " Service disabled/removed: saturn-go.service"
echo " Bridge disabled/removed: saturn-bridge.service"
echo " Watchdog disabled/removed: saturn-go-watchdog.service + saturn-go-watchdog.timer"
echo " NGINX site removed: $NGINX_SITE_AVAILABLE"
echo " NGINX SSE map removed: $NGINX_SSE_MAP"
if [[ $KEEP_AUTH -eq 0 ]]; then
  echo " Basic auth file removed: $BASIC_AUTH_FILE"
else
  echo " Basic auth file kept: $BASIC_AUTH_FILE"
fi
if [[ $PURGE -eq 1 ]]; then
  echo " Purged runtime dirs: $SATURN_ROOT, $WEB_ROOT, $SATURN_STATE_DIR"
else
  echo " Kept runtime dirs: $SATURN_ROOT, $WEB_ROOT, $SATURN_STATE_DIR"
fi
if [[ $REMOVE_PACKAGES -eq 1 ]]; then
  echo " Package cleanup attempted"
fi
echo "[OK] Uninstall complete."
