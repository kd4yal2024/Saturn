#!/usr/bin/env python3
"""Offline ownership preflight against ordinary files and simulated services."""
import importlib.util
import json
import multiprocessing
import os
from pathlib import Path
import tempfile
import unittest
from unittest.mock import patch

SOURCE = Path(__file__).resolve().parents[1] / "saturn-radio-owner-guard.py"
spec = importlib.util.spec_from_file_location("owner_guard", SOURCE)
module = importlib.util.module_from_spec(spec)
spec.loader.exec_module(module)


class GuardTests(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)
        directory = Path(self.tmp.name)
        self.policy = directory / "policy.json"
        self.lease = directory / "lease.json"
        self.boot = directory / "boot"
        self.boot.write_text("verified-boot")
        self.proc = directory / "proc"
        self.proc.mkdir()
        self.module = directory / "module"
        self.module.mkdir()
        (self.module / "srcversion").write_text("ABCD")
        self.devices = directory / "dev"
        self.devices.mkdir()
        self.services = dict.fromkeys(module.SERVICES.values(), "inactive")
        for suffix in module.DEVICES:
            (self.devices / f"xdma0_{suffix}").touch()
        self.expected = {"software": 5, "product": 65536, "image": 1397096452}
        with (self.devices / "xdma0_user").open("wb") as registers:
            for key, offset in module.FPGA_REGISTERS.items():
                registers.seek(offset)
                registers.write(self.expected[key].to_bytes(4, "little"))

    def guard(self, selected):
        self.policy.write_text(json.dumps({
            "schema_version": 2, "selected": selected, "verified_boot_id": "verified-boot",
            "recovery_evidence": "fixture", "kernel_release": os.uname().release,
            "module_srcversion": "ABCD", "fpga_registers": self.expected,
        }))
        return module.Guard(self.policy, self.lease, self.boot, self.devices, self.proc,
                            lambda service, _: self.services[service], self.module, allow_regular=True)

    def test_pi_hpsdr_already_has_xdma_descriptor(self):
        guard = self.guard("xdma")
        holder = self.proc / "24564" / "fd"
        holder.mkdir(parents=True)
        (holder / "3").symlink_to(self.devices / "xdma0_c2h_1")
        with patch.object(guard, "check_devices") as hardware:
            with self.assertRaisesRegex(module.Refusal, "24564"):
                guard.claim("xdma", "candidate")
            hardware.assert_not_called()
        self.assertFalse(self.lease.exists())

    def test_running_bridge_or_p2_service_blocks_conflicting_launch(self):
        for candidate, active in [
            ("pihpsdr-direct", "p2app.service"),
            ("p2", "saturn-bridge.service"),
            ("xdma", "p2app.service"),
        ]:
            with self.subTest(candidate=candidate, active=active):
                guard = self.guard(candidate)
                self.services[active] = "activating"
                with patch.object(guard, "check_devices") as hardware:
                    with self.assertRaisesRegex(module.Refusal, active):
                        guard.claim(candidate, "invocation")
                    hardware.assert_not_called()
                self.services[active] = "inactive"

    def test_pi_hpsdr_crash_quarantines_before_supervisor_can_retry(self):
        guard = self.guard("pihpsdr-direct")
        guard.claim("pihpsdr-direct", "gui")
        guard.exit("pihpsdr-direct", "unrelated")
        self.assertEqual(guard.current_lease()["state"], "ACTIVE")
        # A dead launcher which did not run its trap still leaves a reservation.
        with self.assertRaisesRegex(module.Refusal, "reserved"):
            guard.claim("pihpsdr-direct", "restarted")
        guard.exit("pihpsdr-direct", "gui")
        self.assertEqual(guard.current_lease()["state"], "FAULTED_QUARANTINED")
        with self.assertRaisesRegex(module.Refusal, "quarantined"):
            guard.claim("pihpsdr-direct", "supervisor")
        with self.assertRaisesRegex(module.Refusal, "quarantined"):
            self.guard("xdma").claim("xdma", "unexpected-handoff")

    def test_stale_or_unknown_boot_fails_closed(self):
        self.boot.write_text("different-boot")
        guard = self.guard("p2")
        with self.assertRaisesRegex(module.Refusal, "qualified recovery"):
            guard.claim("p2", "reboot")
        self.assertFalse(self.lease.exists())

    def test_permission_failure_does_not_mean_no_open_devices(self):
        guard = self.guard("pihpsdr-direct")
        with patch.object(module, "inspect_open_devices", side_effect=PermissionError("hidden proc")):
            with self.assertRaises(PermissionError):
                guard.claim("pihpsdr-direct", "gui")
        self.assertFalse(self.lease.exists())

    def test_identity_mismatch_leaves_persisted_block(self):
        self.expected["image"] = 17
        guard = self.guard("xdma")
        with self.assertRaisesRegex(module.Refusal, "FPGA identity"):
            guard.claim("xdma", "changed")
        self.assertEqual(guard.current_lease()["state"], "FAULTED_QUARANTINED")

    def test_concurrent_claims_can_only_reserve_one_invocation(self):
        guard = self.guard("pihpsdr-direct")
        lock = self.lease.with_suffix(".lock")
        context = multiprocessing.get_context("fork")
        start = context.Event()
        results = context.Queue()

        def attempt(token):
            start.wait(timeout=2)
            with lock.open("a+") as handle:
                module.fcntl.flock(handle, module.fcntl.LOCK_EX)
                try:
                    guard.claim("pihpsdr-direct", token)
                except module.Refusal:
                    results.put(False)
                else:
                    results.put(True)

        contenders = [context.Process(target=attempt, args=(name,)) for name in ("gui", "concurrent")]
        for process in contenders:
            process.start()
        start.set()
        for process in contenders:
            process.join(timeout=2)
            self.assertEqual(process.exitcode, 0)
        self.assertEqual(sorted(results.get(timeout=1) for _ in contenders), [False, True])

    def test_p2_bridge_requires_current_selected_p2_owner(self):
        guard = self.guard("p2")
        with self.assertRaisesRegex(module.Refusal, "approved P2"):
            guard.bridge_client()
        guard.claim("p2", "startup")
        self.services["p2app.service"] = "active"
        guard.bridge_client()
        guard.exit("p2", "startup")
        with self.assertRaisesRegex(module.Refusal, "quarantined"):
            guard.bridge_client()


if __name__ == "__main__":
    unittest.main(verbosity=2)
