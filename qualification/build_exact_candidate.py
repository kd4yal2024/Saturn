#!/usr/bin/env python3
"""Plan or execute the Saturn candidate's isolated build/test matrix.

The default is read-only. --execute creates a new evidence/work directory and
runs only fixed build and offline-test commands. It never installs, loads a
module, opens a radio, signs, publishes, or turns results into release approval.
"""
from __future__ import annotations

import argparse
import ctypes
from datetime import datetime, timezone
import hashlib
import importlib.util
import json
import os
from pathlib import Path, PurePosixPath
import platform
import re
import shutil
import signal
import stat
import subprocess
import sys
import tempfile
import threading
import time
import tomllib

sys.dont_write_bytecode = True
TARGETS = {"x86": "x86_64-unknown-linux-gnu", "arm": "aarch64-unknown-linux-gnu"}
CASE_CATALOG = Path(__file__).with_name("native-test-cases.json")
NATIVE_CASES = json.loads(CASE_CATALOG.read_text())["cases"]
FIXTURE_INPUTS = ("codec2", "retained-pairs", "retained-balanced", "retained-oct22",
                  "speech", "python-packages", "esbuild-modules", "opus")
GOOD = {"passed", "recorded", "passed_with_ignored_tests"}


def sha(path):
    with Path(path).open("rb") as stream:
        return hashlib.file_digest(stream, "sha256").hexdigest()


def utc():
    return datetime.now(timezone.utc).isoformat()


def save(path, value):
    temporary = path.with_suffix(path.suffix + ".tmp")
    with temporary.open("w", encoding="utf-8") as handle:
        json.dump(value, handle, indent=2, sort_keys=True)
        handle.write("\n")
        handle.flush()
        os.fsync(handle.fileno())
    temporary.replace(path)


def clean_env():
    result = {key: value for key, value in os.environ.items()
              if key in {"PATH", "HOME", "USER", "LOGNAME", "LANG", "TZ"}}
    result.update(GIT_CONFIG_NOSYSTEM="1", GIT_CONFIG_GLOBAL="/dev/null",
                  GIT_CONFIG_COUNT="2", GIT_CONFIG_KEY_0="core.hooksPath",
                  GIT_CONFIG_VALUE_0="/dev/null", GIT_CONFIG_KEY_1="core.fsmonitor",
                  GIT_CONFIG_VALUE_1="false", GIT_TERMINAL_PROMPT="0",
                  GIT_OPTIONAL_LOCKS="0", PYTHONDONTWRITEBYTECODE="1",
                  CARGO_NET_OFFLINE="true", CARGO_INCREMENTAL="0", CARGO_TERM_COLOR="never",
                  npm_config_offline="true", npm_config_audit="false",
                  npm_config_fund="false", npm_config_update_notifier="false")
    return result


def read_command(argv, *, cwd=None, env=None, timeout=20):
    return subprocess.check_output(argv, cwd=cwd, env=env or clean_env(),
                                   text=True, stderr=subprocess.STDOUT,
                                   timeout=timeout).strip()


def git(source, *args):
    return read_command(["git", "-C", str(source), *args])


def load(path, name):
    spec = importlib.util.spec_from_file_location(name, path)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


def directory_inventory(root, *, limit_bytes=2 * 1024**3, limit_files=150000):
    """A complete regular-file input snapshot; symlinks/specials are refused."""
    root = Path(root).resolve(strict=True)
    rows, size = [], 0
    for path in sorted(root.rglob("*")):
        info = path.lstat()
        if stat.S_ISDIR(info.st_mode):
            continue
        if not stat.S_ISREG(info.st_mode):
            raise ValueError(f"input contains a symlink or special file: {path}")
        size += info.st_size
        if size > limit_bytes or len(rows) >= limit_files:
            raise ValueError("input directory exceeds its configured bound")
        rows.append({"path": path.relative_to(root).as_posix(), "bytes": info.st_size,
                     "executable": bool(info.st_mode & 0o111), "sha256": sha(path)})
    raw = json.dumps(rows, sort_keys=True, separators=(",", ":")).encode()
    return {"sha256": hashlib.sha256(raw).hexdigest(), "bytes": size,
            "files": rows}


def snapshot_directory(source, destination, expected):
    before = directory_inventory(source)
    if before["sha256"] != expected:
        raise ValueError("input directory does not match its profile fingerprint")
    destination.mkdir(parents=True, exist_ok=False)
    for row in before["files"]:
        src, dst = Path(source) / row["path"], destination / row["path"]
        dst.parent.mkdir(parents=True, exist_ok=True)
        descriptor = os.open(src, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK)
        with os.fdopen(descriptor, "rb") as incoming, dst.open("xb") as outgoing:
            if not stat.S_ISREG(os.fstat(incoming.fileno()).st_mode):
                raise ValueError("snapshot input ceased to be a regular file")
            remaining = row["bytes"]
            while remaining:
                block = incoming.read(min(1024 * 1024, remaining))
                if not block:
                    raise ValueError("snapshot input was truncated")
                outgoing.write(block)
                remaining -= len(block)
            if incoming.read(1):
                raise ValueError("snapshot input grew during copying")
        dst.chmod(0o755 if row["executable"] else 0o644)
        if sha(dst) != row["sha256"]:
            raise ValueError("snapshot bytes changed during copying")
    if directory_inventory(destination)["sha256"] != expected:
        raise ValueError("completed snapshot does not match its input fingerprint")
    return before


def rust_summary(text):
    rows = re.findall(r"test result: (ok|FAILED)\. (\d+) passed; (\d+) failed; (\d+) ignored;", text)
    if not rows or sum(int(row[1]) for row in rows) == 0:
        raise ValueError("Rust command did not report any executed passing test")
    summary = {"passed": sum(int(row[1]) for row in rows),
               "failed": sum(int(row[2]) for row in rows),
               "ignored": sum(int(row[3]) for row in rows)}
    if any(row[0] != "ok" for row in rows) or summary["failed"]:
        raise ValueError("Rust test summary contains a failure")
    return summary


def ignored_inventory(text, component):
    target, found = None, []
    binary = "saturn-bridge" if component == "bridge" else "saturn-go"
    for line in text.splitlines():
        if re.search(r"Running unittests src/main\.rs ", line): target = "bin:" + binary
        elif re.search(r"Running unittests src/lib\.rs ", line): target = "lib"
        elif match := re.search(r"Running tests/([^ ]+)\.rs ", line): target = "integration:" + match[1]
        elif "Doc-tests " in line: target = "doc"
        elif re.search(r"^\s*Running ", line): target = None
        elif line.endswith(": test"):
            if target is None: raise ValueError("ignored test has no identified Cargo target")
            item = {"component": component, "target": target, "name": line[:-6]}
            if item in found: raise ValueError("ambiguous repeated ignored test identity")
            found.append(item)
    return found


def ignored_coverage(results):
    """Only actual successful --ignored executions can discharge an inventory row."""
    inventory, errors, required = [], [], []
    for component, suite in (("bridge", "bridge-native-suite"), ("manager", "manager-suite")):
        if suite not in results:
            continue
        listing = results.get(component + "-ignored-inventory", {})
        if listing.get("status") != "recorded":
            errors.append(component + " ignored inventory was not recorded")
            continue
        rows = listing.get("ignored_tests", [])
        count = results[suite].get("test_summary", {}).get("ignored")
        if count is None or count != len(rows):
            errors.append(component + " default-suite ignored count differs from its inventory")
        inventory.extend(rows)
    covered = []
    for record in results.values():
        if record.get("status") != "passed": continue
        action = record.get("action")
        if action in {"native-selected", "display-profile"}:
            rows = [i for i in inventory if i["component"] == "bridge" and i["target"] == "bin:saturn-bridge"
                    and (i["name"] == record["test"] or i["name"].endswith("::" + record["test"]))]
        elif action == "replay":
            rows = [i for i in inventory if i["component"] == "bridge" and i["target"] == "integration:" + record["test"]]
        elif action == "manager-perf":
            rows = [i for i in inventory if i["component"] == "manager" and i["target"] == "bin:saturn-go"
                    and (i["name"] == "perf_executable_hash_ab" or i["name"].endswith("::perf_executable_hash_ab"))]
        else: continue
        summary = record.get("test_summary", {})
        expected_count = len(record.get("profile_case_results", [])) if action == "display-profile" else len(rows)
        if not rows or (action == "display-profile" and (expected_count != 9 or record.get("unique_ignored_tests_executed") != rows)) or summary.get("passed") != expected_count or summary.get("ignored") != 0:
            errors.append(record["name"] + " executed-test count does not match identified ignored cases")
        else:
            for row in rows:
                if row not in covered: covered.append(row)
    unresolved = [row for row in inventory if row not in covered]
    return {"inventory": inventory, "executed": covered, "unresolved": unresolved,
            "errors": errors, "complete": not errors and not unresolved,
            "scope": "Actual ignored-test executions only; no exclusion or review approval is inferred."}


