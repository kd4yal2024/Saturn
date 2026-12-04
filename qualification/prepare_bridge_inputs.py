#!/usr/bin/env python3
"""Verify and materialize the recorded offline Bridge dependencies.

Accepts the inputs/ directory in the candidate package, or the extracted
SATURN-RELEASE-01-rc.1-internal archive. It never downloads or executes an input.
The original WDSP archives are retained inputs, not newly rebuilt artifacts.
"""
from __future__ import annotations

import argparse
import hashlib
import json
import os
from pathlib import Path, PurePosixPath
import re
import shutil
import stat
import subprocess
import tarfile
import tomllib


ROOT = Path(__file__).resolve().parents[1]
INPUTS = {
    "sources/bridge-cargo-vendor.tar.gz":
        "5d229657a386d206da823aa9202da094a4cfb40c1e31070b2692b912fdff99e2",
    "sources/wdsp-x86_64-adapted-c-source.tar.gz":
        "3e816229bbbf05e1fe43a5f86b21055fb5a08052a2e87175045ab6f987d289fe",
    "native/libwdsp-x86_64.a":
        "447c032a79b44d5bc5ea92576a9dc3cf11fd7aaaca493f30468a348e074384e0",
    "native/libwdsp-aarch64.a":
        "2b144f675b9fb6671b147a09c6a410a351090e685711043cf801810e5e922b3f",
}
INPUT_SIZES = {
    "sources/bridge-cargo-vendor.tar.gz": 4002908,
    "sources/wdsp-x86_64-adapted-c-source.tar.gz": 15045055,
    "native/libwdsp-x86_64.a": 13306188,
    "native/libwdsp-aarch64.a": 13198668,
}
CALCC_SHA256 = "584c2250c5492e3dec8cbb752c0196d25bcd9c86360d8f8daeefe78e5ce66311"


def digest(path):
    value = hashlib.sha256()
    with path.open("rb") as stream:
        for block in iter(lambda: stream.read(1 << 20), b""):
            value.update(block)
    return value.hexdigest()


def snapshot_input(source, target, expected, size):
    """Copy and hash the same opened bytes into a private preparation tree.

    Downstream extraction never reopens the caller's mutable input pathname.
    No new snapshot is accepted if its bytes change during this bounded copy.
    """
    descriptor = os.open(source, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK)
    value = hashlib.sha256()
    total = 0
    with os.fdopen(descriptor, "rb") as incoming:
        info = os.fstat(incoming.fileno())
        if not stat.S_ISREG(info.st_mode) or info.st_size != size:
            raise ValueError(f"input must be a regular file of {size} bytes: {source.name}")
        target.parent.mkdir(parents=True, exist_ok=True)
        with target.open("xb") as outgoing:
            for block in iter(lambda: incoming.read(1 << 20), b""):
                total += len(block)
                if total > size:
                    raise ValueError(f"input grew during snapshot: {source.name}")
                value.update(block)
                outgoing.write(block)
        if total != size or value.hexdigest() != expected:
            raise ValueError(f"input checksum mismatch: {source.name}")
    target.chmod(0o444)


def safe_name(name):
    if name.startswith("./"):
        name = name[2:]
    if name in ("", "."):
        return None
    path = PurePosixPath(name)
    if (path.is_absolute() or any(part in ("", ".", "..") for part in name.split("/"))
            or "\\" in name or any(ord(char) < 32 for char in name)):
        raise ValueError(f"unsafe archive path: {name!r}")
    return path


