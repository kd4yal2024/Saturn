#!/usr/bin/env python3
"""Capture one already-running, approved Direct RX matrix arm. Read-only radio access."""

import argparse
import hashlib
import json
from pathlib import Path
import runpy
import subprocess
import time


MATRIX = {
    "A": ("DD915703FEAEE9AB2B0FAE7", "legacy"),
    "B": ("4745E576BDC5683B877F5CE", "legacy"),
    "C": ("DD915703FEAEE9AB2B0FAE7", "shared"),
    "D": ("4745E576BDC5683B877F5CE", "shared"),
}
KEYS = ("frequency_hz", "sample_rate_hz", "ddc", "adc", "connections", "audio", "iq")


def validate(snapshot, pid, processing, now_ms):
    metrics = snapshot["metrics"]
    actual_processing = snapshot.get("tx_owner", "legacy")
    if (snapshot["backend"], actual_processing, metrics["pid"]) != ("xdma", processing, pid):
        raise ValueError("telemetry does not match the requested backend, processing or service PID")
    if metrics["tx_keyed"] is not False or metrics["tx_stream"] is not False:
        raise ValueError("telemetry does not show a receive-only window")
    if not 0 <= now_ms - snapshot["updated_at_ms"] <= 3000:
        raise ValueError("performance telemetry is stale")
    if metrics["sample_rate_hz"] != 384_000:
        raise ValueError("expected 384 kcomplex/s Direct profile")
    return {key: metrics.get(key) for key in KEYS}


def service_identity():
    command = ["systemctl", "show", "-p", "MainPID", "-p", "InvocationID", "saturn-bridge.service"]
    response = subprocess.check_output(command, text=True)
    return dict(line.split("=", 1) for line in response.splitlines())


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("arm", choices=MATRIX)
    parser.add_argument("--expected-exe-sha256", required=True)
    parser.add_argument("--workload", type=Path, required=True, help="saved test profile JSON")
    parser.add_argument("--output", type=Path, required=True)
    parser.add_argument("--seconds", type=float, default=60)
    parser.add_argument("--perf-path", type=Path, default=Path("/run/saturn-bridge/perf.json"))
    args = parser.parse_args()
    if not 2 <= args.seconds <= 120:
        parser.error("seconds must be between 2 and 120")
    driver_path = Path("/sys/module/xdma/srcversion")
    boot_path = Path("/proc/sys/kernel/random/boot_id")
    kernel_driver, processing = MATRIX[args.arm]
    if driver_path.read_text().strip() != kernel_driver:
        parser.error("loaded XDMA module does not match arm")
    workload = json.loads(args.workload.read_text())
    boot = boot_path.read_text().strip()
    identity = service_identity()
    pid = int(identity["MainPID"])
    if pid <= 0:
        parser.error("there is no running Bridge owner")
    digest = hashlib.sha256()
    with Path(f"/proc/{pid}/exe").open("rb") as executable:
        for chunk in iter(lambda: executable.read(1024 * 1024), b""):
            digest.update(chunk)
    sha256 = digest.hexdigest()
    if sha256 != args.expected_exe_sha256:
        parser.error("running Bridge executable does not match the expected SHA-256")
    keys_before = validate(json.loads(args.perf_path.read_text()), pid, processing, time.time() * 1000)
    repo = Path(__file__).resolve().parents[3]
    profiler = runpy.run_path(str(repo / "update_manager/scripts/saturn-thread-profile.py"))
    report = profiler["collect"](pid, args.seconds, 1, args.perf_path)
    before = validate(report["performanceBefore"], pid, processing, report["startedAtUnixMs"])
    after = validate(report["performanceAfter"], pid, processing, time.time() * 1000)
    if keys_before != before or before != after or len(report["observedWorkloadTransitions"]) != 1:
        raise ValueError("radio workload changed during the arm")
    if service_identity() != identity or driver_path.read_text().strip() != kernel_driver or boot_path.read_text().strip() != boot:
        raise ValueError("G2 identity changed during the arm")
    with args.output.open("x") as stream:
        json.dump({"arm": args.arm, "module": kernel_driver, "boot": boot,
                   "executableSha256": sha256, "service": identity,
                   "radioSettings": after, "workload": workload, "profile": report}, stream, indent=2)
        stream.write("\n")


if __name__ == "__main__":
    main()
