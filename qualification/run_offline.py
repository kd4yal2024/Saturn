#!/usr/bin/env python3
"""Run the candidate's hardware-free acceptance fixtures from an exact Git clone.

The output is evidence for the selected software checks. It is deliberately not
a release authorization, a target-kernel result, or a physical-radio result.
"""
from __future__ import annotations

import argparse
from concurrent.futures import ThreadPoolExecutor, as_completed
from datetime import datetime, timezone
import hashlib
import json
import os
from pathlib import Path
import re
import shlex
import shutil
import signal
import subprocess
import sys
import threading
import time


ROOT = Path(__file__).resolve().parents[1]
GROUP_TERM_SECONDS = 1.0
GROUP_KILL_SECONDS = 1.0
GROUP_POLL_SECONDS = 0.025


def job(name, argv, *, cwd=".", tools=(), timeout=180, result_format=None):
    return {"name": name, "argv": argv, "cwd": cwd,
            "tools": list(tools), "timeout_seconds": timeout,
            "result_format": result_format}


JOBS = [
    job("xdma-hardening", ["python3", "tests/test-xdma-hardening-offline.py"], tools=("cc",)),
    job("xdma-cdev-lifetime", ["python3", "tests/test-xdma-cdev-lifetime.py"], tools=("cc",)),
    job("xdma-fault-ownership", ["python3", "tests/test-xdma-fault-ownership.py"],
        tools=("cc",), result_format="unittest"),
    job("xdma-completion-policy", ["bash", "tests/test-xdma-realtime-completion.sh"], tools=("bash",)),
    job("xdma-source-contracts", ["bash", "tests/test-xdma-driver-hardening.sh"], tools=("bash",)),
    job("p2-boundaries", ["make", "-C", "sw_projects/P2_app", "test"], tools=("cc", "make")),
    job("xdma-user-tools", ["make", "-C", "linuxdriver/tools", "all"], tools=("cc", "make")),
    job("release-manifest", ["bash", "tests/test-saturn-release-manifest.sh"], tools=("bash", "jq")),
    job("immutable-install", ["bash", "tests/test-saturn-release-install.sh"], tools=("bash",)),
    job("activation-rollback", ["bash", "tests/test-saturn-release-activate.sh"], tools=("bash", "jq", "flock"), timeout=240),
    job("activator-install", ["bash", "tests/test-saturn-release-install-activator.sh"], tools=("bash",)),
    job("transactional-restore", ["bash", "tests/test-saturn-transactional-restore.sh"], tools=("bash", "jq")),
    job("state-compatibility", ["bash", "tests/test-saturn-state-compatibility.sh"], tools=("bash", "jq")),
    job("release-config", ["python3", "tests/test-saturn-release-config.py"]),
    job("maintenance-lock", ["python3", "tests/test-saturn-maintenance-lock-shared.py"], tools=("flock",)),
    job("uninstall", ["python3", "tests/test-saturn-uninstall.py"], tools=("bash", "flock")),
    job("release-update", ["python3", "tests/test-saturn-release-update.py"], tools=("bash", "flock")),
    job("release-update-flow", ["python3", "tests/test-saturn-release-update-flow.py"], tools=("bash", "flock")),
    job("audio-browser-capture", ["node", "--test", "tests/node/rx-trace-capture.node.mjs"],
        cwd="update_manager/remote-web", tools=("node",)),
    job("audio-capture-analysis", ["python3", "tests/test-rx-audio-capture.py"]),
    job("browser-template-seam", ["node", "scripts/check-template-seam.mjs"],
        cwd="update_manager/remote-web", tools=("node",)),
    job("receive-validator", ["python3", "-W", "ignore", "tests/test-saturn-remote-validate.py", "UnitTests"], tools=("node",)),
    job("qualification-runner", ["python3", "qualification/test_run_offline.py"],
        result_format="unittest", tools=("git",), timeout=30),
    job("qualification-inputs", ["python3", "tests/test-qualification-inputs.py"],
        result_format="unittest"),
]

for directory in ["sw_tools/FPGAVersion", "sw_tools/IQdmatest", "sw_tools/codecwrite",
                  "sw_tools/spiadcread", "sw_projects/codectest"]:
    JOBS.append(job("native-" + directory.rsplit("/", 1)[1].lower(),
                    ["make", "-C", directory, "all"], tools=("cc", "make")))