def unpack(archive, destination, maximum):
    with tarfile.open(archive, "r:gz") as source:
        members = source.getmembers()
        if len(members) > 10000 or sum(item.size for item in members) > maximum:
            raise ValueError("archive exceeds its bounded expected size")
        names = set()
        checked = []
        for item in members:
            # tar directory names may end in '/'; no symbolic/hard links or
            # device nodes are admitted, including for these hash-pinned inputs.
            relative = safe_name(item.name.rstrip("/") if item.isdir() else item.name)
            if relative is None:
                if not item.isdir():
                    raise ValueError("non-directory archive root")
                continue
            if relative in names or not (item.isdir() or item.isfile()):
                raise ValueError(f"duplicate or special archive entry: {item.name}")
            names.add(relative)
            checked.append((item, destination / relative))
        destination.mkdir(parents=True, exist_ok=False)
        for item, target in checked:
            if item.isdir():
                target.mkdir(parents=True, exist_ok=True)
            else:
                target.parent.mkdir(parents=True, exist_ok=True)
                with source.extractfile(item) as incoming, target.open("xb") as outgoing:
                    shutil.copyfileobj(incoming, outgoing)
                target.chmod(0o755 if item.mode & 0o111 else 0o644)


def vendor_check(vendor, lockfile, *, lock_text=None):
    packages = {}
    for directory in sorted(vendor.iterdir()):
        if not directory.is_dir():
            continue
        manifest = tomllib.loads((directory / "Cargo.toml").read_text())
        package = manifest["package"]
        checks = json.loads((directory / ".cargo-checksum.json").read_text())
        key = (package["name"], package["version"])
        if key in packages:
            raise ValueError(f"duplicate vendored package {key}")
        for name, expected in checks["files"].items():
            relative = safe_name(name)
            if relative is None or digest(directory / relative) != expected:
                raise ValueError(f"vendored file checksum mismatch: {directory.name}/{name}")
        packages[key] = checks["package"]
    required = []
    for package in tomllib.loads(lock_text if lock_text is not None else lockfile.read_text())["package"]:
        source = package.get("source", "")
        if not source:
            continue  # First-party/path packages are in the Git source bundle.
        if not source.startswith("registry+"):
            raise ValueError(f"non-registry dependency needs an explicit source input: {package['name']}")
        key = (package["name"], package["version"])
        expected = package.get("checksum")
        if (not isinstance(expected, str) or not re.fullmatch(r"[0-9a-f]{64}", expected)
                or key not in packages or packages[key] != expected):
            raise ValueError(f"missing or mismatched locked vendor package: {key}")
        required.append({"name": key[0], "version": key[1], "checksum": packages[key]})
    return required


def cargo_configuration(vendor):
    # JSON string quoting matches TOML basic-string escaping when non-BMP
    # characters remain Unicode, rather than invalid UTF-16 surrogate escapes.
    content = ('[net]\noffline = true\n[source.crates-io]\nreplace-with = "vendored-sources"\n'
               '[source.vendored-sources]\ndirectory = '
               + json.dumps(str(vendor), ensure_ascii=False) + "\n")
    if tomllib.loads(content)["source"]["vendored-sources"]["directory"] != str(vendor):
        raise ValueError("Cargo vendor path did not round-trip through TOML")
    return content


