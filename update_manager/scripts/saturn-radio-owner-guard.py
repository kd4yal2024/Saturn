#!/usr/bin/env python3
"""Fail-closed admission for an isolated Saturn radio ownership profile.

The lease is persisted before the selected application can open XDMA. Both a
normal exit and a crash leave reassignment blocked until qualified recovery.
"""

import argparse
import fcntl
import json
import os
import re
import stat
import subprocess
import sys
import tempfile
import time
from pathlib import Path

POLICY = Path("/etc/saturn-radio-owner-trial.json")
LEASE = Path("/var/lib/saturn-radio-backend/owner-lease.json")
LOCK = Path("/run/lock/saturn-maintenance/owner-lease.lock")
BOOT_ID = Path("/proc/sys/kernel/random/boot_id")
ROLES = ("p2", "xdma", "pihpsdr-direct")
SERVICES = {"p2": "p2app.service", "xdma": "saturn-bridge.service"}
DEVICES = ("user", "c2h_0", "c2h_1", "h2c_0", "h2c_1")
FPGA_REGISTERS = {"software": 0xC000, "product": 0xC004, "image": 0x4004}
INACTIVE_STATES = ("inactive", "failed")


class Refusal(Exception):
    pass


def checked_directory(path):
    info = path.lstat()
    if not stat.S_ISDIR(info.st_mode) or info.st_uid != os.geteuid() or info.st_mode & 0o022:
        raise Refusal(f"Unsafe guard directory {path}")


def read_state(path, optional=False):
    try:
        with os.fdopen(os.open(path, os.O_RDONLY | os.O_NOFOLLOW | os.O_CLOEXEC), "rb") as source:
            info = os.fstat(source.fileno())
            if not stat.S_ISREG(info.st_mode) or info.st_uid != os.geteuid() or info.st_mode & 0o022:
                raise Refusal(f"Unsafe guard state {path}")
            raw = source.read(8193)
    except FileNotFoundError:
        if optional:
            return None
        raise
    if len(raw) > 8192:
        raise Refusal(f"Oversized guard state {path}")
    value = json.loads(raw)
    if not isinstance(value, dict) or value.get("schema_version") != 2:
        raise Refusal(f"Unknown guard schema {path}")
    return value


def store_state(path, document):
    checked_directory(path.parent)
    fd, temporary = tempfile.mkstemp(prefix=".owner-", dir=path.parent)
    try:
        with os.fdopen(fd, "w", encoding="utf-8") as sink:
            json.dump(document, sink, sort_keys=True)
            sink.write("\n")
            sink.flush()
            os.fsync(sink.fileno())
        os.replace(temporary, path)
        directory = os.open(path.parent, os.O_DIRECTORY | os.O_RDONLY)
        try:
            os.fsync(directory)
        finally:
            os.close(directory)
    finally:
        Path(temporary).unlink(missing_ok=True)


def systemd(unit, property_name):
    return subprocess.check_output(
        ["/usr/bin/systemctl", "show", "--property", property_name, "--value", unit],
        text=True,
        timeout=4,
    ).strip()


def device_ids(paths, allow_regular=False):
    result = set()
    for path in paths:
        info = path.stat()
        if stat.S_ISCHR(info.st_mode):
            result.add(("device", info.st_rdev))
        elif allow_regular and stat.S_ISREG(info.st_mode):
            result.add(("fixture", info.st_dev, info.st_ino))
        else:
            raise Refusal(f"Expected an XDMA character device at {path}")
    return result


def inspect_open_devices(proc, identities):
    holders = set()
    for process in proc.iterdir():
        if not process.name.isdecimal():
            continue
        try:
            descriptors = list((process / "fd").iterdir())
        except FileNotFoundError:
            continue
        for descriptor in descriptors:
            try:
                info = descriptor.stat()
            except FileNotFoundError:
                continue
            identity = ("device", info.st_rdev) if stat.S_ISCHR(info.st_mode) else (
                "fixture", info.st_dev, info.st_ino
            )
            if identity in identities:
                holders.add(process)
    return holders