# These jobs use unittest's terminal summary. Exit zero alone also means
# "all tests skipped" or "no tests discovered", neither a complete pass.
for spec in JOBS:
    if spec["name"] in {"xdma-hardening", "xdma-cdev-lifetime", "release-config",
                        "maintenance-lock", "uninstall", "release-update",
                        "release-update-flow", "audio-capture-analysis", "receive-validator"}:
        spec["result_format"] = "unittest"


def sha256(path):
    digest = hashlib.sha256()
    with path.open("rb") as stream:
        for block in iter(lambda: stream.read(1024 * 1024), b""):
            digest.update(block)
    return digest.hexdigest()


def write_json(path, value):
    temporary = path.with_suffix(path.suffix + ".tmp")
    with temporary.open("x", encoding="utf-8") as stream:
        json.dump(value, stream, indent=2, sort_keys=True)
        stream.write("\n")
        stream.flush()
        os.fsync(stream.fileno())
    temporary.replace(path)


def environment(temporary):
    # A service or an earlier experiment may have SATURN_* overrides pointing
    # at a live installation. None are inherited by these isolated fixtures.
    keep = {"PATH", "HOME", "USER", "LOGNAME", "LANG", "LANGUAGE", "TZ"}
    env = {key: value for key, value in os.environ.items()
           if key in keep or key.startswith("LC_")}
    env.update({"TMPDIR": str(temporary), "PYTHONDONTWRITEBYTECODE": "1",
                "GIT_CONFIG_NOSYSTEM": "1", "GIT_CONFIG_GLOBAL": "/dev/null",
                "GIT_TERMINAL_PROMPT": "0", "CARGO_NET_OFFLINE": "true",
                "npm_config_offline": "true"})
    # Shell fixtures call python3 themselves. Select the same interpreter as
    # this runner even when the incoming PATH contains an older system Python.
    bin_dir = temporary / "bin"
    bin_dir.mkdir(mode=0o700, parents=True)
    launcher = bin_dir / "python3"
    with launcher.open("x", encoding="utf-8") as stream:
        stream.write(f"#!/bin/sh\nexec {shlex.quote(sys.executable)} \"$@\"\n")
    launcher.chmod(0o700)
    env["PATH"] = os.pathsep.join((str(bin_dir), env.get("PATH", os.defpath)))
    return env


def git(root, *args, env=None):
    return subprocess.check_output(["git", "-c", "core.hooksPath=/dev/null", "-C",
                                    str(root), *args], env=env, text=True).strip()


def source_inventory(root, env):
    raw = subprocess.check_output(["git", "-C", str(root), "ls-files", "--stage", "-z"], env=env)
    files = []
    for record in raw.split(b"\0"):
        if not record:
            continue
        metadata, name = record.split(b"\t", 1)
        mode, blob, stage = metadata.decode().split()
        name = name.decode("utf-8")
        path = root / name
        if mode not in {"100644", "100755"} or stage != "0" or path.is_symlink() or not path.is_file():
            raise RuntimeError(f"source is not one regular tracked file: {name}")
        if bool(path.stat().st_mode & 0o111) != (mode == "100755"):
            raise RuntimeError(f"tracked executable mode does not match the source: {name}")
        files.append({"path": name, "mode": mode, "git_blob": blob,
                      "bytes": path.stat().st_size, "sha256": sha256(path)})
    return files


def tool_versions(env):
    versions = {}
    for name, args in {"git": ["--version"], "python3": ["--version"], "node": ["--version"],
                       "cc": ["--version"], "make": ["--version"], "bash": ["--version"]}.items():
        executable = shutil.which(name, path=env.get("PATH"))
        item = {"path": executable}
        if executable:
            result = subprocess.run([executable, *args], env=env, text=True,
                                    stdout=subprocess.PIPE, stderr=subprocess.STDOUT, timeout=10)
            item.update({"exit_code": result.returncode, "version": result.stdout.splitlines()[:2]})
        versions[name] = item
    return versions