def process_table():
    rows = {}
    for directory in Path("/proc").iterdir():
        if not directory.name.isdecimal(): continue
        try:
            raw = (directory / "stat").read_text()
            fields = raw[raw.rfind(")") + 2:].split()
            rows[int(directory.name)] = {"pid": int(directory.name), "state": fields[0],
                                         "ppid": int(fields[1]), "session": int(fields[3]),
                                         "start_ticks": int(fields[19])}
        except (FileNotFoundError, ProcessLookupError): continue
    return rows


def descendants():
    table, pending, result = process_table(), [os.getpid()], []
    while pending:
        parent = pending.pop()
        for row in table.values():
            if row["ppid"] == parent:
                result.append(row); pending.append(row["pid"])
    return result


def enable_subreaper():
    if not hasattr(os, "pidfd_open") or not hasattr(signal, "pidfd_send_signal"):
        raise RuntimeError("Linux pidfd APIs are required for command-tree cleanup")
    libc = ctypes.CDLL(None, use_errno=True)
    libc.prctl.argtypes = [ctypes.c_int, ctypes.c_ulong, ctypes.c_ulong, ctypes.c_ulong, ctypes.c_ulong]
    libc.prctl.restype = ctypes.c_int
    if libc.prctl(36, 1, 0, 0, 0) != 0:
        raise OSError(ctypes.get_errno(), "PR_SET_CHILD_SUBREAPER failed")
    existing = descendants()
    if any(row["state"] != "Z" for row in existing):
        raise RuntimeError("controller already owns a live child; concurrent/unrelated children are not admitted")
    return {(row["pid"], row["start_ticks"]) for row in existing}


def wait_with_orphan_reaping(process, baseline, timeout):
    """Reap adopted children while preserving Popen's ownership of the leader."""
    existing = {pid for pid, _ in baseline}
    children = Path(f"/proc/self/task/{os.getpid()}/children")
    deadline = time.monotonic() + timeout
    while True:
        try:
            return process.wait(timeout=max(0, min(0.05, deadline - time.monotonic())))
        except subprocess.TimeoutExpired:
            for entry in children.read_text().split():
                pid = int(entry)
                if pid != process.pid and pid not in existing:
                    try:
                        os.waitpid(pid, os.WNOHANG)
                    except ChildProcessError:
                        pass
            if time.monotonic() >= deadline:
                raise


def signal_owned(row, number):
    """A pidfd plus start-time recheck prevents signalling a reused numeric PID."""
    try:
        fd = os.pidfd_open(row["pid"])
    except ProcessLookupError:
        return False
    try:
        current = process_table().get(row["pid"])
        if current is None or current["start_ticks"] != row["start_ticks"] or current["state"] == "Z":
            return False
        signal.pidfd_send_signal(fd, number, None, 0)
        return True
    except ProcessLookupError:
        return False
    finally:
        os.close(fd)


def cleanup_command_tree(process, qual, baseline, reason):
    """Supervise descendants across nested setsid(), including adopted orphans."""
    existing = getattr(process, "saturn_tree_cleanup", None)
    if existing is not None: return existing
    started, signals, errors = time.monotonic(), [], []
    def observe():
        process.poll()
        current = [row for row in descendants() if (row["pid"], row["start_ticks"]) not in baseline]
        for row in current:
            if row["state"] == "Z" and row["pid"] != process.pid:
                try: os.waitpid(row["pid"], os.WNOHANG)
                except ChildProcessError: pass
        return [row for row in current if row["state"] != "Z"]
    try:
        initial = observe()
    except (OSError, ValueError, IndexError) as error:
        # Still retire the directly owned process group when a tree observation
        # fails, but never claim complete descendant cleanup from that alone.
        group = qual.cleanup_process_group(process, reason)
        report = {"scope": "owned command tree", "reason": reason, "initial_members": [],
                  "remaining_members": [], "complete": False, "outer_process_group": group,
                  "observation_errors": [str(error)]}
        process.saturn_tree_cleanup = report
        return report
    report = {"scope": "owned command tree with Linux subreaper and pidfds", "reason": reason,
              "process_group": process.pid, "initial_members": initial, "signals": signals,
              "remaining_members": [], "complete": False}
    try:
        # The wrapper may be cleaning its own nested groups and writing receipts.
        # Give it more than the reviewed inner helper's two-second maximum grace.
        if process.poll() is None:
            leader = next((row for row in initial if row["pid"] == process.pid), None)
            if leader and signal_owned(leader, signal.SIGTERM): signals.append({"pid": process.pid, "signal": "SIGTERM", "phase": "wrapper-grace"})
            deadline = time.monotonic() + 4.0
            while process.poll() is None and time.monotonic() < deadline:
                observe(); time.sleep(0.025)
        report["outer_process_group"] = qual.cleanup_process_group(process, reason)
        # Any independently sessioned descendant is still parented beneath this
        # subreaper. Drain it even if the wrapper died before finishing its cleanup.
        for number in (signal.SIGTERM, signal.SIGKILL):
            deadline = time.monotonic() + 1.0
            signalled = set()
            while True:
                remaining = observe()
                if not remaining: break
                for row in remaining:
                    identity = (row["pid"], row["start_ticks"])
                    if identity not in signalled and signal_owned(row, number):
                        signalled.add(identity); signals.append({"pid": row["pid"], "signal": number.name, "phase": "owned-descendants"})
                if time.monotonic() >= deadline: break
                time.sleep(0.025)
        report["remaining_members"] = observe()
        report["complete"] = not report["remaining_members"] and report["outer_process_group"]["complete"]
    except (OSError, ValueError, IndexError) as error:
        errors.append(str(error))
    report.update(elapsed_seconds=round(time.monotonic() - started, 3), leader_exit_code=process.poll())
    if errors: report["observation_errors"] = errors
    process.saturn_tree_cleanup = report
    return report


def jobs():
    result = []
    def add(name, action, deps=(), needs=(), **options):
        result.append(dict(name=name, action=action, dependencies=list(deps),
                           prerequisites=list(needs), **options))
    add("prepare-bridge-inputs", "prepare", needs=("package",))
    add("prepare-manager-vendor", "manager-vendor", needs=("manager_vendor",))
    add("snapshot-browser-cache", "npm-cache", needs=("npm_cache",))
    for name in FIXTURE_INPUTS:
        add("snapshot-" + name, "fixture-snapshot", needs=("fixture:" + name,), fixture=name)
    for component in ("bridge", "manager"):
        prep = "prepare-bridge-inputs" if component == "bridge" else "prepare-manager-vendor"
        for target in TARGETS:
            for repeat in (1, 2):
                add(f"{component}-{target}-build-{repeat}", "build", (prep,),
                    ("rust", "native" if component == "bridge" else "manager_tools",
                     "x86_host", *(["arm"] if target == "arm" else [])),
                    component=component, target=target, target_triple=TARGETS[target], repeat=repeat)
            add(f"{component}-{target}-reproducibility", "compare",
                (f"{component}-{target}-build-1", f"{component}-{target}-build-2"),
                component=component, target=target)
        add(f"{component}-format", "fmt", needs=("rust_format",), component=component)
        add(f"{component}-clippy", "clippy", (prep,),
            ("rust_clippy", "native" if component == "bridge" else "manager_tools", "x86_host"), component=component)
    add("native-observer", "observer", ("prepare-bridge-inputs",), ("native",))
    add("native-wisdom", "wisdom", ("bridge-x86-build-1",), ("x86_host",))
    native_deps = ("prepare-bridge-inputs", "native-observer", "native-wisdom")
    add("bridge-native-suite", "native-suite", native_deps, ("rust", "x86_host"))
    add("bridge-stub-suite", "stub-suite", ("prepare-bridge-inputs",), ("rust", "x86_host"))
    add("bridge-ignored-inventory", "ignored-inventory", native_deps, ("rust", "x86_host"), component="bridge")
    add("stage-native-browser", "stage-browser", ("browser-build-1",))
    add("generate-timing-pcm", "timing-pcm", ("browser-build-1",), ("node",))
    add("experiment-python-runtime", "experiment-runtime", ("snapshot-python-packages",), ("experiment_python",))
    add("generate-browser-corpus", "browser-corpus", ("stage-native-browser", "snapshot-speech", "snapshot-esbuild-modules", "snapshot-opus", "experiment-python-runtime"), ("node", "experiment_chrome"))
    for index, case in enumerate(NATIVE_CASES, 1):
        kind, deps, needs = case["kind"], [*native_deps, "bridge-ignored-inventory"], ["rust", "x86_host"]
        if kind in {"node", "chromium", "browser-speech", "browser-ui", "display"}: needs += ["node"]
        if kind in {"chromium", "display"}: needs += ["chromium"]
        if kind in {"chromium", "browser-speech", "browser-ui", "display"}: deps += ["stage-native-browser"]
        if kind in {"codec2", "retained-pairs", "retained-balanced", "retained-oct22"}: deps += ["snapshot-" + kind]
        if kind == "browser-corpus": deps += ["generate-browser-corpus"]
        if kind in {"browser-speech", "browser-ui"}:
            deps += ["snapshot-speech", "experiment-python-runtime"]
            needs += ["experiment_chrome"]
        if kind == "browser-speech": deps += ["snapshot-esbuild-modules"]
        if kind == "timing": deps += ["generate-timing-pcm"]
        add(f"bridge-native-selected-{index:02}", "display-profile" if kind == "display" else "native-selected", deps,
            needs, **case)
    for test in ("replay_e2e", "replay_rx_state", "replay_transport_screen"):
        add(f"bridge-{test.replace('_', '-')}", "replay", native_deps,
            ("rust", "x86_host"), test=test)
    add("manager-suite", "manager-suite", ("prepare-manager-vendor",), ("rust", "manager_tools", "x86_host"), component="manager")
    add("manager-ignored-inventory", "ignored-inventory", ("prepare-manager-vendor",),
        ("rust", "x86_host"), component="manager")
    add("manager-executable-hash-test", "manager-perf", ("manager-x86-build-1", "prepare-manager-vendor"), ("rust", "x86_host"), component="manager")
    for repeat in (1, 2):
        add(f"browser-build-{repeat}", "browser", ("snapshot-browser-cache",), ("node",), component="browser", target_triple="browser-es2020", repeat=repeat)
    add("browser-reproducibility", "compare", ("browser-build-1", "browser-build-2"), component="browser")
    for repeat in (1, 2):
        add(f"xdma-arm-build-{repeat}", "kernel", needs=("kernel",), component="xdma", target="arm", target_triple="aarch64-linux-gnu", repeat=repeat)
    add("xdma-arm-reproducibility", "compare", ("xdma-arm-build-1", "xdma-arm-build-2"), component="xdma")
    add("visudo-integration", "visudo", needs=("visudo",))
    add("full-host-fixtures", "host-fixtures", needs=("visudo", "host_tools"))
    # Dependency order, not declaration position, determines execution. Browser
    # native tests depend on browser build jobs declared later in this table.
    ordered, pending, names = [], result[:], {j["name"] for j in result}
    if len(names) != len(result): raise ValueError("duplicate job name")
    if any(d not in names for j in result for d in j["dependencies"]): raise ValueError("unknown job dependency")
    while pending:
        ready = [j for j in pending if all(d in {i["name"] for i in ordered} for d in j["dependencies"])]
        if not ready: raise ValueError("cyclic job dependency")
        ordered.extend(ready)
        pending = [j for j in pending if j not in ready]
    return ordered


