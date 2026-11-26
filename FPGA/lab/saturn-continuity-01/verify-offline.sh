#!/usr/bin/env bash
set -euo pipefail

# The environment files provision the reviewed CC, sysroot, and WDSP build.
if [[ $# != 2 ]]; then
  printf 'Usage: %s REVIEWED_NATIVE_BUILD_ROOT OUTPUT_DIR\n' "$0" >&2
  exit 2
fi
native="$(realpath "$1")"
out="$(realpath -m "$2")"
repo="$(git -C "$(dirname -- "$0")" rev-parse --show-toplevel)"
bridge="$repo/update_manager/saturn-bridge"
build_commit="$(git -C "$repo" rev-parse HEAD)"
mkdir -p "$out"

if [[ -n "$(git -C "$repo" status --porcelain)" ]]; then
  printf 'Build from a clean checkout so the manifest can identify the candidate.\n' >&2
  exit 2
fi
cd "$bridge"
source_pin="$(python3 scripts/source-pin.py "$repo")"
{
  date -u +%FT%TZ
  git log -5 --oneline
  rustc -Vv
  cargo -V
  printf 'source_pin=%s\n' "$source_pin"
} > "$out/build-environment.txt"

native_info() {
  export SATURN_BUILD_COMMIT="$build_commit"
  export SATURN_BUILD_DIRTY=false
  export SATURN_BRIDGE_SOURCE_PIN="$source_pin"
}

(
  source "$native/host-env.sh"
  native_info
  export CARGO_TARGET_DIR="$out/target-x86_64"
  cargo build --release --locked --features managed-puresignal --target x86_64-unknown-linux-gnu
  install -m 0755 "$CARGO_TARGET_DIR/x86_64-unknown-linux-gnu/release/saturn-bridge" "$out/saturn-bridge-x86_64"
  "$out/saturn-bridge-x86_64" --native-build-info
  install -m 0644 "$SATURN_WDSP_DIR/libwdsp.a" "$out/libwdsp-x86_64.a"
) > "$out/x86_64-build.log" 2>&1

replay_wisdom="${SATURN_CONTINUITY_REPLAY_WISDOM:-$out/native-replay-64k.wisdom}"
if [[ ! -f "$replay_wisdom" ]]; then
  SATURN_BRIDGE_FFTW_WISDOM_MAX_SIZE=65536 \
    "$out/saturn-bridge-x86_64" --generate-fftw-wisdom "$replay_wisdom" > "$out/replay-wisdom.log" 2>&1
fi
"$out/saturn-bridge-x86_64" --validate-fftw-wisdom "$replay_wisdom" >> "$out/replay-wisdom.log" 2>&1

(
  source "$native/arm64-env.sh"
  native_info
  export SATURN_WDSP_DIR="$native/wdsp-arm64-debian-binutils"
  export CARGO_TARGET_DIR="$out/target-arm64"
  cargo build --release --locked --features managed-puresignal --target aarch64-unknown-linux-gnu
  install -m 0755 "$CARGO_TARGET_DIR/aarch64-unknown-linux-gnu/release/saturn-bridge" "$out/saturn-bridge-aarch64"
  readelf -h -l -d -V "$out/saturn-bridge-aarch64"
  install -m 0644 "$SATURN_WDSP_DIR/libwdsp.a" "$out/libwdsp-aarch64.a"
) > "$out/arm64-build.log" 2>&1

(
  source "$native/host-env.sh"
  native_info
  export CARGO_TARGET_DIR="$out/target-x86_64"
  cc -c -O2 -I"$SATURN_WDSP_DIR" tests/support/puresignal-native-observer.c -o "$out/managed-test-observer.o"
  export RUSTFLAGS="${RUSTFLAGS:-} -C link-arg=$out/managed-test-observer.o"
  export SATURN_BRIDGE_FFTW_WISDOM_PATH="$native/runs/host/fft64.wisdom"
  export SATURN_REPLAY_E2E_WISDOM="$replay_wisdom"
  cargo test --locked --features managed-puresignal --target x86_64-unknown-linux-gnu -- --test-threads=1
) > "$out/native-suite.log" 2>&1

(
  source "$native/host-env.sh"
  native_info
  export CARGO_TARGET_DIR="$out/target-x86_64"
  export RUSTFLAGS="${RUSTFLAGS:-} -C link-arg=$out/managed-test-observer.o"
  export SATURN_BRIDGE_FFTW_WISDOM_PATH="$native/runs/host/fft64.wisdom"
  cargo test --locked --features managed-puresignal --target x86_64-unknown-linux-gnu --bin saturn-bridge \
    -- --include-ignored --test-threads=1 --nocapture actual_run_inner_continuity_stalls_and_exact_replay_both_backends
) > "$out/continuity.log" 2>&1

(
  source "$native/host-env.sh"
  native_info
  export CARGO_TARGET_DIR="$out/target-x86_64"
  export RUSTFLAGS="${RUSTFLAGS:-} -C link-arg=$out/managed-test-observer.o"
  export SATURN_BRIDGE_FFTW_WISDOM_PATH="$native/runs/host/fft64.wisdom"
  cargo test --locked --features managed-puresignal --target x86_64-unknown-linux-gnu --bin saturn-bridge \
    -- --include-ignored --test-threads=1 \
    actual_run_inner_live_receive_meter_both_backends \
    actual_run_inner_rear_ptt_release_rearm_both_backends \
    actual_run_inner_ps_off_mic_and_rear_ptt_both_backends \
    actual_run_inner_receive_release_rearm_active_shutdown_both_backends \
    actual_run_inner_band_recall_80m_40m_roundtrip_both_backends \
    actual_run_inner_wan_spectrum_receive_both_backends \
    shared_rx_headphones_receive_processed_audio_without_browser_subscription_and_mute_for_tx \
    actual_run_inner_acquisition_error_restores_and_joins_both_backends \
    actual_run_inner_preserves_receive_settings_both_backends \
    actual_run_inner_operator_two_tone_policy_both_backends \
    actual_run_inner_auto_release_rearm_both_backends
) > "$out/native-lifecycle.log" 2>&1

node "$repo/FPGA/lab/saturn-continuity-01/legacy-p2-loopback.mjs" \
  "$out/saturn-bridge-x86_64" "$replay_wisdom" > "$out/legacy-p2-loopback.log" 2>&1

(
  source "$native/host-env.sh"
  native_info
  export CARGO_TARGET_DIR="$out/target-x86_64"
  export SATURN_REPLAY_E2E_WISDOM="$replay_wisdom"
  cargo test --release --locked --features managed-puresignal --target x86_64-unknown-linux-gnu \
    --test replay_rx_state -- --ignored --test-threads=1
) > "$out/legacy-direct.log" 2>&1

(
  cd "$repo"
  bash update_manager/scripts/tests/radio-backend-preflight-test.sh
  bash update_manager/scripts/tests/radio-backend-stop-test.sh
  PYTHONDONTWRITEBYTECODE=1 python3 update_manager/scripts/tests/radio-owner-guard-test.py
) > "$out/ownership.log" 2>&1

(
  cd "$out"
  sha256sum build-environment.txt *.log saturn-bridge-{aarch64,x86_64} libwdsp-{aarch64,x86_64}.a \
    > SHA256SUMS
  sha256sum -c SHA256SUMS
)