def unittest_summary(log):
    # Bounded tail: fixture output can be much larger than its final summary.
    with log.open("rb") as stream:
        stream.seek(max(0, log.stat().st_size - 65536))
        tail = stream.read(65536).decode("utf-8", errors="replace")
    matches = list(re.finditer(
        r"(?m)^Ran (\d+) tests? in [^\n]+\n\s*\n(?:OK(?: \(([^\n]*)\))?|(NO TESTS RAN))\s*$", tail))
    if not matches:
        return None
    match = matches[-1]
    result = {"tests_run": int(match[1]), "skipped": 0, "expected_failures": 0}
    if match[3] and result["tests_run"] != 0:
        return None
    for field in (match[2] or "").split(","):
        if not field.strip():
            continue
        item = re.fullmatch(r"\s*(skipped|expected failures)=(\d+)\s*", field)
        if not item:
            return None
        result[item[1].replace(" ", "_")] = int(item[2])
    if result["skipped"] + result["expected_failures"] > result["tests_run"]:
        return None
    return result


def process_group_members(group, deadline):
    """Observe only the session/process group created for this one job.

    Zombies cannot execute or hold file descriptors; retain their disposition
    without confusing them with surviving workers. The runner is Linux-only.
    """
    members = []
    for entry in Path("/proc").iterdir():
        if time.monotonic() >= deadline:
            raise TimeoutError("process-group observation exceeded its deadline")
        if not entry.name.isdecimal():
            continue
        try:
            text = (entry / "stat").read_text()
            fields = text[text.rfind(")") + 2:].split()
            if int(fields[2]) == group:
                members.append({"pid": int(entry.name), "state": fields[0],
                                "session": int(fields[3])})
        except (FileNotFoundError, ProcessLookupError, PermissionError):
            continue  # A process exited between directory listing and read.
    return members


def group_exists(group):
    try:
        os.killpg(group, 0)
        return True
    except ProcessLookupError:
        return False


def cleanup_process_group(process, reason):
    """Bounded cleanup independent of whether the group leader has exited.

    Only the Popen-created start_new_session group is ever signalled. Keep a
    per-process lock/result because cancellation and the worker can meet here.
    """
    with process.qualification_cleanup_lock:
        if process.qualification_cleanup is not None:
            return process.qualification_cleanup
        group = process.pid
        report = {"process_group": group, "reason": reason, "signals": [],
                  "initial_members": [], "remaining_members": [], "complete": False}
        process.qualification_cleanup = report
        start = time.monotonic()

        observation_errors = []

        def observed(deadline):
            process.poll()  # Reap this job's leader when it has exited.
            if not group_exists(group):
                return [], True
            try:
                members = process_group_members(group, deadline)
            except (OSError, ValueError, IndexError) as error:
                if not observation_errors:
                    observation_errors.append(f"{type(error).__name__}: {error}")
                return [], False
            # An existing but invisible group is not evidence of quiescence.
            done = bool(members) and all(item["state"] == "Z" for item in members)
            return members, done

        try:
            members, done = observed(time.monotonic() + GROUP_TERM_SECONDS)
            report["initial_members"] = members
            for requested_signal, grace in ((signal.SIGTERM, GROUP_TERM_SECONDS),
                                             (signal.SIGKILL, GROUP_KILL_SECONDS)):
                if done:
                    break
                try:
                    os.killpg(group, requested_signal)
                    report["signals"].append(requested_signal.name)
                except ProcessLookupError:
                    done, members = True, []
                    break
                deadline = time.monotonic() + grace
                while True:
                    members, done = observed(deadline)
                    if done or time.monotonic() >= deadline:
                        break
                    time.sleep(min(GROUP_POLL_SECONDS, max(0, deadline - time.monotonic())))
            report.update({"complete": done, "remaining_members": members,
                           "leader_exit_code": process.poll()})
        except (OSError, ValueError, IndexError) as error:
            report["error"] = f"{type(error).__name__}: {error}"
        if observation_errors:
            report["observation_errors"] = observation_errors
        report["elapsed_seconds"] = round(time.monotonic() - start, 3)
        return report


