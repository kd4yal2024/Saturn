#!/usr/bin/env bash
set -euo pipefail

if (( EUID == 0 || $# == 0 )); then
  printf 'Launch as the GUI user and provide the existing piHPSDR executable.\n' >&2
  exit 2
fi

guard=/usr/local/lib/saturn-go/scripts/saturn-radio-owner-guard.py
token="$(python3 -c 'from uuid import uuid4; print(uuid4().hex)')"
sudo -- "$guard" claim pihpsdr-direct "$token"
trap 'sudo -- "$guard" exit pihpsdr-direct "$token" || printf "Owner remains reserved.\n" >&2' EXIT
"$@"
