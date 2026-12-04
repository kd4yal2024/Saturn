#!/usr/bin/env python3
"""Plan or build the managed Bridge from a clean candidate and prepared inputs.

The default only checks inputs and prints a plan. --build compiles into a new
directory; it never runs the resulting Bridge, installs files or opens devices.
Pass an installed compiler directory, not rustup proxies: no toolchain download.
"""
from __future__ import annotations

import argparse
import hashlib
import importlib.util
import json
import os
from pathlib import Path
import platform
import shutil
import signal
import subprocess
import sys
import threading
import tomllib

sys.dont_write_bytecode = True

ARCHIVES = {
    "x86_64-unknown-linux-gnu": ("x86_64", "447c032a79b44d5bc5ea92576a9dc3cf11fd7aaaca493f30468a348e074384e0"),
    "aarch64-unknown-linux-gnu": ("aarch64", "2b144f675b9fb6671b147a09c6a410a351090e685711043cf801810e5e922b3f"),
}
CALCC = "584c2250c5492e3dec8cbb752c0196d25bcd9c86360d8f8daeefe78e5ce66311"


def digest(path):
    return hashlib.sha256(path.read_bytes()).hexdigest()


def run_text(command, **kwargs):
    return subprocess.check_output(command, text=True, stderr=subprocess.STDOUT, **kwargs).strip()


def git_environment():
    environment = {name: value for name, value in os.environ.items() if not name.startswith("GIT_")}
    environment.update({"GIT_CONFIG_NOSYSTEM": "1", "GIT_CONFIG_GLOBAL": "/dev/null",
                        "GIT_CONFIG_COUNT": "2", "GIT_CONFIG_KEY_0": "core.hooksPath",
                        "GIT_CONFIG_VALUE_0": "/dev/null", "GIT_CONFIG_KEY_1": "core.fsmonitor",
                        "GIT_CONFIG_VALUE_1": "false", "GIT_OPTIONAL_LOCKS": "0",
                        "GIT_TERMINAL_PROMPT": "0", "PYTHONDONTWRITEBYTECODE": "1"})
    return environment