class Runner:
    def __init__(self, root, out, env):
        self.root, self.out, self.env = root, out, env
        self.lock = threading.Lock()
        self.active = set()
        self.cancelled = threading.Event()

    def cancel(self):
        self.cancelled.set()
        with self.lock:
            active = tuple(self.active)
        for process in active:
            cleanup_process_group(process, "cancelled")

    def run(self, spec):
        log = self.out / "logs" / (spec["name"] + ".log")
        start = time.monotonic()
        missing = sorted({tool for tool in [spec["argv"][0], *spec["tools"]]
                          if not shutil.which(tool, path=self.env.get("PATH"))})
        result = {"name": spec["name"], "argv": spec["argv"], "cwd": spec["cwd"],
                  "timeout_seconds": spec["timeout_seconds"], "log": log.relative_to(self.out).as_posix(),
                  "exit_code": None}
        with log.open("x", encoding="utf-8") as stream:
            if missing:
                result.update({"status": "not_run", "missing_tools": missing})
                stream.write("Missing required executables: " + ", ".join(missing) + "\n")
            elif self.cancelled.is_set():
                result["status"] = "cancelled"
                stream.write("Run cancelled before this job started.\n")
            else:
                with self.lock:
                    if self.cancelled.is_set():
                        process = None
                    else:
                        process = subprocess.Popen(spec["argv"], cwd=self.root / spec["cwd"],
                                                   env=self.env, stdout=stream, stderr=subprocess.STDOUT,
                                                   start_new_session=True)
                        process.qualification_cleanup_lock = threading.Lock()
                        process.qualification_cleanup = None
                        self.active.add(process)
                try:
                    if process is None:
                        result["status"] = "cancelled"
                    else:
                        code = process.wait(timeout=spec["timeout_seconds"])
                        result.update({"exit_code": code, "status": "passed" if code == 0 else "failed"})
                except subprocess.TimeoutExpired:
                    cleanup_process_group(process, "deadline")
                    result.update({"exit_code": process.returncode, "status": "timed_out"})
                    stream.write("\nQualification runner terminated the process group after its deadline.\n")
                finally:
                    if process is not None:
                        cleanup = cleanup_process_group(process, "leader_exit")
                        result["process_group_cleanup"] = cleanup
                        if not cleanup["complete"]:
                            result["status"] = "cleanup_failed"
                        elif self.cancelled.is_set():
                            result["status"] = "cancelled"
                        elif result["status"] == "passed" and any(
                                item["state"] != "Z" for item in cleanup["initial_members"]):
                            # A successful leader left unfinished background
                            # work. Cleaning it prevents a leak, not a test pass.
                            result["status"] = "incomplete_descendants"
                    with self.lock:
                        self.active.discard(process)
        if result.get("status") == "passed" and spec.get("result_format") == "unittest":
            summary = unittest_summary(log)
            result["test_summary"] = summary
            if summary is None:
                result["status"] = "unrecognized_test_summary"
            elif summary["tests_run"] == 0:
                result["status"] = "no_tests_run"
            elif summary["skipped"]:
                result["status"] = "passed_with_skips"
            elif summary["expected_failures"]:
                result["status"] = "passed_with_expected_failures"
        result.update({"elapsed_seconds": round(time.monotonic() - start, 3),
                       "log_sha256": sha256(log), "log_bytes": log.stat().st_size})
        print(f"{result['status']}: {spec['name']}", flush=True)
        write_json(self.out / "jobs" / (spec["name"] + ".json"), result)
        return result


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--output", type=Path, help="New output directory, outside this repository")
    parser.add_argument("--jobs", type=int, default=3, choices=range(1, 5))
    parser.add_argument("--only", action="append", choices=[item["name"] for item in JOBS])
    parser.add_argument("--list", action="store_true", help="Print the complete hardware-free job plan")
    args = parser.parse_args()
    if args.list:
        print(json.dumps(JOBS, indent=2))
        return 0
    if args.output is None:
        parser.error("--output is required unless --list is used")
    if os.geteuid() == 0:
        parser.error("run these isolated fixture suites as an ordinary user")
    out = args.output.absolute()
    if out.exists() or out.is_symlink():
        parser.error("the output directory must not already exist")
    out = out.resolve()
    if out.is_relative_to(ROOT) or ROOT.is_relative_to(out):
        parser.error("output and source must be separate directory trees")
    out.parent.mkdir(parents=True, exist_ok=True)
    out.mkdir(mode=0o700)
    for name in ["logs", "jobs", "tmp", "empty-template"]:
        (out / name).mkdir(mode=0o700)
    env = environment(out / "tmp")
    if git(ROOT, "status", "--porcelain", "--untracked-files=all", env=env):
        raise RuntimeError("commit or remove working-tree changes before recording exact-source evidence")
    commit = git(ROOT, "rev-parse", "HEAD", env=env)
    if not re.fullmatch(r"[0-9a-f]{40}", commit):
        raise RuntimeError("expected one SHA-1 Git commit")
    work = out / "worktree"
    subprocess.run(["git", "-c", "core.hooksPath=/dev/null", "clone", "--quiet", "--no-hardlinks",
                    "--no-checkout", "--template", str(out / "empty-template"), "--", str(ROOT), str(work)],
                   env=env, check=True)
    subprocess.run(["git", "-c", "core.hooksPath=/dev/null", "-C", str(work), "checkout", "--quiet", "--detach", commit],
                   env=env, check=True)
    inventory = source_inventory(work, env)
    write_json(out / "source-files.json", inventory)
    pin = subprocess.check_output(["python3", str(work / "update_manager/saturn-bridge/scripts/source-pin.py"),
                                   str(work)], env=env, text=True).strip()
    selected = [item for item in JOBS if args.only is None or item["name"] in args.only]
    evidence = {"schema": "saturn-offline-software-evidence-v1", "git_commit": commit,
                "git_tree": git(work, "rev-parse", "HEAD^{tree}", env=env),
                "bridge_source_pin": pin, "tracked_file_count": len(inventory),
                "source_files_sha256": sha256(out / "source-files.json"),
                "started_at": datetime.now(timezone.utc).isoformat(), "tool_versions": tool_versions(env),
                "selected_jobs": [item["name"] for item in selected],
                "complete_offline_plan": len(selected) == len(JOBS),
                "scope": "isolated software fixtures and non-GUI native utility builds",
                "release_authorization": "not_evaluated",
                "target_kernel_and_physical_tests": "not_run", "results": []}
    write_json(out / "run.json", evidence)
    runner = Runner(work, out, env)
    def stop_on_signal(number, _frame):
        # Run the same bounded group cleanup as Ctrl-C. A second TERM during
        # cleanup must not interrupt it and leave workers alive.
        signal.signal(signal.SIGTERM, signal.SIG_IGN)
        raise KeyboardInterrupt(f"qualification received signal {number}")

    previous_term_handler = signal.signal(signal.SIGTERM, stop_on_signal)
    executor = None
    try:
        executor = ThreadPoolExecutor(max_workers=args.jobs)
        futures = [executor.submit(runner.run, spec) for spec in selected]
        for future in as_completed(futures):
            evidence["results"].append(future.result())
            write_json(out / "run.json", evidence)
    except BaseException as error:
        runner.cancel()
        evidence["outcome"] = "interrupted_or_runner_error"
        evidence["error_type"] = type(error).__name__
        evidence["finished_at"] = datetime.now(timezone.utc).isoformat()
        write_json(out / "run.json", evidence)
        raise
    finally:
        if executor is not None:
            executor.shutdown(wait=True, cancel_futures=True)
        signal.signal(signal.SIGTERM, previous_term_handler)
    evidence["results"].sort(key=lambda item: evidence["selected_jobs"].index(item["name"]))
    statuses = {item["status"] for item in evidence["results"]}
    evidence["outcome"] = "all_selected_passed" if statuses == {"passed"} else "incomplete_or_failed"
    evidence["finished_at"] = datetime.now(timezone.utc).isoformat()
    # Tests may produce build files, but none may edit tracked source silently.
    source_after = source_inventory(work, env)
    evidence["tracked_source_unchanged"] = source_after == inventory
    if not evidence["tracked_source_unchanged"]:
        evidence["outcome"] = "source_changed_during_tests"
    write_json(out / "run.json", evidence)
    print(json.dumps({"outcome": evidence["outcome"], "jobs": len(selected),
                      "commit": commit, "evidence": str(out / "run.json")}, indent=2))
    return 0 if evidence["outcome"] == "all_selected_passed" else 1


if __name__ == "__main__":
    try:
        raise SystemExit(main())
    except (OSError, RuntimeError, subprocess.SubprocessError) as error:
        print(f"qualification error: {error}", file=sys.stderr)
        raise SystemExit(2)