def legacy_check():
    paths = [Path("/dev") / f"xdma0_{name}" for name in DEVICES]
    holders = inspect_open_devices(Path("/proc"), device_ids(paths))
    if not holders:
        return
    cgroups = [systemd(unit, "ControlGroup") for unit in SERVICES.values()]
    managed = {group for group in cgroups if group.startswith("/") and group != "/"}
    for holder in holders:
        try:
            groups = [line.rsplit(":", 1)[-1] for line in (holder / "cgroup").read_text().splitlines()]
        except FileNotFoundError:
            continue
        if not any(group == unit or group.startswith(unit + "/") for group in groups for unit in managed):
            raise Refusal(f"Standalone or unknown XDMA owner PID {holder.name}")


class Guard:
    def __init__(self, policy_path=POLICY, lease_path=LEASE, boot_path=BOOT_ID,
                 device_root=Path("/dev"), proc=Path("/proc"), system=systemd,
                 module_root=Path("/sys/module/xdma"), allow_regular=False):
        checked_directory(policy_path.parent)
        self.policy = read_state(policy_path)
        self.lease_path = lease_path
        self.boot_id = boot_path.read_text().strip()
        self.paths = [device_root / f"xdma0_{name}" for name in DEVICES]
        self.proc = proc
        self.system = system
        self.module = module_root
        self.allow_regular = allow_regular
        self.selected = self.policy.get("selected")
        if self.selected not in ROLES:
            raise Refusal("Unknown selected radio owner in version 2 policy")

    def current_lease(self):
        checked_directory(self.lease_path.parent)
        return read_state(self.lease_path, optional=True)

    def service_states(self):
        states = {role: self.system(unit, "ActiveState") for role, unit in SERVICES.items()}
        valid = (*INACTIVE_STATES, "active", "activating", "deactivating", "reloading", "maintenance", "refreshing")
        if any(value not in valid for value in states.values()):
            raise Refusal("Could not inspect both Saturn services")
        return states

    def check_policy(self, role):
        if self.selected != role:
            raise Refusal(f"Selected owner is {self.selected}, requested {role}")
        if not self.boot_id or self.policy.get("verified_boot_id") != self.boot_id:
            raise Refusal("This boot has no qualified recovery record")
        if not self.policy.get("recovery_evidence"):
            raise Refusal("The approved profile has no recovery evidence")

    def check_devices(self):
        if self.policy.get("kernel_release") != os.uname().release:
            raise Refusal("Kernel release differs from the approved profile")
        module = self.policy.get("module_srcversion")
        if not module or (self.module / "srcversion").read_text().strip() != module:
            raise Refusal("XDMA module identity differs from the approved profile")
        expected = self.policy.get("fpga_registers")
        if not isinstance(expected, dict) or set(expected) != set(FPGA_REGISTERS):
            raise Refusal("Approved profile must pin all FPGA identity registers")
        with self.paths[0].open("rb", buffering=0) as registers:
            for key, offset in FPGA_REGISTERS.items():
                data = os.pread(registers.fileno(), 4, offset)
                if len(data) != 4 or int.from_bytes(data, "little") != expected[key]:
                    raise Refusal(f"FPGA identity differs at {key}")

    def claim(self, role, token):
        self.check_policy(role)
        if self.current_lease() is not None:
            raise Refusal("Previous owner generation is reserved or quarantined")
        for other, state in self.service_states().items():
            if other != role and state not in INACTIVE_STATES:
                raise Refusal(f"Conflicting owner {SERVICES[other]} is {state}")
        holders = inspect_open_devices(self.proc, device_ids(self.paths, self.allow_regular))
        if holders:
            raise Refusal("Open XDMA descriptors held by PID(s) " + ",".join(sorted(p.name for p in holders)))
        lease = {"schema_version": 2, "boot_id": self.boot_id, "owner": role,
                 "invocation": token, "state": "ACTIVE", "started_at_ms": time.time_ns() // 1_000_000}
        # Persist the reservation before even opening the read-only identity
        # device. Failed validation is quarantined and cannot race another claim.
        store_state(self.lease_path, lease)
        try:
            self.check_devices()
        except (OSError, Refusal):
            self.exit(role, token)
            raise

    def exit(self, role, token):
        lease = self.current_lease()
        if lease and lease.get("owner") == role and lease.get("invocation") == token:
            lease["state"] = "FAULTED_QUARANTINED"
            lease["ended_at_ms"] = time.time_ns() // 1_000_000
            store_state(self.lease_path, lease)

    def bridge_client(self):
        self.check_policy("p2")
        lease = self.current_lease()
        if not lease or lease.get("boot_id") != self.boot_id or lease.get("owner") != "p2":
            raise Refusal("P2 Bridge requires the approved P2 hardware owner")
        if lease.get("state") != "ACTIVE" or self.service_states()["p2"] != "active":
            raise Refusal("P2 hardware owner is inactive or quarantined")

    def status(self):
        lease = self.current_lease()
        states = self.service_states()
        state = "stopped" if lease is None else "reserved"
        if self.policy.get("verified_boot_id") != self.boot_id:
            state = "FAULTED_QUARANTINED"
        if lease is not None:
            owner = lease.get("owner")
            if lease.get("state") != "ACTIVE" or lease.get("boot_id") != self.boot_id:
                state = "FAULTED_QUARANTINED"
            elif owner in states and states[owner] in INACTIVE_STATES:
                state = "FAULTED_QUARANTINED"
        return {"schema_version": 2, "selected": self.selected, "requested": self.selected,
                "persisted_status": state, "operational_status": state, "runtime": self.selected,
                "transaction_status": "guarded-trial", "owner_lease": lease,
                "services": {"p2app": states["p2"], "saturn_bridge": states["xdma"]}}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("action", choices=("status", "claim", "exit", "bridge-start", "bridge-exit", "legacy-check"))
    parser.add_argument("role", choices=ROLES, nargs="?")
    parser.add_argument("token", nargs="?")
    args = parser.parse_args()
    if os.geteuid() != 0:
        raise Refusal("Owner inspection requires a privileged guard")
    if args.action == "legacy-check":
        if os.path.lexists(POLICY) or os.path.lexists(LEASE):
            raise Refusal("Radio is assigned to an isolated trial profile")
        legacy_check()
        return
    checked_directory(LOCK.parent)
    with os.fdopen(os.open(LOCK, os.O_CREAT | os.O_RDWR | os.O_NOFOLLOW | os.O_CLOEXEC, 0o600), "r+b") as lock:
        fcntl.flock(lock, fcntl.LOCK_EX)
        guard = Guard()
        if args.action == "status":
            print(json.dumps(guard.status()))
            return
        action, role = args.action, args.role
        if action.startswith("bridge-"):
            backend = os.environ.get("SATURN_BRIDGE_RADIO_BACKEND", "p2")
            if backend == "p2":
                if action == "bridge-start":
                    guard.bridge_client()
                return
            if backend != "xdma":
                raise Refusal("Unknown Bridge backend in trial unit")
            role = "xdma"
            action = "claim" if action == "bridge-start" else "exit"
        token = args.token or os.environ.get("INVOCATION_ID", "")
        if role not in ROLES or not re.fullmatch(r"[a-f0-9]{32}", token):
            raise Refusal("Owner invocation identity is missing or invalid")
        (guard.claim if action == "claim" else guard.exit)(role, token)


if __name__ == "__main__":
    try:
        main()
    except (OSError, Refusal, ValueError, subprocess.SubprocessError) as error:
        sys.exit(f"Saturn owner guard refused operation: {error}")