def load_module(path, name):
    spec = importlib.util.spec_from_file_location(name, path)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--source-root", type=Path, required=True)
    parser.add_argument("--prepared-inputs", type=Path, required=True)
    parser.add_argument("--toolchain-bin", type=Path, required=True)
    parser.add_argument("--output", type=Path, required=True)
    parser.add_argument("--target", choices=ARCHIVES, required=True)
    parser.add_argument("--sysroot", type=Path)
    parser.add_argument("--linker", type=Path)
    parser.add_argument("--jobs", type=int, default=2)
    parser.add_argument("--build", action="store_true")
    args = parser.parse_args()
    if not 1 <= args.jobs <= 64:
        parser.error("--jobs must be between 1 and 64")
    source = args.source_root.resolve(strict=True)
    prepared = args.prepared_inputs.resolve(strict=True)
    toolchain = args.toolchain_bin.resolve()
    output = args.output.absolute()
    if output.exists() or output.is_symlink():
        parser.error("--output must be a new directory")
    output = output.resolve()
    if any(output.is_relative_to(root) or root.is_relative_to(output)
           for root in (source, prepared, toolchain)):
        parser.error("--output must be separate from source, prepared inputs and toolchain")
    bridge = source / "update_manager/saturn-bridge"
    architecture, archive_hash = ARCHIVES[args.target]
    native = prepared / "native" / architecture
    missing = []
    pins = {name: value for value, name in
            (line.split("  ", 1) for line in (bridge / "src/wdsp/ps-native-header-pins.txt").read_text().splitlines())}
    pins.update({"calcc.c": CALCC, "libwdsp.a": archive_hash})
    for name, expected in pins.items():
        file = native / name
        if file.is_symlink() or not file.is_file() or digest(file) != expected:
            missing.append(f"missing or mismatched reviewed native input: {file}")
    config = tomllib.loads((prepared / "cargo-home/config.toml").read_text())
    if (config.get("net", {}).get("offline") is not True
            or config.get("source", {}).get("crates-io", {}).get("replace-with") != "vendored-sources"
            or Path(config.get("source", {}).get("vendored-sources", {}).get("directory", "")).resolve() != prepared / "vendor"):
        parser.error("prepared Cargo configuration does not bind the offline vendor directory")
    preparation = load_module(source / "qualification/prepare_bridge_inputs.py", "saturn_input_validation")
    packages = preparation.vendor_check(prepared / "vendor", bridge / "Cargo.lock")
    cleanup_path = source / "qualification/run_offline.py"
    qualification = load_module(cleanup_path, "saturn_process_cleanup")
    if not callable(getattr(qualification, "cleanup_process_group", None)):
        parser.error("candidate qualification runner lacks reviewed process-group cleanup")
    git_env = git_environment()
    pin_command = [sys.executable, str(bridge / "scripts/source-pin.py"), str(source)]
    source_pin = run_text(pin_command, env=git_env)
    commit = run_text(["git", "-C", str(source), "rev-parse", "HEAD"], env=git_env)
    source_epoch = run_text(["git", "-C", str(source), "show", "-s", "--format=%ct", "HEAD"], env=git_env)
    if not source_epoch.isdecimal():
        parser.error("candidate commit has no valid source timestamp")
    if run_text(["git", "-C", str(source), "status", "--porcelain"], env=git_env):
        missing.append("source checkout must be clean, including untracked inputs")
    compiler_version = tomllib.loads((source / "rust-toolchain.toml").read_text())["toolchain"]["channel"]
    for name in ("cargo", "rustc"):
        executable = toolchain / name
        if not executable.is_file() or not os.access(executable, os.X_OK):
            missing.append(f"installed {compiler_version} executable required: {executable}")
        elif executable.resolve().name == "rustup":
            missing.append(f"pass actual installed toolchain binaries, not rustup proxy: {executable}")
    standard = toolchain.parent / "lib/rustlib" / args.target / "lib"
    if not standard.is_dir() or not list(standard.glob("libstd-*.rlib")):
        missing.append(f"installed Rust target standard library required: {standard}")
    cross = architecture != platform.machine()
    sysroot = args.sysroot.resolve(strict=True) if args.sysroot else None
    for name in ("cc", "ar", "nm", "sha256sum", "readelf"):
        if not shutil.which(name): missing.append(f"build-host executable required: {name}")
    if cross:
        if args.target != "aarch64-unknown-linux-gnu":
            missing.append("build.rs supports only aarch64 cross compilation")
        if not Path("/usr/bin/clang").is_file():
            missing.append("build.rs requires /usr/bin/clang for the ARM observer")
        if sysroot is None or not (sysroot / "usr/include/aarch64-linux-gnu/bits/libc-header-start.h").is_file():
            missing.append("ARM sysroot with libc development headers is required")
        if args.linker is None or not args.linker.is_file():
            missing.append("explicit ARM target linker is required")
    library_root = sysroot or Path("/")
    triplet = architecture + "-linux-gnu"
    for name in ("libfftw3.so", "libfftw3f.so"):
        locations = [library_root / directory / name for directory in
                     (f"usr/lib/{triplet}", f"lib/{triplet}", "usr/lib", "usr/local/lib")]
        if not any(path.is_file() for path in locations):
            missing.append(f"target FFTW development linker library required: {name}")
    cpu = "cortex-a72" if architecture == "aarch64" else "x86-64"
    flags = ["-C", f"target-cpu={cpu}",
             "--remap-path-prefix", f"{source}=/saturn/source",
             "--remap-path-prefix", f"{prepared}=/saturn/native",
             "--remap-path-prefix", f"{output}=/saturn/build"]
    if cross and sysroot:
        flags += ["-C", f"link-arg=--sysroot={sysroot}"]
    environment = {
        "PATH": str(toolchain) + ":/usr/local/bin:/usr/bin:/bin", "LANG": "C.UTF-8",
        "CARGO_HOME": str(prepared / "cargo-home"), "CARGO_NET_OFFLINE": "true",
        "CARGO_TARGET_DIR": str(output / "target"), "CARGO_INCREMENTAL": "0",
        "RUSTC": str(toolchain / "rustc"), "CARGO_ENCODED_RUSTFLAGS": "\x1f".join(flags),
        "SATURN_WDSP_DIR": str(native), "SATURN_BUILD_COMMIT": commit,
        "SATURN_BUILD_DIRTY": "false", "SATURN_BRIDGE_SOURCE_PIN": source_pin,
        "SATURN_BRIDGE_WDSP_FLAVOR": "wdsp2-2.11", "SATURN_BRIDGE_TARGET_CPU": cpu,
        "SATURN_BRIDGE_WDSP_COMMIT": "e69de50d1d702216098019013899ad87534c64e0",
        "SOURCE_DATE_EPOCH": source_epoch,
    }
    if "HOME" in os.environ: environment["HOME"] = os.environ["HOME"]
    if cross and sysroot: environment["SATURN_ARM_SYSROOT"] = str(sysroot)
    if args.linker:
        environment["CARGO_TARGET_" + args.target.upper().replace("-", "_") + "_LINKER"] = str(args.linker.resolve())
    command = [str(toolchain / "cargo"), "build", "--offline", "--locked", "--release",
               "--features", "managed-puresignal", "--target", args.target, "--jobs", str(args.jobs)]
    plan = {"schema": "saturn-offline-bridge-build-v1", "executed": False,
            "source_commit": commit, "source_pin": source_pin, "target": args.target,
            "verified_registry_packages": len(packages), "command": command,
            "working_directory": str(bridge), "environment": environment,
            "process_group_cleanup_helper": {"path": str(cleanup_path), "sha256": digest(cleanup_path)},
            "missing_prerequisites": missing, "binary_executed": False}
    if not args.build or missing:
        print(json.dumps(plan, indent=2))
        return 2 if missing else 0
    rust_version = run_text([str(toolchain / "rustc"), "--version"], env=environment)
    if not rust_version.startswith("rustc " + compiler_version + " "):
        parser.error(f"expected rustc {compiler_version}; found {rust_version}")
    output.mkdir(mode=0o700, parents=True, exist_ok=False)
    plan.update(executed=True, state="running", rustc=rust_version,
                cargo=run_text([str(toolchain / "cargo"), "--version"], env=environment))

    def save_record():
        temporary = output / ".build-result.tmp"
        with temporary.open("w") as handle:
            json.dump(plan, handle, indent=2)
            handle.write("\n")
            handle.flush()
            os.fsync(handle.fileno())
        os.replace(temporary, output / "build-result.json")

    class BuildInterrupted(Exception):
        def __init__(self, number): self.number = number

    process = None
    process_ready = False
    cleaning = False
    interrupted_signal = None

    def interrupted(number, _frame):
        nonlocal interrupted_signal
        interrupted_signal = interrupted_signal or number
        # Finish assigning the new child's cleanup attributes before unwinding.
        # Repeated signals also must not interrupt the bounded cleanup helper.
        if process_ready and not cleaning:
            raise BuildInterrupted(number)

    previous_handlers = {number: signal.getsignal(number) for number in (signal.SIGINT, signal.SIGTERM)}
    # This durable running record exists before the first Cargo build process.
    # Even a hard kill leaves its source identity, input plan and state attached.
    save_record()
    for number in previous_handlers: signal.signal(number, interrupted)
    cargo_completed = False
    try:
        if interrupted_signal:
            raise BuildInterrupted(interrupted_signal)
        with (output / "build.log").open("w") as log:
            process = subprocess.Popen(command, cwd=bridge, env=environment, stdout=log,
                                       stderr=subprocess.STDOUT, start_new_session=True)
            process.qualification_cleanup_lock = threading.Lock()
            process.qualification_cleanup = None
            plan["process_group"] = process.pid
            save_record()
            process_ready = True
            if interrupted_signal:
                raise BuildInterrupted(interrupted_signal)
            code = process.wait()
        plan["cargo_exit_code"] = plan["exit_code"] = code
        cargo_completed = code == 0
        # Observe and retire descendants before accepting or inspecting output.
        # Cleanup is supplied by the candidate's reviewed qualification runner.
        cleaning = True
        cleanup = qualification.cleanup_process_group(process, "leader_exit")
        cleaning = False
        plan["process_group_cleanup"] = cleanup
        if interrupted_signal:
            raise BuildInterrupted(interrupted_signal)
        if not cleanup["complete"]:
            raise RuntimeError("Cargo process group cleanup could not establish quiescence")
        if cargo_completed and any(member["state"] != "Z" for member in cleanup["initial_members"]):
            raise RuntimeError("Cargo exited successfully with unfinished descendants; output is not accepted")
        if cargo_completed:
            if run_text(pin_command, env=git_env) != source_pin or run_text(["git", "-C", str(source), "status", "--porcelain"], env=git_env):
                raise RuntimeError("source changed during build; result is not accepted")
            for name, expected in pins.items():
                if digest(native / name) != expected:
                    raise RuntimeError("native input changed during build; result is not accepted")
            binary = output / "target" / args.target / "release/saturn-bridge"
            plan["binary"] = {"path": str(binary), "sha256": digest(binary), "bytes": binary.stat().st_size}
            (output / "elf.txt").write_text(run_text(["readelf", "-h", "-l", "-d", "-V", str(binary)]) + "\n")
        plan["state"] = "completed" if cargo_completed else "failed"
    except BuildInterrupted as error:
        plan.update(state="interrupted", exit_code=128 + error.number, signal=error.number)
    except KeyboardInterrupt:
        plan.update(state="interrupted", exit_code=130, signal=int(signal.SIGINT))
    except Exception as error:
        plan.update(state="refused-after-build" if cargo_completed else "failed",
                    exit_code=2 if cargo_completed else 1, error=str(error))
    finally:
        cleaning = True
        try:
            if process is not None:
                try:
                    cleanup = qualification.cleanup_process_group(process, plan["state"])
                except Exception as error:
                    cleanup = {"complete": False, "error": str(error), "process_group": process.pid}
                plan["process_group_cleanup"] = cleanup
                if not cleanup["complete"] and plan["state"] == "completed":
                    plan.update(state="refused-after-build", exit_code=2,
                                error="Cargo process group cleanup was incomplete")
            if interrupted_signal:
                plan.update(state="interrupted", exit_code=128 + interrupted_signal, signal=interrupted_signal)
            save_record()
        finally:
            for number, handler in previous_handlers.items(): signal.signal(number, handler)
    print(json.dumps(plan, indent=2))
    return plan["exit_code"]


if __name__ == "__main__":
    try:
        raise SystemExit(main())
    except (OSError, ValueError, KeyError, subprocess.CalledProcessError, RuntimeError) as error:
        raise SystemExit(f"Offline build refused: {error}")
