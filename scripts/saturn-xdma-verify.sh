#!/usr/bin/env bash
# Read-only checks shared by the installers and readiness gate. Never open a
# device node. A matching build ID identifies the build, not DMA retirement.

xdma_supported_kernel() {
  [[ "$1" =~ ^([0-9]{1,3})\.([0-9]{1,3})(\.|$|[-+]) ]] || return 1
  (( 10#${BASH_REMATCH[1]} > 5 ||
      (10#${BASH_REMATCH[1]} == 5 && 10#${BASH_REMATCH[2]} >= 18) ))
}

xdma_build_id() (
  set -o pipefail
  local file="$1" tmp id
  case "$file" in
    *.ko) ;;
    *.ko.xz|*.ko.gz|*.ko.zst)
      tmp="$(mktemp)" || return 1
      trap 'rm -f "$tmp"' EXIT
      case "$file" in
        *.xz) xz -dc -- "$file" >"$tmp" || return 1 ;;
        *.gz) gzip -dc -- "$file" >"$tmp" || return 1 ;;
        *.zst) zstd -qdc -- "$file" >"$tmp" || return 1 ;;
      esac
      file="$tmp"
      ;;
    *) return 1 ;;
  esac
  id="$(LC_ALL=C readelf -n "$file" | awk '/Build ID:/ {print $3}')" || return 1
  [[ "$id" =~ ^[0-9a-f]{32,128}$ ]] || return 1
  printf '%s\n' "$id"
)

xdma_loaded_id() {
  local note
  note="$(od -An -v -tx1 /sys/module/xdma/notes/.note.gnu.build-id | tr -d ' \n')" || return 1
  # Little-endian GNU NT_GNU_BUILD_ID, with name padded to four bytes.
  [[ "$note" =~ ^04000000([0-9a-f]{2})00000003000000474e5500([0-9a-f]+)$ ]] || return 1
  (( 16#${BASH_REMATCH[1]} * 2 == ${#BASH_REMATCH[2]} )) || return 1
  printf '%s\n' "${BASH_REMATCH[2]}"
}

xdma_verify_options() {
  local file="$1" plan="$2" names parameter key value
  local -a words
  local -A seen=()
  names="$(modinfo -F parm "$file" | cut -d: -f1)" || return 1
  read -ra words <<<"$plan"
  for parameter in "${words[@]:2}"; do
    key="${parameter%%=*}"
    value="${parameter#*=}"
    if [[ ! "$key" =~ ^[a-zA-Z_][a-zA-Z_0-9]*$ ]] || ! grep -Fxq "$key" <<<"$names"; then
      echo "Unsupported XDMA option $key for $file" >&2
      return 1
    fi
    if [[ -n "${seen[$key]+set}" && "${seen[$key]}" != "$value" ]]; then
      echo "Conflicting XDMA options for $key" >&2
      return 1
    fi
    case "$key" in
      strict_completion|completion_wq_highpri)
        [[ "$value" =~ ^(0|1|Y|y|N|n|on|off|true|false)$ ]] || return 1 ;;
      *)
        [[ "$value" =~ ^(0|[1-9][0-9]{0,9})$ ]] && (( value <= 4294967295 )) || return 1
        case "$key" in
          interrupt_mode) (( value <= 3 )) || return 1 ;;
          poll_mode) (( value <= 1 )) || return 1 ;;
          completion_kthread_priority) (( value <= 99 )) || return 1 ;;
          desc_blen_max) (( value > 0 && value <= 268435455 )) || return 1 ;;
          c2h_timeout|h2c_timeout) (( value > 0 && value <= 2147483 )) || return 1 ;;
        esac ;;
    esac
    seen[$key]="$value"
  done
  if [[ "${seen[strict_completion]:-0}" =~ ^(1|Y|y|on|true)$ &&
        ( "${seen[poll_mode]:-0}" != 0 || "${seen[interrupt_mode]:-0}" != 1 ) ]]; then
    echo "Strict Saturn completion requires explicit MSI and interrupts" >&2
    return 1
  fi
}

xdma_verify_selection() {
  local kernel="$1" artifact="$2" selected expected_id selected_id
  selected="$(modinfo -k "$kernel" -n xdma)" || return 1
  [[ -f "$selected" && -f "$artifact" ]] || return 1
  [[ "$(modinfo -F name "$selected")" == xdma &&
     "$(modinfo -F vermagic "$selected")" == "$kernel "* &&
     "$(modinfo -F saturn_xdma "$selected")" == state-v1 ]] || {
    echo "Unexpected XDMA module or kernel ABI at $selected" >&2
    return 1
  }
  expected_id="$(xdma_build_id "$artifact")" || return 1
  selected_id="$(xdma_build_id "$selected")" || return 1
  if [[ "$selected_id" != "$expected_id" ]]; then
    echo "XDMA selection conflict. Expected $artifact ($expected_id), found $selected ($selected_id)" >&2
    return 1
  fi
  xdma_verify_plans "$kernel" "$selected" || return 1
  printf 'Verified XDMA selection for %s at %s (build ID %s)\n' "$kernel" "$selected" "$selected_id"
}

xdma_verify_plans() {
  local kernel="$1" selected="$2" alias plan query
  local -a queries=(xdma)
  for alias in /sys/bus/pci/devices/*/modalias; do
    [[ -r "$alias" ]] || continue
    query="$(<"$alias")"
    if [[ "$query" == pci:v000010EEd00007024* ]]; then
      queries+=("$query")
    fi
  done
  # Also exercise modalias resolution on offline images lacking a G2.
  if (( ${#queries[@]} == 1 )); then
    queries+=(pci:v000010EEd00007024sv000010EEsd00000007bc07sc00i01)
  fi
  for query in "${queries[@]}"; do
    plan="$(modprobe --set-version "$kernel" --show-depends "$query")" || return 1
    if [[ "$plan" == *$'\n'* || "$plan " != "insmod $selected "* ]]; then
      echo "Unexpected module plan for $query. Expected only $selected" >&2
      return 1
    fi
    xdma_verify_options "$selected" "$plan" || return 1
  done
}

xdma_verify_loaded() {
  local file="$1" expected loaded
  expected="$(xdma_build_id "$file")" || return 1
  loaded="$(xdma_loaded_id)" || return 1
  if [[ "$loaded" != "$expected" ]]; then
    echo "Running XDMA build $loaded differs from $file ($expected)" >&2
    return 1
  fi
  [[ "$(cat /sys/module/xdma/initstate)" == live ]]
}

xdma_verify_channels() {
  local endpoint="$1" user_node="$2" node devnum parent major minor
  local base="${user_node%_user}"
  for node in "$user_node" "${base}_c2h_0" "${base}_c2h_1" "${base}_h2c_0" "${base}_h2c_1"; do
    if [[ ! -c "$node" ]]; then
      echo "Missing XDMA character device $node"
      return 1
    fi
    devnum="$(stat -Lc '%t:%T' "$node")" || return 1
    IFS=: read -r major minor <<<"$devnum"
    printf -v devnum '%d:%d' "0x$major" "0x$minor" || return 1
    parent="/sys/dev/char/$devnum"
    if [[ ! "$parent/device" -ef "$endpoint" || ! "$parent" -ef "/sys/class/xdma/${node##*/}" ]]; then
      echo "XDMA device $node does not match the bound PCI function"
      return 1
    fi
  done
}
