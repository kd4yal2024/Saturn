#!/usr/bin/env python3
"""Pair native loopback/file-backed arms; replay arrival timing through the Worklet."""
import argparse
import hashlib
import json
import os
from pathlib import Path
import random
import statistics
import subprocess
import time


def task_sample(pid):
    tasks = {}
    try:
        paths = list((Path("/proc") / str(pid) / "task").iterdir())
    except FileNotFoundError:
        return tasks
    for path in paths:
        try:
            fields = (path / "stat").read_text().rsplit(")", 1)[1].split()
            runtime, wait, slices = map(int, (path / "schedstat").read_text().split())
            status = (path / "status").read_text().splitlines()
            switches = dict(row.split(":", 1) for row in status if "ctxt_switches:" in row)
            tasks[path.name] = {
                "name": (path / "comm").read_text().strip(),
                "cpu": int(fields[36]),
                "start_ticks": int(fields[19]),
                "cpu_ticks": int(fields[11]) + int(fields[12]),
                "policy": int(fields[38]),
                "rt_priority": int(fields[37]),
                "runtime_ns": runtime,
                "runnable_wait_ns": wait,
                "timeslices": slices,
                "involuntary_switches": int(switches["nonvoluntary_ctxt_switches"]),
            }
        except (FileNotFoundError, ProcessLookupError):
            continue
    return tasks


def run_arm(binary, directory, environment):
    directory.mkdir()
    trace_env = dict(environment, SATURN_RX_AUDIO_TRACE_DIR=str(directory))
    test = "shared_backend::runtime_tests::actual_run_inner_continuity_stalls_and_exact_replay_both_backends"
    log = directory / "run.log"
    started = time.monotonic()
    with log.open("w") as output, (directory / "schedstat.jsonl").open("w") as scheduler:
        process = subprocess.Popen(
            [str(binary), "--exact", test, "--ignored", "--nocapture"],
            stdout=output, stderr=subprocess.STDOUT, env=trace_env,
        )
        try:
            while process.poll() is None:
                observed = time.monotonic_ns()
                tasks = task_sample(process.pid)
                if tasks:
                    scheduler.write(json.dumps({"monotonic_ns": observed, "tasks": tasks}) + "\n")
                if time.monotonic() - started >= 40:
                    raise TimeoutError(f"fixture timed out in {directory}")
                time.sleep(0.2)
            if process.returncode:
                raise RuntimeError(f"fixture exited {process.returncode}, see {log}")
        finally:
            if process.poll() is None:
                process.terminate()
                try:
                    process.wait(timeout=2)
                except subprocess.TimeoutExpired:
                    process.kill()
                    process.wait()
    return log


def paired_stats(rows, key):
    before = [row["reference"][key] for row in rows]
    after = [row["candidate"][key] for row in rows]
    rng = random.Random(112902)
    reductions = []
    for _ in range(5000):
        sampled = rng.choices(range(len(rows)), k=len(rows))
        baseline = sum(before[index] for index in sampled)
        if baseline:
            reductions.append(1 - sum(after[index] for index in sampled) / baseline)
    reductions.sort()
    return {
        "reference_mean": statistics.mean(before),
        "candidate_mean": statistics.mean(after),
        "reference_stdev": statistics.stdev(before),
        "candidate_stdev": statistics.stdev(after),
        "reduction": 1 - sum(after) / sum(before) if sum(before) else None,
        "paired_bootstrap_95_reduction": [
            reductions[int((len(reductions) - 1) * p)] for p in (0.025, 0.975)
        ] if reductions else None,
    }


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--reference", type=Path, required=True)
    parser.add_argument("--candidate", type=Path, required=True)
    parser.add_argument("--wisdom", type=Path, required=True)
    parser.add_argument("--out", type=Path, required=True)
    parser.add_argument("--pairs", type=int, default=10)
    parser.add_argument("--workload", choices=("normal", "controls", "underproduction"), default="controls")
    args = parser.parse_args()
    if args.pairs < 2:
        parser.error("at least two pairs are required to report variability")
    script = Path(__file__).resolve()
    root = script.parents[3]
    replay = script.with_name("saturn-audio-replay-arrivals.mjs")
    template = root / "update_manager/templates/saturn-remote-next.html"
    args.out.mkdir()
    arms = {arm: getattr(args, arm).resolve() for arm in ("reference", "candidate")}
    environment = dict(os.environ, SATURN_BRIDGE_FFTW_WISDOM_PATH=str(args.wisdom.resolve()),
                       SATURN_FIXTURE_AUDIO_WORKLOAD=args.workload)
    metadata = {
        "workload": args.workload,
        "host": list(os.uname()),
        "online_cpus": sorted(os.sched_getaffinity(0)),
        "clock_ticks_per_sec": os.sysconf("SC_CLK_TCK"),
        "arms": {arm: {"path": str(path), "sha256": hashlib.file_digest(path.open("rb"), "sha256").hexdigest()}
                 for arm, path in arms.items()},
    }
    pairs = {"p2": [], "xdma": []}
    for index in range(args.pairs):
        order = list(arms)
        if index % 2:
            order.reverse()
        results = {}
        for arm in order:
            directory = args.out / f"{index + 1:02d}-{arm}"
            log = run_arm(arms[arm], directory, environment)
            raw = subprocess.check_output(["node", replay, template, log], text=True)
            (directory / "playout.json").write_text(raw)
            results[arm] = {row["backend"]: row for row in json.loads(raw)["results"]}
        for backend, rows in pairs.items():
            rows.append({"pair": index + 1, "order": order, **{arm: results[arm][backend] for arm in arms}})
        print(f"Completed pair {index + 1} of {args.pairs}", flush=True)
        (args.out / "partial.json").write_text(json.dumps({**metadata, "pairs": pairs}, indent=2) + "\n")
    summary = {backend: {key: paired_stats(rows, key) for key in ("underruns", "renderedGapMs", "missingPcmMs")}
               for backend, rows in pairs.items()}
    (args.out / "summary.json").write_text(json.dumps({**metadata, "summary": summary, "pairs": pairs}, indent=2) + "\n")
    print(json.dumps(summary, indent=2))


if __name__ == "__main__":
    main()