def command_templates(j):
    """Symbolic plan commands. Executed argv/cwd are recorded without a shell."""
    action, component = j["action"], j.get("component", "bridge")
    target = TARGETS.get(j.get("target", "x86"), "x86_64-unknown-linux-gnu")
    cargo = ["<rust_bin>/cargo"]
    common = ["--offline", "--locked", "--target", target]
    features = ["--features", "managed-puresignal"] if component == "bridge" else []
    if action == "prepare": return [["python3", "qualification/prepare_bridge_inputs.py", "--inputs", "<package>/inputs", "--output", "<run>/bridge-inputs"]]
    if action in {"manager-vendor", "npm-cache", "fixture-snapshot"}: return [["INTERNAL", "fingerprint, bounded regular-file snapshot, verify exact snapshot", j.get("fixture", action)]]
    if action == "stage-browser": return [["INTERNAL", "verify browser-build-1 output receipts and copy exact dist files into the unchanged tests-bridge checkout"]]
    if action == "timing-pcm": return [["<browser-build-1>/node_modules/.bin/vite-node", "scripts/generate-ps-timing.mts", "<run>/artifacts/timing-stimulus"]]
    if action == "experiment-runtime": return [["<experiment_python>", "-c", "verify exact playwright/numpy/scipy versions and origins in the pinned private package snapshot"]]
    if action == "browser-corpus": return [["<experiment_python>", "experiments/run_ps_browser.py", "--speech", "<snapshot-speech>/<wav>", "--output", "<run>/artifacts/browser-corpus"]]
    if action == "display-profile": return [cargo + ["test", *common, *features, "--bin", "saturn-bridge", "--no-run", "--message-format=json"], ["<node>", "scripts/profile-display.mjs", "--bridge-test-binary=<Cargo-reported-test-executable>", "--output=<new-profile-dir>", "--engines=main,worker,spectrum"]]
    if action == "build" and component == "bridge": return [["python3", "qualification/build_bridge_offline.py", "--source-root", "<clean-clone>", "--prepared-inputs", "<run>/bridge-inputs", "--toolchain-bin", "<rust_bin>", "--target", target, "--output", "<new-build-output>", "--build", "<explicit ARM sysroot/linker when applicable>"]]
    if action == "build": return [cargo + ["build", *common, "--release"]]
    if action == "fmt": return [cargo + ["fmt", "--all", "--", "--check"]]
    if action == "clippy": return [cargo + ["clippy", *common, *features, "--all-targets", "--", "-D", "clippy::correctness", "-D", "clippy::suspicious"]]
    if action == "observer": return [["cc", "-c", "-O2", "-I<prepared>/native/x86_64", "tests/support/puresignal-native-observer.c", "-o", "<run>/native-test-observer.o"]]
    if action == "wisdom": return [["<built-Bridge>", "--generate-fftw-wisdom", "<run>/native-test.wisdom"], ["<built-Bridge>", "--validate-fftw-wisdom", "<run>/native-test.wisdom"]]
    if action in {"native-suite", "stub-suite", "manager-suite", "native-selected", "replay", "manager-perf", "ignored-inventory"}:
        command = cargo + ["test", *common, *(features if action != "stub-suite" else [])]
        if action == "native-selected":
            if j["kind"] == "release": command += ["--release"]
            command += ["--bin", "saturn-bridge", "<inventory-full-name-for:" + j["test"] + ">"]
        if action == "replay": command += ["--release", "--test", j["test"]]
        if action == "manager-perf": command += ["perf_executable_hash_ab"]
        command += ["--"]
        command += ["--list", "--ignored"] if action == "ignored-inventory" else (["--ignored", "--nocapture", "--test-threads=1", *(["--exact"] if action == "native-selected" else [])] if action in {"native-selected", "replay", "manager-perf"} else ["--test-threads=1"])
        if action == "native-selected" and j["kind"] == "release": command.remove("--ignored")
        return [command]
    if action == "browser": return [["<npm>", "ci", "--offline", "--no-audit", "--no-fund"], ["<npm>", "run", "typecheck"], ["<npm>", "run", "check:seam"], ["<npm>", "test", "--", "--reporter=json", "--outputFile", "<vitest-report>"], ["<npm>", "run", "build"]]
    if action == "kernel": return [["make", "-s", "-C", "<exact-kernel-build>", "kernelrelease"], ["make", "-C", "<clone>/linuxdriver/xdma", "KDIR=<exact-kernel-build>", "<recorded ARCH/CROSS_COMPILE/KBUILD_* environment>"], ["modinfo", "<built-xdma.ko>"], ["readelf", "-h", "-l", "-d", "-V", "<built-xdma.ko>"]]
    if action == "visudo": return [["python3", "tests/test-saturn-release-config.py", "SudoersTests.test_the_fragment_is_valid_sudoers_syntax", "-v"]]
    if action == "host-fixtures": return [["python3", "qualification/run_offline.py", "--output", "<new-evidence>", "--jobs", "3"]]
    if action == "compare": return [["INTERNAL", "rehash both outputs and compare normalized relative names, sizes, modes and SHA-256 values"]]
    raise ValueError("missing command template")