def prepare(inputs, output):
    inputs = inputs.resolve(strict=True)
    contract_paths = ["update_manager/saturn-bridge/Cargo.lock",
                      "update_manager/saturn-bridge/src/wdsp/ps-native-header-pins.txt",
                      "update_manager/saturn-bridge/build.rs"]
    contracts = {name: (ROOT / name).read_bytes() for name in contract_paths}
    source_identity = {
        "contract_sha256": {name: hashlib.sha256(data).hexdigest()
                            for name, data in contracts.items()},
        "preparer_sha256": digest(Path(__file__)),
        "git_identity": "unavailable; exact input contracts are hashed above",
    }
    if (ROOT / ".git").exists() and shutil.which("git"):
        env = {key: value for key, value in os.environ.items() if not key.startswith("GIT_")}
        env.update({"GIT_CONFIG_NOSYSTEM": "1", "GIT_CONFIG_GLOBAL": "/dev/null"})
        def git(*args):
            return subprocess.check_output(["git", "-c", "core.hooksPath=/dev/null",
                                            "-C", str(ROOT), *args], env=env, text=True).strip()
        source_identity["git_identity"] = {
            "commit": git("rev-parse", "HEAD"),
            "tree": git("rev-parse", "HEAD^{tree}"),
            "working_tree_changed": bool(git("status", "--porcelain", "--untracked-files=all")),
        }
    output = output.absolute()
    if output.exists() or output.is_symlink():
        raise ValueError("output must be a new directory")
    output = output.resolve()
    if output.is_relative_to(ROOT) or output.is_relative_to(inputs) or inputs.is_relative_to(output):
        raise ValueError("output must be separate from source and input directory trees")
    output.mkdir(mode=0o700, parents=True)
    snapshots = output / "recorded-inputs"
    snapshots.mkdir(mode=0o700)
    records = []
    for name, expected in INPUTS.items():
        path = inputs / name
        if path.is_symlink() or not path.resolve().is_relative_to(inputs):
            raise ValueError(f"expected a regular input within the input tree: {name}")
        snapshot_input(path, snapshots / name, expected, INPUT_SIZES[name])
        records.append({"path": name, "bytes": INPUT_SIZES[name], "sha256": expected})
    unpack(snapshots / "sources/bridge-cargo-vendor.tar.gz", output / "vendor", 24 * 1024 * 1024)
    packages = vendor_check(output / "vendor", ROOT / contract_paths[0],
                            lock_text=contracts[contract_paths[0]].decode("utf-8"))
    unpack(snapshots / "sources/wdsp-x86_64-adapted-c-source.tar.gz", output / "wdsp-source", 64 * 1024 * 1024)
    # Both recorded architecture adaptations contain exactly the same C source.
    # Copy complete header sets; the source itself remains available once.
    header_pins = contracts[contract_paths[1]].decode("utf-8").splitlines()
    header_pins.append("3c4e9f9094a49bc7651686b28a15e8cf3733baac19af66e1cf6d56a9b6f6c20f  wdsp.h")
    header_pins.append(CALCC_SHA256 + "  calcc.c")
    for line in header_pins:
        expected, name = line.split("  ", 1)
        relative = safe_name(name)
        if relative is None or digest(output / "wdsp-source" / relative) != expected:
            raise ValueError(f"reviewed native header mismatch: {name}")
    for arch in ("x86_64", "aarch64"):
        native = output / "native" / arch
        native.mkdir(parents=True)
        for header in (output / "wdsp-source").glob("*.h"):
            shutil.copy2(header, native / header.name)
        # managed-puresignal's build.rs also verifies the private CALCC layout
        # in this exact C source; headers alone are insufficient.
        shutil.copy2(output / "wdsp-source/calcc.c", native / "calcc.c")
        shutil.copy2(snapshots / f"native/libwdsp-{arch}.a", native / "libwdsp.a")
        if (digest(native / "libwdsp.a") != INPUTS[f"native/libwdsp-{arch}.a"]
                or digest(native / "calcc.c") != CALCC_SHA256):
            raise ValueError(f"prepared native input checksum mismatch: {arch}")
    cargo = output / "cargo-home"
    cargo.mkdir()
    (cargo / "config.toml").write_text(cargo_configuration(output / "vendor"), encoding="utf-8")
    result = {"schema": "saturn-reviewed-bridge-inputs-v1", "inputs": records,
              "source_identity": source_identity,
              "bridge_locked_registry_packages": packages, "bridge_vendor_verified": True,
              "native_archives": "original hash-verified archives; not rebuilt by this preparation",
              "manager_and_browser_dependency_caches": "not supplied by this input set",
              "compiler_sysroot_and_kernel_headers": "separate qualified build-host prerequisites"}
    result["prepared_file_sha256"] = {
        path.relative_to(output).as_posix(): digest(path)
        for path in sorted(output.rglob("*")) if path.is_file()
    }
    (output / "inputs.json").write_text(json.dumps(result, indent=2) + "\n")
    return {"output": str(output), "verified_bridge_packages": len(packages),
            "native_architectures": ["x86_64", "aarch64"]}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--inputs", required=True, type=Path)
    parser.add_argument("--output", required=True, type=Path)
    args = parser.parse_args()
    try:
        print(json.dumps(prepare(args.inputs, args.output), indent=2))
    except (OSError, ValueError, KeyError, tarfile.TarError, subprocess.SubprocessError) as error:
        parser.exit(2, f"Input preparation refused: {error}\n")


if __name__ == "__main__":
    main()
