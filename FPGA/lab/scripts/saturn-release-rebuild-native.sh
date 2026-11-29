#!/usr/bin/env bash
set -euo pipefail
if [[ $# != 3 ]]; then
  printf 'Usage: %s EXTRACTED_BUNDLE TARGET NEW_BUILD_DIRECTORY\n' "$0" >&2
  exit 2
fi
draft="$(realpath "$1")"
target="$2"
fresh="$(realpath -m "$3")"
case "$target" in
  x86_64-unknown-linux-gnu)
    cpu=x86-64
    platform=x86_64
    adapted=wdsp-x86_64
    ;;
  aarch64-unknown-linux-gnu)
    : "${CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_LINKER:?set the reviewed AArch64 cross-linker}"
    cpu=cortex-a72
    platform=aarch64
    adapted=wdsp-arm64-debian-binutils
    ;;
  *) printf 'Unsupported Bridge build target: %s\n' "$target" >&2; exit 1 ;;
esac
commit="$(python3 -c 'import json,sys; print(json.load(open(sys.argv[1]))["candidate_commit"])' "$draft/evidence/binary-provenance.json")"
source_pin="$(python3 -c 'import json,sys; print(json.load(open(sys.argv[1]))["sourcePin"])' "$draft/native/native-info-x86.json")"
verifier="$(dirname -- "$(realpath "$0")")/saturn-release-check-source.py"
python3 "$verifier" "$draft/sources/saturn-$commit.tar.gz" "$source_pin"
mkdir "$fresh"
tar -xzf "$draft/sources/saturn-$commit.tar.gz" -C "$fresh"
bridge="$fresh/saturn/update_manager/saturn-bridge"
mkdir -p "$bridge"/{vendor,.cargo} "$fresh/native" "$fresh/cargo-home"
tar -xzf "$draft/sources/bridge-cargo-vendor.tar.gz" -C "$bridge/vendor"
tar -xzf "$draft/sources/$adapted-adapted-c-source.tar.gz" -C "$fresh/native"
cp "$draft/sources/cargo-vendor-config.toml" "$bridge/.cargo/config.toml"
cp "$draft/native/libwdsp-$platform.a" "$fresh/native/libwdsp.a"
export CARGO_HOME="$fresh/cargo-home" CARGO_TARGET_DIR="$fresh/target"
export SATURN_WDSP_DIR="$fresh/native" SATURN_BRIDGE_STUB_NATIVE=0 SATURN_BRIDGE_WDSP_FLAVOR=wdsp2-2.11
export SATURN_BRIDGE_WDSP_COMMIT=e69de50d1d702216098019013899ad87534c64e0 SATURN_BRIDGE_TARGET_CPU="$cpu"
export SATURN_BUILD_COMMIT="$commit" SATURN_BUILD_DIRTY=false SATURN_BRIDGE_SOURCE_PIN="$source_pin"
unset RUSTFLAGS CARGO_ENCODED_RUSTFLAGS
printf -v CARGO_ENCODED_RUSTFLAGS '%s\x1f%s' "-Ctarget-cpu=$cpu" "--remap-path-prefix=$fresh=/saturn-build"
export CARGO_ENCODED_RUSTFLAGS
cd "$bridge"
cargo build --locked --offline --release --features managed-puresignal --target "$target"
install -m0755 "$CARGO_TARGET_DIR/$target/release/saturn-bridge" "$fresh/saturn-bridge-$platform"
sha256sum "$fresh/saturn-bridge-$platform"