class Matrix:
    def __init__(self, source, package, profile, output, expected_commit):
        self.source, self.package, self.profile = source, package, profile
        self.out, self.expected = output, expected_commit
        self.environment = clean_env()
        self.qual = load(source / "qualification/run_offline.py", "saturn_build_cleanup")
        self.prep = load(source / "qualification/prepare_bridge_inputs.py", "saturn_build_inputs")
        self.source_files = self.qual.source_inventory(source, self.environment)
        self.identity = {"commit": git(source, "rev-parse", "HEAD"),
                         "tree": git(source, "rev-parse", "HEAD^{tree}"),
                         "bridge_source_pin": read_command([sys.executable, str(source / "update_manager/saturn-bridge/scripts/source-pin.py"), str(source)])}
        if self.identity["commit"] != expected_commit or git(source, "status", "--porcelain"):
            raise ValueError("source must be the expected clean commit, including untracked files")
        for case in NATIVE_CASES:
            if sha(source / case["source_path"]) != case["source_sha256"]:
                raise ValueError("source-specific native test catalog needs review for this source: " + case["source_path"])
        self.epoch = git(source, "show", "-s", "--format=%ct", "HEAD")
        self.tools = {}
        self.requirements = {}
        self.results = {}
        self.active = None
        self.interrupted = None
        self.launching = False
        self.cleaning = False
        self.preflight()

    def required(self, key, checks):
        self.requirements[key] = [message for ok, message in checks if not ok]

    def tool(self, key, path, version_args=("--version",), expected_prefix=None, exact=False):
        if not path:
            return False
        p = Path(path).absolute()
        if not p.is_file() or not os.access(p, os.X_OK) or p.resolve().name == "rustup":
            return False
        value = {"path": str(p), "sha256": sha(p)}
        try:
            value["version"] = read_command([str(p), *version_args]).splitlines()[:3]
            value["accepted_version"] = bool(value["version"]) and (
                expected_prefix is None or (value["version"][0] == expected_prefix if exact
                                            else value["version"][0].startswith(expected_prefix)))
        except (OSError, subprocess.SubprocessError) as error:
            value.update(accepted_version=False, error=str(error))
        self.tools[key] = value
        return value["accepted_version"]

    def preflight(self):
        p = self.profile
        rust = Path(p["rust_bin"]) if p.get("rust_bin") else None
        rust_version = tomllib.loads((self.source / "rust-toolchain.toml").read_text())["toolchain"]["channel"]
        checks = []
        for name in ("cargo", "rustc"):
            prefix = "rustc " + rust_version + " " if name == "rustc" else p.get("expected_cargo_version") or "cargo "
            ok = self.tool(name, rust / name if rust else None, expected_prefix=prefix)
            checks.append((ok, f"actual installed {name} {rust_version} required in profile rust_bin"))
        self.required("rust", checks)
        self.required("rust_format", checks + [(self.tool("rustfmt", rust / "rustfmt" if rust else None), "installed rustfmt required")])
        self.required("rust_clippy", checks + [(self.tool("cargo-clippy", rust / "cargo-clippy" if rust else None), "installed cargo-clippy required")])
        self.required("package", [(self.package.is_dir() and (self.package / "inputs/PROVENANCE.json").is_file(), "verified candidate package inputs required")])
        self.required("manager_vendor", [(bool(p.get("manager_vendor_directory")) and Path(p["manager_vendor_directory"]).is_dir(), "reviewed complete Manager Cargo vendor directory required"),
                                         (bool(re.fullmatch(r"[0-9a-f]{64}", p.get("manager_vendor_tree_sha256") or "")), "Manager vendor directory fingerprint required")])
        self.required("npm_cache", [(bool(p.get("npm_cache_directory")) and Path(p["npm_cache_directory"]).is_dir(), "complete offline npm cache required"),
                                    (bool(re.fullmatch(r"[0-9a-f]{64}", p.get("npm_cache_tree_sha256") or "")), "npm cache directory fingerprint required")])
        node_ok = self.tool("node", p.get("node"), expected_prefix=p.get("expected_node_version") or "<version-not-pinned>", exact=True)
        npm_ok = self.tool("npm", p.get("npm"), expected_prefix=p.get("expected_npm_version") or "<version-not-pinned>", exact=True)
        self.required("node", [(node_ok and npm_ok, "recorded Node/npm executables and exact expected version prefixes required")])
        self.required("chromium", [(self.tool("chromium", p.get("chromium"), expected_prefix=p.get("expected_chromium_version") or "<version-not-pinned>", exact=True), "recorded Chrome/Chromium path and exact version required for Node CDP fixtures")])
        self.required("experiment_chrome", [(self.tool("experiment-chrome", "/usr/bin/google-chrome", expected_prefix=p.get("expected_experiment_chrome_version") or "<version-not-pinned>", exact=True), "source Python fixtures require /usr/bin/google-chrome and its exact recorded version")])
        self.required("experiment_python", [(self.tool("experiment-python", p.get("experiment_python"), expected_prefix=p.get("expected_experiment_python_version") or "<version-not-pinned>", exact=True), "recorded Python executable and exact version required for speech experiments")])
        for name in FIXTURE_INPUTS:
            item = p.get("fixtures", {}).get(name, {})
            self.required("fixture:" + name, [(bool(item.get("directory")) and Path(item["directory"]).is_dir(), "reviewed " + name + " directory required"),
                                              (bool(re.fullmatch(r"[0-9a-f]{64}", item.get("tree_sha256") or "")), name + " directory fingerprint required")])
        ordinary_path = os.environ.get("PATH", "") + ":/usr/sbin:/sbin"
        def available(name):
            executable = shutil.which(name, path=ordinary_path)
            if executable:
                self.tools.setdefault(name, {"path": executable, "sha256": sha(executable)})
            return executable
        self.required("native", [(bool(available(n)), f"build-host {n} required") for n in ("cc", "ar", "nm", "sha256sum", "readelf")])
        self.required("manager_tools", [(bool(available(n)), f"Manager native dependency tool {n} required") for n in ("cc", "ar", "cmake", "perl", "pkg-config")])
        self.required("host_tools", [(bool(available(n)), f"host fixture tool {n} required") for n in ("cc", "make", "bash", "jq", "flock", "node")])
        self.required("visudo", [(bool(available("visudo")), "real visudo executable required; this check must not skip")])
        self.required("x86_host", [(platform.system() == "Linux" and platform.machine() == "x86_64", "native matrix must execute on Linux x86-64")])
        arm = p.get("aarch64", {})
        self.required("arm", [(bool(arm.get("sysroot")) and Path(arm["sysroot"]).is_dir(), "ARM sysroot required"),
                              (bool(arm.get("linker")) and Path(arm["linker"]).is_file(), "ARM target linker required"),
                              (bool(arm.get("ar")) and Path(arm["ar"]).is_file(), "ARM target ar required"),
                              (Path("/usr/bin/clang").is_file(), "candidate build.rs requires /usr/bin/clang")])
        k = p.get("kernel", {})
        self.required("kernel", [(bool(k.get("build_directory")) and Path(k["build_directory"]).is_dir(), "exact prepared G2 kernel build directory required"),
                                  (bool(k.get("input_manifest")) and Path(k["input_manifest"]).is_file(), "reviewed kernel file SHA-256 manifest required"),
                                  (bool(re.fullmatch(r"[0-9a-f]{64}", k.get("input_manifest_sha256") or "")), "kernel input manifest SHA-256 required"),
                                  (k.get("expected_release") == "6.18.50+rpt-rpi-v8", "recorded G2 kernel release must be 6.18.50+rpt-rpi-v8"),
                                  (bool(k.get("cross_compile")) and Path(k.get("compiler", k["cross_compile"] + "gcc")).is_file(), "recorded ARM64 kernel cross compiler required"),
                                  (bool(k.get("expected_compiler_version")), "recorded kernel compiler version prefix required"),
                                  (bool(available("make")) and bool(available("modinfo")) and bool(available("readelf")), "make, modinfo and readelf required")])

    def plan(self):
        return {"schema": "saturn-exact-build-matrix-v1", "mode": "read-only-plan", "executed": False,
                "source": self.identity, "source_files": len(self.source_files),
                "controller_sha256": sha(__file__), "test_catalog_sha256": sha(CASE_CATALOG), "requirements": self.requirements,
                "tools": self.tools, "jobs": [{**j, "command_templates": command_templates(j)} for j in jobs()],
                "canonical_profile_sha256": hashlib.sha256(json.dumps(self.profile, sort_keys=True, separators=(",", ":")).encode()).hexdigest(),
                "release_authorization": "not_evaluated", "physical_tests": "not_executed",
                "coverage_note": "Every source-catalogued ignored test is scheduled with explicit actual fixture prerequisites. Cargo inventories are reconciled with executed target/name identities; unresolved cases prevent completed full-suite evidence. Browser audit, target-kernel KASAN/lockdep, hardware and image tests remain separate required work."}

    def clone(self, name):
        destination = self.out / "worktrees" / name
        if destination.exists():
            if git(destination, "rev-parse", "HEAD") != self.expected:
                raise ValueError("worktree identity changed")
            return destination
        read_command(["git", "-c", "core.hooksPath=/dev/null", "clone", "--no-hardlinks", "--quiet", str(self.source), str(destination)], timeout=60)
        read_command(["git", "-C", str(destination), "checkout", "--detach", self.expected])
        if self.qual.source_inventory(destination, self.environment) != self.source_files:
            raise ValueError("fresh clone does not match exact source inventory")
        return destination

    def env(self, clone, component="bridge", target="x86", test=False):
        p, e = self.profile, clean_env()
        paths = [str(p.get("rust_bin") or ""), str(Path(p["node"]).parent) if p.get("node") else "",
                 str(Path(p["npm"]).parent) if p.get("npm") else "", "/usr/local/bin", "/usr/bin", "/bin", "/usr/sbin", "/sbin"]
        e["PATH"] = ":".join(x for x in paths if x)
        e.update(LANG="C.UTF-8", SOURCE_DATE_EPOCH=self.epoch,
                 SATURN_BUILD_COMMIT=self.expected, SATURN_BUILD_DIRTY="false",
                 TMPDIR=str(self.out / "tmp"), RUSTC=str(Path(p.get("rust_bin") or "/missing") / "rustc"))
        target_dir = self.out / "targets" / (clone.name + ("-tests" if test else ""))
        # rustc uses the last matching mapping: specific roots follow the parent.
        flags = ["--remap-path-prefix", f"{self.out}=/saturn/work",
                 "--remap-path-prefix", f"{clone}=/saturn/source",
                 "--remap-path-prefix", f"{target_dir}=/saturn/target"]
        if target == "arm":
            arm = p["aarch64"]
            flags += ["-C", f"link-arg=--sysroot={arm['sysroot']}"]
            e.update(CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_LINKER=arm["linker"],
                     CC_aarch64_unknown_linux_gnu=arm["linker"], AR_aarch64_unknown_linux_gnu=arm["ar"],
                     CFLAGS_aarch64_unknown_linux_gnu="--sysroot=" + arm["sysroot"],
                     SATURN_ARM_SYSROOT=arm["sysroot"])
        if component == "bridge":
            native = self.out / "bridge-inputs/native" / ("aarch64" if target == "arm" else "x86_64")
            e.update(CARGO_HOME=str(self.out / "bridge-inputs/cargo-home"), SATURN_WDSP_DIR=str(native),
                     SATURN_BRIDGE_SOURCE_PIN=self.identity["bridge_source_pin"],
                     SATURN_BRIDGE_WDSP_FLAVOR="wdsp2-2.11", SATURN_BRIDGE_WDSP_COMMIT="e69de50d1d702216098019013899ad87534c64e0",
                     SATURN_BRIDGE_TARGET_CPU="cortex-a72" if target == "arm" else "x86-64")
            flags += ["-C", "target-cpu=" + ("cortex-a72" if target == "arm" else "x86-64")]
            if test:
                flags += ["-C", "link-arg=" + str(self.out / "native-test-observer.o")]
                e.update(SATURN_BRIDGE_FFTW_WISDOM_PATH=str(self.out / "native-test.wisdom"),
                         SATURN_REPLAY_E2E_WISDOM=str(self.out / "native-test.wisdom"))
        else:
            e["CARGO_HOME"] = str(self.out / "manager-cargo-home")
        e["CARGO_ENCODED_RUSTFLAGS"] = "\x1f".join(flags)
        e["CARGO_TARGET_DIR"] = str(target_dir)
        return e

    def command(self, record, argv, cwd, env=None, timeout=None):
        argv = [str(x) for x in argv]
        env = dict(env or self.environment)
        if getattr(self, "short_temp", None):
            env["TMPDIR"] = str(self.short_temp)
        index = len(record.setdefault("commands", [])) + 1
        log = self.out / "logs" / f"{record['name']}-{index:02}.log"
        item = {"argv": argv, "cwd": str(cwd), "log": str(log.relative_to(self.out)),
                "started_at": utc(), "state": "running",
                "environment": {k: v for k, v in env.items() if k not in {"HOME", "USER", "LOGNAME"}},
                "timeout_seconds": timeout or self.profile.get("command_timeout_seconds", 3600)}
        executable = shutil.which(argv[0], path=env.get("PATH"))
        if executable:
            item["executable"] = {"path": executable, "sha256": sha(executable)}
        record["commands"].append(item)
        save(self.out / "jobs" / (record["name"] + ".json"), record)
        process, baseline = None, None
        try:
            with log.open("w") as output:
                self.launching = True
                baseline = enable_subreaper()
                process = subprocess.Popen(argv, cwd=cwd, env=env,
                                           stdin=subprocess.DEVNULL, stdout=output, stderr=subprocess.STDOUT, start_new_session=True)
                process.qualification_cleanup_lock = threading.Lock()
                process.qualification_cleanup = None
                self.active = process
                item["process_group"] = process.pid
                save(self.out / "jobs" / (record["name"] + ".json"), record)
                self.launching = False
                if self.interrupted:
                    raise KeyboardInterrupt(f"signal {self.interrupted}")
                code = wait_with_orphan_reaping(process, baseline, item["timeout_seconds"])
            self.cleaning = True
            cleanup = cleanup_command_tree(process, self.qual, baseline, "leader_exit")
            self.cleaning = False
            item.update(exit_code=code, cleanup=cleanup)
            if self.interrupted:
                raise KeyboardInterrupt(f"signal {self.interrupted}")
            if code or not cleanup["complete"] or any(x["state"] != "Z" for x in cleanup["initial_members"]):
                raise RuntimeError(f"command failed or left live descendants: exit {code}")
            item["state"] = "completed"
        except BaseException as error:
            item.update(state="interrupted" if isinstance(error, (KeyboardInterrupt, SystemExit)) else "failed",
                        error=str(error))
            raise
        finally:
            self.launching = False
            self.cleaning = True
            if process is not None:
                item["cleanup"] = cleanup_command_tree(process, self.qual, baseline, item["state"])
            self.active = None
            item.update(finished_at=utc(), log_sha256=sha(log), log_bytes=log.stat().st_size)
            save(self.out / "jobs" / (record["name"] + ".json"), record)
            self.cleaning = False
        if self.interrupted:
            raise KeyboardInterrupt(f"signal {self.interrupted}")
        return log.read_text(errors="replace")

    def artifact(self, path, elf=False):
        if path.is_symlink() or not path.is_file() or not path.stat().st_size:
            raise ValueError(f"expected regular output is missing: {path}")
        value = {"path": str(path.relative_to(self.out)), "bytes": path.stat().st_size,
                 "mode": oct(stat.S_IMODE(path.stat().st_mode)), "sha256": sha(path)}
        if elf:
            value["elf"] = read_command(["readelf", "-h", "-l", "-d", "-V", str(path)])
        return value

    def fixture_directory(self, name):
        return self.out / "fixture-inputs" / name

    def experiment_env(self, env, speech=False, opus=False):
        env.update(PYTHONPATH=str(self.fixture_directory("python-packages")), PYTHONNOUSERSITE="1")
        if speech:
            env["NODE_PATH"] = str(self.fixture_directory("esbuild-modules"))
        if opus:
            env["LD_LIBRARY_PATH"] = str(self.fixture_directory("opus"))
        return env

    def speech_file(self):
        name = self.profile.get("fixtures", {}).get("speech", {}).get("wav")
        if not name or PurePosixPath(name).is_absolute() or ".." in PurePosixPath(name).parts or "\\" in name:
            raise ValueError("speech fixture requires a safe relative wav filename")
        path = self.fixture_directory("speech") / name
        if not path.is_file(): raise ValueError("recorded speech WAV is missing")
        return path

    def native_test_identity(self, name):
        cases = self.results.get("bridge-ignored-inventory", {}).get("ignored_tests", [])
        matches = [row for row in cases if row["target"] == "bin:saturn-bridge" and
                   (row["name"] == name or row["name"].endswith("::" + name))]
        if len(matches) != 1: raise ValueError("selected ignored test does not have one actual target/name identity: " + name)
        return matches[0]

    def configure_native_fixture(self, j, record, env, clone):
        kind = j["kind"]
        output = self.out / "artifacts" / (j["name"] + "-fixture")
        if kind in {"chromium", "display"}: env["CHROMIUM"] = self.profile["chromium"]
        if kind == "chromium": env["SATURN_PS_BROWSER_EVIDENCE"] = str(output)
        if kind == "codec2":
            directory = self.fixture_directory(kind)
            library = next((directory / n for n in ("libcodec2.so.1.2", "libcodec2.so.1.0") if (directory / n).is_file()), None)
            if library is None: raise ValueError("pinned Codec2 snapshot lacks ABI 1.2 or 1.0")
            env.update(LD_LIBRARY_PATH=str(directory), LD_DEBUG="libs")
            record["expected_codec2_library"] = self.artifact(library)
        input_env = {"retained-pairs": "SATURN_PS_RETAINED_PAIRS_DIR", "retained-balanced": "SATURN_PS_BALANCED_RETAINED_DIR", "retained-oct22": "SATURN_PS_OCT22_PAIRS"}
        if kind in input_env: env[input_env[kind]] = str(self.fixture_directory(kind))
        if kind in {"retained-balanced", "retained-oct22"}:
            output.mkdir()
            env["SATURN_PS_BALANCED_REVIEW_OUTPUT" if kind == "retained-balanced" else "SATURN_PS_OCT22_REVIEW_OUTPUT"] = str(output)
        if kind == "timing":
            env.update(SATURN_PS_TIMING_PCM=str(self.out / "artifacts/timing-stimulus/timing.pcm-f32le"),
                       SATURN_PS_TIMING_OUTPUT_DIR=str(output))
        if kind == "browser-corpus": env["PS_BROWSER_CORPUS"] = str(self.out / "artifacts/browser-corpus")
        if kind in {"browser-speech", "browser-ui"}:
            self.experiment_env(env, speech=kind == "browser-speech")
            web = clone / "update_manager/remote-web"
            env.update(PS_BROWSER_PYTHON=self.profile["experiment_python"],
                       PS_BROWSER_RUNNER=str(web / "experiments" / ("run_managed_pcm_ui.py" if kind == "browser-ui" else "run_ps_browser.py")),
                       PS_BROWSER_SPEECH=str(self.speech_file()), PS_BROWSER_RESULTS=str(output),
                       PS_REMOTE_TEMPLATE=str(clone / "update_manager/templates/saturn-remote-next.html"),
                       PS_REMOTE_BUNDLE=str(web / "dist/saturn-remote-next.js"))
        return env

    def action(self, j, record):
        a, p = j["action"], self.profile
        prepared = self.out / "bridge-inputs"
        if a == "prepare":
            self.command(record, [sys.executable, self.source / "qualification/prepare_bridge_inputs.py", "--inputs", self.package / "inputs", "--output", prepared], self.source)
            record["inputs"] = self.artifact(prepared / "inputs.json")
            return
        if a in {"manager-vendor", "npm-cache"}:
            key = "manager_vendor" if a == "manager-vendor" else "npm_cache"
            dest = self.out / ("manager-vendor" if a == "manager-vendor" else "npm-cache-snapshot")
            record["snapshot"] = snapshot_directory(Path(p[key + "_directory"]), dest, p[key + "_tree_sha256"])
            if a == "manager-vendor":
                record["locked_packages"] = self.prep.vendor_check(dest, self.source / "update_manager/rust-server/Cargo.lock")
                home = self.out / "manager-cargo-home"; home.mkdir()
                (home / "config.toml").write_text(self.prep.cargo_configuration(dest))
            return
        if a == "fixture-snapshot":
            name = j["fixture"]; item = p["fixtures"][name]
            record["snapshot"] = snapshot_directory(Path(item["directory"]), self.fixture_directory(name), item["tree_sha256"])
            if name == "speech": record["speech_input"] = self.artifact(self.speech_file())
            if name == "opus" and not (self.fixture_directory(name) / "libopus.so.0").is_file():
                raise ValueError("Opus snapshot must contain a regular libopus.so.0")
            return
        if a == "stage-browser":
            clone = self.clone("tests-bridge")
            destination = clone / "update_manager/remote-web/dist"
            destination.mkdir(exist_ok=False)
            outputs = self.results["browser-build-1"]["artifacts"]
            record["input_build"] = "browser-build-1"
            record["artifacts"] = []
            for item in outputs:
                source = self.out / item["path"]
                current = self.artifact(source)
                if any(current[k] != item[k] for k in ("sha256", "bytes", "mode")): raise ValueError("browser output changed before staging")
                relative = item["path"].split("/dist/", 1)[1]
                target = destination / relative
                target.parent.mkdir(parents=True, exist_ok=True)
                shutil.copyfile(source, target); target.chmod(stat.S_IMODE(source.stat().st_mode))
                staged = self.artifact(target)
                if staged["sha256"] != item["sha256"]: raise ValueError("staged browser bytes differ")
                record["artifacts"].append(staged)
            if not (destination / "saturn-remote-next.js").is_file(): raise ValueError("built browser entry is missing")
            if self.qual.source_inventory(clone, self.environment) != self.source_files: raise ValueError("browser staging modified tracked candidate source")
            return
        if a == "compare":
            first, second = [self.results[name]["artifacts"] for name in j["dependencies"]]
            for item in first + second:
                actual = self.artifact(self.out / item["path"])
                if any(actual[key] != item[key] for key in ("bytes", "sha256", "mode")):
                    raise ValueError("output changed after its build receipt was recorded")
            def name(item):
                return item["path"].split("/dist/", 1)[-1] if j["component"] == "browser" else Path(item["path"]).name
            if [name(i) for i in first] != [name(i) for i in second]:
                raise ValueError("two builds produced different output filenames")
            if len(first) != len(second) or [[i[k] for k in ("bytes", "mode", "sha256")] for i in first] != [[i[k] for k in ("bytes", "mode", "sha256")] for i in second]:
                raise ValueError("two clean builds did not produce byte-identical output")
            record["compared_artifacts"] = list(zip(first, second)); return
        component = j.get("component", "bridge")
        if a == "timing-pcm":
            clone = self.clone("browser-build-1")
        elif a in {"build", "browser", "kernel"}:
            clone = self.clone(j["name"])
        else:
            clone = self.clone("tests-" + component)
        target = j.get("target", "x86")
        if a == "kernel":
            env = clean_env()
            cross_directory = Path(p["kernel"]["cross_compile"]).parent
            env.update(PATH=os.pathsep.join((str(cross_directory), env.get("PATH", os.defpath), "/usr/sbin", "/sbin")),
                       LANG="C.UTF-8", TMPDIR=str(self.out / "tmp"), SOURCE_DATE_EPOCH=self.epoch)
        else:
            env = self.env(clone, component, target, test=a in {"native-suite", "native-selected", "ignored-inventory", "display-profile"} and component == "bridge")
            if a == "replay":
                env.update(SATURN_BRIDGE_FFTW_WISDOM_PATH=str(self.out / "native-test.wisdom"),
                           SATURN_REPLAY_E2E_WISDOM=str(self.out / "native-test.wisdom"))
        cargo = Path(p.get("rust_bin") or "/missing") / "cargo"
        crate = clone / "update_manager" / ("saturn-bridge" if component == "bridge" else "rust-server")
        common = ["--offline", "--locked", "--target", TARGETS[target], "--jobs", str(p.get("jobs", 2))]
        features = ["--features", "managed-puresignal"] if component == "bridge" else []
        if a == "timing-pcm":
            web = clone / "update_manager/remote-web"; output = self.out / "artifacts/timing-stimulus"
            self.command(record, [web / "node_modules/.bin/vite-node", "scripts/generate-ps-timing.mts", output], web, env)
            manifest = json.loads((output / "manifest.json").read_text())
            if manifest.get("samples") != 48000 or sha(output / "timing.pcm-f32le") != manifest.get("exactPcmSha256"):
                raise ValueError("exact timing generator did not produce its expected one-second fixture")
            record["artifacts"] = [self.artifact(f) for f in sorted(output.iterdir())]
        elif a == "experiment-runtime":
            self.experiment_env(env)
            script = "import importlib,importlib.metadata,json,pathlib,sys; root=pathlib.Path(sys.argv[1]).resolve(); expected={'playwright':'1.63.0','numpy':'2.4.6','scipy':'1.17.1'}; result={};\nfor name,version in expected.items():\n m=importlib.import_module(name); path=pathlib.Path(m.__file__).resolve(); actual=importlib.metadata.version(name); assert actual==version and path.is_relative_to(root),(name,actual,str(path)); result[name]={'version':actual,'path':str(path)}\nprint(json.dumps(result))"
            record["experiment_packages"] = json.loads(self.command(record, [p["experiment_python"], "-c", script, self.fixture_directory("python-packages")], clone, env))
        elif a == "browser-corpus":
            web = clone / "update_manager/remote-web"; output = self.out / "artifacts/browser-corpus"
            self.experiment_env(env, speech=True, opus=True)
            self.command(record, [p["experiment_python"], web / "experiments/run_ps_browser.py", "--speech", self.speech_file(), "--output", output], web, env)
            expected = [name + suffix for name in ("pcm", "continuous", "banked") for suffix in ("-bridge-corpus.bin", "-all-decoded.f32")]
            record["artifacts"] = [self.artifact(output / name) for name in expected]
            record["scope"] = "Actual same-source local Chrome/WebCodecs corpus generation. The separate Rust decoder job must still pass."
        elif a == "display-profile":
            identity = self.native_test_identity(j["test"]); record["selected_test_identity"] = identity
            self.configure_native_fixture(j, record, env, clone)
            text = self.command(record, [cargo, "test", *common, *features, "--bin", "saturn-bridge", "--no-run", "--message-format=json"], crate, env)
            candidates = []
            for line in text.splitlines():
                if not line.startswith("{"): continue
                item = json.loads(line)
                if item.get("reason") == "compiler-artifact" and item.get("profile", {}).get("test") and item.get("target", {}).get("name") == "saturn-bridge" and item.get("executable"):
                    candidates.append(Path(item["executable"]))
            if len(candidates) != 1 or not candidates[0].resolve().is_relative_to(self.out / "targets"):
                raise ValueError("Cargo did not identify one owned Bridge test executable")
            binary = candidates[0]; record["test_executable"] = self.artifact(binary, True)
            output = self.out / "artifacts/display-profile"; web = clone / "update_manager/remote-web"
            self.command(record, [p["node"], web / "scripts/profile-display.mjs", "--bridge-test-binary=" + str(binary), "--output=" + str(output), "--engines=main,worker,spectrum"], web, env)
            report = json.loads((output / "report.json").read_text())
            cases = report.get("results", [])
            expected = {(engine, workload) for engine in ("main", "worker", "spectrum") for workload in ("2d", "3d", "interactive")}
            if not report.get("successful") or {(c.get("engine"), c.get("workload")) for c in cases} != expected or len(cases) != 9 or not all(c.get("valid") for c in cases):
                raise ValueError("display profiler did not complete every intended case")
            record["profile_case_results"] = []
            for case in cases:
                directory = output / (case["engine"] + "-" + case["workload"] + "-bridge")
                summary = rust_summary((directory / "bridge.log").read_text())
                if summary != {"passed": 1, "failed": 0, "ignored": 0}: raise ValueError("display fixture case did not execute its one ignored test")
                record["profile_case_results"].append({"engine": case["engine"], "workload": case["workload"], "test_summary": summary, "log": self.artifact(directory / "bridge.log"), "result": self.artifact(directory / "result.json")})
            record["test_summary"] = {"passed": 9, "failed": 0, "ignored": 0}
            record["unique_ignored_tests_executed"] = [identity]
            record["artifacts"] = [self.artifact(output / "report.json")]
        elif a == "build" and component == "bridge":
            output = self.out / "artifacts" / j["name"]
            command = [sys.executable, clone / "qualification/build_bridge_offline.py", "--source-root", clone,
                       "--prepared-inputs", prepared, "--toolchain-bin", p["rust_bin"], "--target", TARGETS[target],
                       "--output", output, "--jobs", str(p.get("jobs", 2)), "--build"]
            if target == "arm":
                command += ["--sysroot", p["aarch64"]["sysroot"], "--linker", p["aarch64"]["linker"]]
            self.command(record, command, clone)
            result = json.loads((output / "build-result.json").read_text())
            if result.get("state") != "completed" or result.get("source_commit") != self.expected:
                raise ValueError("Bridge wrapper did not produce a completed matching build")
            binary = output / "target" / TARGETS[target] / "release/saturn-bridge"
            record["artifacts"] = [self.artifact(binary, True)]
        elif a == "build":
            self.command(record, [cargo, "build", *common, "--release"], crate, env)
            record["artifacts"] = [self.artifact(Path(env["CARGO_TARGET_DIR"]) / TARGETS[target] / "release/saturn-go", True)]
        elif a == "fmt":
            self.command(record, [cargo, "fmt", "--all", "--", "--check"], crate, env)
        elif a == "clippy":
            self.command(record, [cargo, "clippy", *common, *features, "--all-targets", "--", "-D", "clippy::correctness", "-D", "clippy::suspicious"], crate, env)
        elif a == "observer":
            self.command(record, ["cc", "-c", "-O2", "-I" + str(prepared / "native/x86_64"),
                                  crate / "tests/support/puresignal-native-observer.c", "-o", self.out / "native-test-observer.o"], crate, env)
            record["artifacts"] = [self.artifact(self.out / "native-test-observer.o")]
        elif a == "wisdom":
            binary = self.out / self.results["bridge-x86-build-1"]["artifacts"][0]["path"]
            env["SATURN_BRIDGE_FFTW_WISDOM_MAX_SIZE"] = "65536"
            self.command(record, [binary, "--generate-fftw-wisdom", self.out / "native-test.wisdom"], self.out, env)
            self.command(record, [binary, "--validate-fftw-wisdom", self.out / "native-test.wisdom"], self.out, env)
            record["artifacts"] = [self.artifact(self.out / "native-test.wisdom")]
        elif a in {"native-suite", "stub-suite", "native-selected", "replay", "manager-suite", "manager-perf", "ignored-inventory"}:
            if a == "stub-suite":
                env["SATURN_BRIDGE_STUB_NATIVE"] = "1"
            command = [cargo, "test", *common, *(features if a != "stub-suite" else [])]
            if a == "native-selected":
                identity = self.native_test_identity(j["test"]); record["selected_test_identity"] = identity
                if j["kind"] == "release": command += ["--release"]
                command += ["--bin", "saturn-bridge", identity["name"]]
                self.configure_native_fixture(j, record, env, clone)
            if a == "replay": command += ["--release", "--test", j["test"]]
            if a == "manager-perf":
                command += ["perf_executable_hash_ab"]
                env["SATURN_PERF_EXECUTABLE"] = str(self.out / self.results["manager-x86-build-1"]["artifacts"][0]["path"])
            command += ["--"]
            if a == "ignored-inventory": command += ["--list", "--ignored"]
            elif a in {"native-selected", "replay", "manager-perf"}:
                if not (a == "native-selected" and j["kind"] == "release"): command += ["--ignored"]
                command += ["--nocapture", "--test-threads=1", *(["--exact"] if a == "native-selected" else [])]
            else: command += ["--test-threads=1"]
            text = self.command(record, command, crate, env)
            if a == "ignored-inventory":
                record["ignored_tests"] = ignored_inventory(text, component)
                record["ignored_test_names"] = [i["name"] for i in record["ignored_tests"]]
                record["status"] = "recorded"
            else:
                record["test_summary"] = rust_summary(text)
                if a == "native-selected" and record["test_summary"] != {"passed": 1, "failed": 0, "ignored": 0}:
                    raise ValueError("selected ignored case did not execute exactly one passing test")
                if j.get("kind") == "codec2":
                    expected_library = str(self.out / record["expected_codec2_library"]["path"])
                    loaded = re.findall(r"calling init:\s+([^\n]*libcodec2[^\n]*)", text)
                    if not loaded or set(x.strip() for x in loaded) != {expected_library}:
                        raise ValueError("Codec2 loader did not identify only the pinned private library")
                    record["loaded_codec2_library"] = record["expected_codec2_library"]
                if record["test_summary"]["ignored"]: record["status"] = "passed_with_ignored_tests"
        elif a == "browser":
            web = clone / "update_manager/remote-web"
            cache = self.out / "npm-caches" / j["name"]
            snapshot_directory(self.out / "npm-cache-snapshot", cache, p["npm_cache_tree_sha256"])
            env["npm_config_cache"] = str(cache)
            npm = p["npm"]
            self.command(record, [npm, "ci", "--offline", "--no-audit", "--no-fund"], web, env)
            self.command(record, [npm, "run", "typecheck"], web, env)
            self.command(record, [npm, "run", "check:seam"], web, env)
            report = self.out / "artifacts" / (j["name"] + "-vitest.json")
            self.command(record, [npm, "test", "--", "--reporter=json", "--outputFile", report], web, env)
            summary = json.loads(report.read_text())
            if not summary.get("success") or summary.get("numPassedTests", 0) <= 0 or summary.get("numFailedTests") or summary.get("numPendingTests"):
                raise ValueError("browser suite did not report a nonempty complete pass")
            record["test_summary"] = {key: summary.get(key) for key in ("numTotalTests", "numPassedTests", "numFailedTests", "numPendingTests")}
            self.command(record, [npm, "run", "build"], web, env)
            record["artifacts"] = [self.artifact(path) for path in sorted((web / "dist").rglob("*")) if path.is_file()]
            if not record["artifacts"]: raise ValueError("browser build produced no artifacts")
        elif a == "kernel":
            k = p["kernel"]; kernel = Path(k["build_directory"]).resolve(strict=True)
            input_root = Path(k.get("input_root", kernel)).resolve(strict=True)
            relative_kernel = kernel.relative_to(input_root)
            manifest = Path(k["input_manifest"])
            descriptor = os.open(manifest, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK)
            with os.fdopen(descriptor, "rb") as handle:
                if not stat.S_ISREG(os.fstat(handle.fileno()).st_mode): raise ValueError("kernel manifest must be a regular file")
                manifest_data = handle.read(32 * 1024**2 + 1)
            if len(manifest_data) > 32 * 1024**2 or hashlib.sha256(manifest_data).hexdigest() != k["input_manifest_sha256"]:
                raise ValueError("kernel manifest size/hash mismatch")
            rows = json.loads(manifest_data)["files"]
            required = {str(relative_kernel / name) for name in (".config", "Module.symvers", "include/generated/autoconf.h",
                        "include/generated/utsrelease.h", "include/config/auto.conf", "Makefile")}
            def verify_kernel_inputs():
                names = set()
                for row in rows:
                    name = row["path"]; rel = PurePosixPath(name)
                    if rel.is_absolute() or ".." in rel.parts or "\\" in name or str(rel) != name or name in names:
                        raise ValueError("unsafe or duplicate kernel input manifest path")
                    names.add(name); file = input_root / name
                    if not file.resolve(strict=True).is_relative_to(input_root):
                        raise ValueError(f"kernel input escapes reviewed root: {name}")
                    if "link" in row and (not file.is_symlink() or os.readlink(file) != row["link"]):
                        raise ValueError(f"kernel input link changed: {name}")
                    if "sha256" in row:
                        if sha(file) != row["sha256"]: raise ValueError(f"kernel input changed: {name}")
                    elif "link" not in row or not file.is_dir():
                        raise ValueError(f"kernel input lacks a file digest: {name}")
                return names
            names = verify_kernel_inputs()
            if not required <= names: raise ValueError("kernel manifest omits required generated/configuration inputs")
            manifest_copy = self.out / "inputs" / (j["name"] + "-kernel-inputs.json")
            manifest_copy.write_bytes(manifest_data)
            record["kernel_inputs"] = {"manifest_sha256": hashlib.sha256(manifest_data).hexdigest(), "files": len(rows),
                                       "expected_release": k["expected_release"], "manifest": self.artifact(manifest_copy),
                                       "critical_files": [row for row in rows if row["path"] in required],
                                       "scope": "All supplied manifest rows verified. Critical-file presence does not establish complete kernel-tree coverage; input provenance/review must establish that separately."}
            compiler_path = k.get("compiler", k["cross_compile"] + "gcc")
            compiler = read_command([compiler_path, "--version"]).splitlines()[0]
            if not compiler.startswith(k["expected_compiler_version"]): raise ValueError("kernel compiler version mismatch")
            record["kernel_compiler"] = {"path": compiler_path, "version": compiler,
                                         "sha256": sha(compiler_path)}
            env.update(ARCH="arm64", CROSS_COMPILE=k["cross_compile"], KBUILD_BUILD_USER="saturn", KBUILD_BUILD_HOST="qualified-build",
                       KBUILD_BUILD_VERSION="1", KBUILD_BUILD_TIMESTAMP=datetime.fromtimestamp(int(self.epoch), timezone.utc).strftime("%a %b %d %H:%M:%S UTC %Y"))
            release = self.command(record, ["make", "-s", "-C", kernel, "CC=" + compiler_path, "kernelrelease"], clone, env).strip()
            if release != k["expected_release"]: raise ValueError("prepared kernel release does not match supported G2 kernel")
            self.command(record, ["make", "-C", clone / "linuxdriver/xdma", "KDIR=" + str(kernel), "CC=" + compiler_path,
                                  "KCFLAGS=-fdebug-prefix-map=" + str(clone) + "=/saturn/source", "-j", str(p.get("jobs", 2))], clone, env)
            binary = clone / "linuxdriver/xdma/xdma.ko"
            vermagic = read_command(["modinfo", "-F", "vermagic", str(binary)])
            if not vermagic.startswith(k["expected_release"] + " ") or "aarch64" not in vermagic:
                raise ValueError("module vermagic does not match the target release/architecture")
            record["module_info"] = read_command(["modinfo", str(binary)])
            record["artifacts"] = [self.artifact(binary, True)]
            verify_kernel_inputs()
        elif a == "visudo":
            env["PATH"] += ":/usr/sbin:/sbin"
            text = self.command(record, [sys.executable, clone / "tests/test-saturn-release-config.py", "SudoersTests.test_the_fragment_is_valid_sudoers_syntax", "-v"], clone, env)
            if "skipped" in text or not re.search(r"Ran 1 test in .*\n\nOK\s*$", text): raise ValueError("visudo integration did not execute exactly one passing check")
        elif a == "host-fixtures":
            nested = self.out / "host-fixture-evidence"
            self.command(record, [sys.executable, clone / "qualification/run_offline.py", "--output", nested, "--jobs", "3"], clone, env)
            report = json.loads((nested / "run.json").read_text())
            if any(item["status"] != "passed" for item in report["results"]): raise ValueError("host fixture matrix contains an incomplete result")
            record["host_fixture_results"] = self.artifact(nested / "run.json")
        else:
            raise ValueError(f"unimplemented fixed build action: {a}")
        # Builds produce only ignored/untracked outputs in their disposable trees.
        if self.qual.source_inventory(clone, self.environment) != self.source_files:
            raise ValueError("tracked candidate source changed during the job")

    def execute(self, selected):
        # Chromium places AF_UNIX sockets under TMPDIR. Keep the private
        # temporary root independent of the user's evidence-directory length.
        with tempfile.TemporaryDirectory(prefix="saturn-q-", dir="/tmp") as temporary:
            self.short_temp = Path(temporary)
            return self.execute_in_workspace(selected)

    def execute_in_workspace(self, selected):
        self.out.mkdir(parents=True, exist_ok=False)
        for directory in ("jobs", "logs", "tmp", "worktrees", "artifacts", "targets", "npm-caches", "inputs", "fixture-inputs"):
            (self.out / directory).mkdir()
        report = self.plan(); report.update(mode="execution", executed=True, state="running", started_at=utc(), results=[])
        save(self.out / "source-files.json", self.source_files)
        save(self.out / "profile.json", self.profile)
        save(self.out / "matrix.json", report)
        def cancel(number, _frame):
            self.interrupted = number
            if not self.launching and not self.cleaning:
                raise KeyboardInterrupt(f"signal {number}")
        old = {number: signal.signal(number, cancel) for number in (signal.SIGINT, signal.SIGTERM)}
        try:
            for j in jobs():
                if j["name"] not in selected: continue
                record = {**j, "source": self.identity, "started_at": utc(), "status": "running", "commands": []}
                self.results[j["name"]] = record
                save(self.out / "jobs" / (j["name"] + ".json"), record)
                needs = [reason for key in j["prerequisites"] for reason in self.requirements[key]]
                depends = [name for name in j["dependencies"] if self.results.get(name, {}).get("status") not in GOOD]
                try:
                    if needs or depends:
                        record.update(status="unavailable", required_inputs=needs, incomplete_dependencies=depends)
                    else:
                        self.action(j, record)
                        if record["status"] == "running": record["status"] = "passed"
                except KeyboardInterrupt as error:
                    record.update(status="interrupted", error=str(error)); raise
                except Exception as error:
                    record.update(status="failed", error=str(error))
                finally:
                    record["finished_at"] = utc()
                    save(self.out / "jobs" / (j["name"] + ".json"), record)
                    report["results"] = list(self.results.values()); save(self.out / "matrix.json", report)
            report["state"] = "completed" if all(i["status"] in GOOD for i in report["results"]) else "incomplete"
            report["ignored_test_coverage"] = ignored_coverage(self.results)
            if not report["ignored_test_coverage"]["complete"] and report["state"] == "completed":
                report["state"] = "needs_test_execution"
        except KeyboardInterrupt:
            report["state"] = "interrupted"
        finally:
            for number, handler in old.items(): signal.signal(number, handler)
            report["finished_at"] = utc()
            report["complete_plan"] = selected == {j["name"] for j in jobs()}
            try:
                report["source_unchanged"] = self.qual.source_inventory(self.source, self.environment) == self.source_files and not git(self.source, "status", "--porcelain")
            except Exception as error:
                report.update(source_unchanged=False, source_recheck_error=str(error))
            if not report["source_unchanged"]: report["state"] = "refused-source-changed"
            report["unexecuted_jobs"] = sorted(selected - set(self.results))
            report["release_authorization"] = "not_evaluated"
            save(self.out / "matrix.json", report)
        return report


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--source", type=Path)
    parser.add_argument("--package", type=Path)
    parser.add_argument("--profile", type=Path)
    parser.add_argument("--output", type=Path)
    parser.add_argument("--expected-commit")
    parser.add_argument("--execute", action="store_true")
    parser.add_argument("--only", action="append", choices=[j["name"] for j in jobs()])
    parser.add_argument("--fingerprint-directory", type=Path, help="Read-only input inventory/fingerprint for a reviewed vendor/cache directory")
    args = parser.parse_args()
    if args.fingerprint_directory:
        print(json.dumps(directory_inventory(args.fingerprint_directory), indent=2)); return 0
    if not all((args.source, args.package, args.profile, args.output, args.expected_commit)):
        parser.error("--source, --package, --profile, --output and --expected-commit are required")
    if not re.fullmatch(r"[0-9a-f]{40}", args.expected_commit): parser.error("expected commit must be a full lowercase SHA-1")
    source, package, output = args.source.resolve(strict=True), args.package.resolve(strict=True), args.output.absolute()
    if output.exists() or output.is_symlink(): parser.error("output must be a new directory")
    output = output.resolve()
    profile = json.loads(args.profile.read_text())
    if profile.get("schema") != "saturn-build-profile-v1": parser.error("unsupported build profile schema")
    if not isinstance(profile.get("jobs", 2), int) or not 1 <= profile.get("jobs", 2) <= 64: parser.error("jobs must be 1..64")
    if not isinstance(profile.get("command_timeout_seconds", 3600), int) or not 1 <= profile.get("command_timeout_seconds", 3600) <= 86400:
        parser.error("command_timeout_seconds must be 1..86400")
    if args.execute and os.geteuid() == 0:
        parser.error("execute this build/test matrix as an ordinary build account")
    input_roots = [source, package, args.profile.resolve()]
    for field in ("rust_bin", "manager_vendor_directory", "npm_cache_directory"):
        if profile.get(field): input_roots.append(Path(profile[field]).resolve())
    for fixture in profile.get("fixtures", {}).values():
        if fixture.get("directory"): input_roots.append(Path(fixture["directory"]).resolve())
    if any(output.is_relative_to(path) or path.is_relative_to(output) for path in input_roots):
        parser.error("output must be separate from source, package, profile file and input directories")
    matrix = Matrix(source, package, profile, output, args.expected_commit)
    selected = set(args.only or [j["name"] for j in jobs()])
    # Selecting a job includes its prerequisite jobs, preserving the actual order.
    while True:
        expanded = selected | {name for j in jobs() if j["name"] in selected for name in j["dependencies"]}
        if expanded == selected: break
        selected = expanded
    if not args.execute:
        plan = matrix.plan(); plan["selected_jobs"] = [j["name"] for j in jobs() if j["name"] in selected]
        print(json.dumps(plan, indent=2))
        selected_needs = {key for j in jobs() if j["name"] in selected for key in j["prerequisites"]}
        return 2 if any(matrix.requirements[key] for key in selected_needs) else 0
    result = matrix.execute(selected)
    print(json.dumps({"state": result["state"], "source": matrix.identity,
                      "complete_plan": result["complete_plan"], "evidence": str(output / "matrix.json"),
                      "results": [{"name": r["name"], "status": r["status"]} for r in result["results"]]}, indent=2))
    return 0 if result["state"] == "completed" else 2


if __name__ == "__main__":
    try:
        raise SystemExit(main())
    except (OSError, ValueError, KeyError, subprocess.SubprocessError, RuntimeError) as error:
        print(f"Exact build controller refused: {error}", file=sys.stderr)
        raise SystemExit(2)
