#!/usr/bin/env python3
"""Alternate fresh-process Direct RX startup fixtures with no radio access."""

import argparse
import hashlib
import json
import os
from pathlib import Path
import re
from statistics import median
import subprocess
import time


TEST = "shared_backend::runtime_tests::direct_startup_pool_with_delayed_initialization"


def collect(binary, wisdom, profile, log):
    env = os.environ.copy()
    env["SATURN_BRIDGE_FFTW_WISDOM_PATH"] = str(wisdom)
    env["SATURN_FIXTURE_STARTUP_NNR"] = profile
    started = time.monotonic()
    result = subprocess.run(
        [str(binary), "--exact", TEST, "--ignored", "--nocapture"],
        env=env, stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True,
        timeout=20, check=False,
    )
    log.write_text(result.stdout)
    result.check_returncode()
    row = re.search(r"^startup_fixture (.+)$", result.stdout, re.MULTILINE)
    if row is None:
        raise RuntimeError(f"{log}: startup results missing")
    metrics = {key: int(value) for key, value in
               (field.split("=") for field in row[1].split())}
    startup = re.search(r"^startup_fixture_acquisition (\{.+\})$", result.stdout, re.MULTILINE)
    metrics["timing"] = json.loads(startup[1])["startup_timing"]
    status = re.search(r"^startup_fixture_status (\{.+\})$", result.stdout, re.MULTILINE)
    if status:
        continuity = json.loads(status[1])["rx_continuity"]
        metrics["notification_batches"] = continuity["worker_notification_batches"]
        metrics["accepted_pairs"] = continuity["accepted_pairs"]
    metrics["elapsed_s"] = round(time.monotonic() - started, 4)
    return metrics


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    for name in ["before", "after", "wisdom", "output"]:
        parser.add_argument(f"--{name}", required=True, type=Path)
    parser.add_argument("--trials", type=int, default=20)
    args = parser.parse_args()
    if args.trials <= 0:
        parser.error("trials must be positive")
    args.output.mkdir(parents=True, exist_ok=False)
    executables = {"before": args.before.resolve(), "after": args.after.resolve()}
    def checksum(path):
        digest = hashlib.sha256()
        with path.open("rb") as stream:
            for chunk in iter(lambda: stream.read(1024 * 1024), b""):
                digest.update(chunk)
        return digest.hexdigest()

    results = {
        "scope": "synthetic completions, real managed Bridge/WDSP startup, fresh process per arm",
        "binaries": {label: checksum(path) for label, path in executables.items()},
        "trials_per_arm": args.trials,
        "cases": [],
    }
    for index in range(args.trials):
        profile = "default" if index % 2 == 0 else "premium"
        order = ["before", "after"] if (index // 2) % 2 == 0 else ["after", "before"]
        for label in order:
            metrics = collect(executables[label], args.wisdom.resolve(), profile,
                              args.output / f"{index:02}-{label}-{profile}.log")
            results["cases"].append({"arm": label, "profile": profile, "pair": index, **metrics})
            (args.output / "startup-ab.json").write_text(json.dumps(results, indent=2) + "\n")
    for label in executables:
        arm = [row for row in results["cases"] if row["arm"] == label]
        drops = [row["host_drops"] for row in arm]
        print(f"{label}: total drops {sum(drops)}, cold starts with drops "
              f"{sum(drop > 0 for drop in drops)}/{len(drops)}, "
              f"stream-to-first-poll median {median(row['first_poll_us'] for row in arm)} us")
    if all("notification_batches" in row for row in results["cases"]):
        for label in executables:
            arm = [row for row in results["cases"] if row["arm"] == label]
            rates = [row["notification_batches"] * 1_000_000 / row["accepted_pairs"] for row in arm]
            print(f"{label}: median notification batches per 1M pairs {median(rates):.1f}")
        return
    assert any(row["host_drops"] > 0 for row in results["cases"] if row["arm"] == "before")
    assert all(row["host_drops"] == 0 for row in results["cases"] if row["arm"] == "after")


if __name__ == "__main__":
    main()
