#!/usr/bin/env python3
"""Summarize host tracing and sampled per-thread scheduling counters."""
import argparse
from collections import defaultdict
import json
import math
from pathlib import Path


def percentiles(values):
    values = sorted(values)
    return {
        "count": len(values),
        **{f"p{p}": values[math.ceil(len(values) * p / 100) - 1] for p in (50, 95, 99)},
        "max": values[-1],
    }


def trace_summary(path):
    trace = json.loads(path.read_text())
    stages = defaultdict(list)
    discarded = 0
    discarded_after_marker = 0
    first_incident = None
    first_skip = None
    for event in trace.pop("events"):
        stage = event["stage"]
        if stage.startswith("fixture_") and first_incident is None:
            first_incident = event
        if stage == "dsp_skip" and first_skip is None:
            first_skip = event
        if stage == "opus_reset":
            discarded += event["detail"]
            if first_incident is not None:
                discarded_after_marker += event["detail"]
        stages[stage].append(event["duration_us"])
    return {
        "trace": str(path),
        **trace,
        "fixture_marker": first_incident,
        "first_dsp_skip": first_skip,
        "opus_reset_discarded_frames_in_trace": discarded,
        "opus_reset_discarded_frames_after_marker": (
            discarded_after_marker if first_incident is not None else None
        ),
        "duration_us_by_stage": {key: percentiles(values) for key, values in stages.items()},
    }


def scheduling_summary(path):
    samples = [json.loads(line) for line in path.read_text().splitlines()]
    previous = {}
    result = {}
    for record in samples:
        now = record["monotonic_ns"]
        for tid, task in record["tasks"].items():
            identity = (tid, task["start_ticks"])
            before = previous.get(identity)
            previous[identity] = (now, task)
            if before is None:
                continue
            elapsed, old = now - before[0], before[1]
            item = result.setdefault(identity, {
                "tid": int(tid), "name": task["name"], "policy": task["policy"],
                "priority": task["rt_priority"], "observed_ns": 0, "runtime_ns": 0,
                "runnable_wait_ns": 0, "involuntary": 0, "sampled_migrations": 0,
                "max_wait_increment_ns": 0,
            })
            item["observed_ns"] += elapsed
            for key in ("runtime_ns", "runnable_wait_ns"):
                item[key] += task[key] - old[key]
            item["involuntary"] += task["involuntary_switches"] - old["involuntary_switches"]
            item["sampled_migrations"] += task["cpu"] != old["cpu"]
            item["max_wait_increment_ns"] = max(
                item["max_wait_increment_ns"], task["runnable_wait_ns"] - old["runnable_wait_ns"],
            )
    for item in result.values():
        item["cpu_percent_of_one_core"] = 100 * item["runtime_ns"] / item["observed_ns"]
    return {"sample": str(path), "threads": sorted(result.values(), key=lambda item: -item["runtime_ns"])}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--trace", action="append", type=Path, default=[])
    parser.add_argument("--schedstat", action="append", type=Path, default=[])
    args = parser.parse_args()
    if not (args.trace or args.schedstat):
        parser.error("supply at least one trace or schedstat file")
    print(json.dumps({
        "trace_durations": [trace_summary(path) for path in args.trace],
        "scheduler": [scheduling_summary(path) for path in args.schedstat],
        "scheduler_scope": "Sampled thread counters. Wait increments include the full observed interval, and migrations count CPU changes between samples.",
    }, indent=2))


if __name__ == "__main__":
    main()
