#!/usr/bin/env python3
"""Run real readiness scripts on temporary sysfs fixtures, without radio I/O."""
import os
from pathlib import Path
import stat
import subprocess
import tempfile
import unittest

SCRIPTS = Path(__file__).resolve().parents[1] / "scripts"
BUILD_ID = "0123456789abcdef1234567890abcdef01234567"


class Activation(unittest.TestCase):
    def setUp(self):
        work = tempfile.TemporaryDirectory()
        self.addCleanup(work.cleanup)
        self.root = Path(work.name)
        self.env = {
            "PATH": str(self.root) + ":/usr/bin:/bin",
            "SATURN_XDMA_DEVICE_NODE": str(self.root / "xdma0_user"),
            "SATURN_XDMA_UDEV_NODE": str(self.root / "friendly"),
            "SATURN_XDMA_READY_TIMEOUT_SECONDS": "2",
            "SATURN_XDMA_TRANSIENT_MARKER": "1",
            "SATURN_XDMA_DOCTOR_PATH": str(self.root / "saturn-xdma-doctor.sh"),
            "FILE": str(self.root / "xdma.ko"),
            "BUILD_ID": BUILD_ID,
        }
        for name in ["saturn-xdma-doctor.sh", "saturn-xdma-verify.sh",
                     "saturn-xdma-ready.sh", "fix-xdma.sh"]:
            script = (SCRIPTS / name).read_text()
            for path in ["/sys/", "/lib/modules/", "/var/tmp/"]:
                script = script.replace(path, str(self.root) + path)
            if name == "fix-xdma.sh":
                script = script.split('\nmain(){')[0]
            self.executable(name, script)
        self.executable("modinfo", """#!/bin/bash
case $* in
  "-k "*) echo "$FILE";;
  "-F saturn_xdma "*) echo "${STATE_ABI-state-v1}";;
  "-F name "*) echo xdma;;
  "-F parm "*) echo "interrupt_mode:uint"; echo "poll_mode:uint"
              if [[ -z "$OLD_DRIVER" ]]; then echo "strict_completion:bool"; fi;;
  "-F vermagic "*) echo "${RELEASE-6.18} SMP";;
  *) exit 1;;
esac
""")
        self.executable("readelf", '#!/bin/bash\necho "Build ID: $BUILD_ID"\n')
        self.executable("modprobe", """#!/bin/bash
echo "$*" >>calls
case $* in
  *--show-depends*pci:*) echo "insmod ${PCI_PLAN-$FILE} $OPTIONS";;
  *--show-depends*) echo "insmod $FILE $OPTIONS";;
  *) exit 13;;
esac
""")
        self.executable("depmod", "#!/bin/bash\necho depmod >>calls\n")
        self.executable("systemctl", """#!/bin/bash
case "$*" in
  *p2app.service) echo "${P2-inactive}";;
  *saturn-bridge.service) echo "${BRIDGE-inactive}";;
  *) exit 2;;
esac
""")
        self.executable("id", "#!/bin/bash\necho 0\n")
        Path(self.env["FILE"]).touch()
        self.module = self.root / "sys/module/xdma"
        note = self.module / "notes/.note.gnu.build-id"
        note.parent.mkdir(parents=True)
        note.write_bytes(bytes.fromhex("040000001400000003000000474e5500" + BUILD_ID))
        (self.module / "initstate").write_text("live")
        (self.module / "refcnt").write_text("0")
        self.pci = self.root / "sys/bus/pci/devices/0000:01:00.0"
        self.pci.mkdir(parents=True)
        (self.pci / "vendor").write_text("0x10ee")
        (self.pci / "device").write_text("0x7024")
        driver = self.root / "sys/bus/pci/drivers/xdma"
        driver.mkdir(parents=True)
        (driver / "module").symlink_to(self.module)
        (self.pci / "driver").symlink_to(driver)
        self.state = self.pci / "xdma_state"
        self.state.write_text("online")
        for node, dummy in zip(["user", "c2h_0", "c2h_1", "h2c_0", "h2c_1"],
                               ["null", "zero", "full", "random", "urandom"]):
            path = self.root / ("xdma0_" + node)
            path.symlink_to("/dev/" + dummy)
            info = path.stat()
            self.assertTrue(stat.S_ISCHR(info.st_mode))
            cls = self.root / "sys/class/xdma" / path.name
            cls.mkdir(parents=True)
            (cls / "device").symlink_to(self.pci)
            devnum = f"{os.major(info.st_rdev)}:{os.minor(info.st_rdev)}"
            parent = self.root / "sys/dev/char"
            parent.mkdir(parents=True, exist_ok=True)
            (parent / devnum).symlink_to(cls)
        (self.root / "friendly").symlink_to(self.root / "xdma0_user")

    def executable(self, name, script):
        target = self.root / name
        target.write_text(script)
        target.chmod(0o755)

    def invoke(self, *args, ok=True):
        result = subprocess.run(args, cwd=self.root, env=self.env, text=True,
                                capture_output=True, timeout=6)
        self.assertEqual(result.returncode == 0, ok, result)
        return result.stdout.strip()

    def stage(self):
        return self.invoke("./saturn-xdma-doctor.sh", "--stage-only", "--skip-service-check")

    def test_ready(self):
        self.assertEqual(self.stage(), "OK")
        self.invoke("./saturn-xdma-ready.sh")
        for line in (self.root / "calls").read_text().splitlines():
            self.assertIn("--show-depends", line)

    def test_kernel_floor(self):
        for k, ok in (("5.15.0-208-generic", False), ("5.18.0", True),
                      ("6.18.50+rpt-rpi-v8", True), ("4.19.5", False)):
            self.invoke("bash", "-ec", 'source ./saturn-xdma-verify.sh; xdma_supported_kernel "$1"',
                        "fixture", k, ok=ok)

    def test_legacy_module_with_new_options(self):
        self.env["OPTIONS"] = "strict_completion=1 interrupt_mode=1 poll_mode=0"
        self.assertEqual(self.stage(), "OK")
        self.env["OLD_DRIVER"] = "1"
        self.assertEqual(self.stage(), "XDMA_LOAD_PLAN_INVALID")
        self.invoke("./saturn-xdma-ready.sh", ok=False)

    def test_conflicting_configuration(self):
        for options in ("strict_completion=1 poll_mode=1 interrupt_mode=1",
                        "interrupt_mode=2 strict_completion=1",
                        "interrupt_mode=1 interrupt_mode=0", "poll_mode=two"):
            self.env["OPTIONS"] = options
            self.assertEqual(self.stage(), "XDMA_LOAD_PLAN_INVALID")

    def test_quarantine(self):
        self.state.write_text("quarantined\n")
        self.assertEqual(self.stage(), "XDMA_QUARANTINED")
        self.invoke("./saturn-xdma-ready.sh", ok=False)

    def test_offline_or_missing(self):
        self.state.write_text("offline")
        self.assertEqual(self.stage(), "XDMA_OFFLINE")
        self.state.unlink()
        self.assertEqual(self.stage(), "XDMA_OFFLINE")

    def test_legacy_compatibility(self):
        self.state.unlink()
        self.env["STATE_ABI"] = ""
        self.assertEqual(self.stage(), "OK")

    def test_ambiguous_endpoint(self):
        (self.pci.parent / "0000:02:00.0").symlink_to(self.pci)
        self.assertEqual(self.stage(), "XDMA_ENDPOINT_AMBIGUOUS")

    def test_binding_mismatch(self):
        (self.pci / "driver").unlink()
        self.assertEqual(self.stage(), "XDMA_NOT_BOUND")

    def test_missing_node(self):
        for ch in ("h2c_1", "c2h_0", "c2h_1", "h2c_0", "user"):
            node = self.root / ("xdma0_" + ch)
            dummy = node.readlink()
            node.unlink()
            self.assertEqual(self.stage(), "XDMA_DEVNODE_MISSING")
            node.symlink_to(dummy)

    def test_foreign_node(self):
        node = self.root / "sys/class/xdma/xdma0_c2h_0/device"
        node.unlink()
        node.symlink_to(self.pci.parent)
        self.assertEqual(self.stage(), "XDMA_DEVNODE_MISSING")

    def test_swapped_node(self):
        node = self.root / "xdma0_c2h_0"
        node.unlink()
        node.symlink_to(self.root / "xdma0_h2c_0")
        self.assertEqual(self.stage(), "XDMA_DEVNODE_MISSING")

    def test_friendly_optional(self):
        (self.root / "friendly").unlink()
        self.assertEqual(self.stage(), "XDMA_UDEV_SYMLINK_MISSING")
        self.invoke("./saturn-xdma-ready.sh")

    def test_unknown_identity(self):
        (self.module / "notes/.note.gnu.build-id").write_bytes(b"short")
        self.assertEqual(self.stage(), "XDMA_BUILD_UNVERIFIED")

    def test_stale_loaded_build(self):
        self.env["BUILD_ID"] = "a" * 40
        self.assertEqual(self.stage(), "XDMA_BUILD_MISMATCH")
        self.invoke("./saturn-xdma-ready.sh", ok=False)

    def test_doctor_error_with_success_text(self):
        self.executable("saturn-xdma-doctor.sh", "#!/bin/bash\necho OK\nexit 1\n")
        self.invoke("./saturn-xdma-ready.sh", ok=False)

    def test_alias_and_build_policy(self):
        cmd = 'source ./saturn-xdma-verify.sh; xdma_verify_selection 6.18 "$FILE"'
        self.invoke("bash", "-ec", cmd)
        for key, value in (("PCI_PLAN", "other.ko"), ("STATE_ABI", "offline"),
                           ("RELEASE", "5.15")):
            self.env[key] = value
            self.invoke("bash", "-ec", cmd, ok=False)
            del self.env[key]

    def test_active_owners_block_maintenance(self):
        cmd = "source ./fix-xdma.sh; require_inactive_owners"
        self.invoke("bash", "-c", cmd)
        for owner in ("P2", "BRIDGE"):
            for state in ("active", "activating", "failed", "unknown"):
                self.env[owner] = state
                self.invoke("bash", "-c", cmd, ok=False)
            del self.env[owner]

    def test_failed_unload_aborts_install(self):
        cmd = """source ./fix-xdma.sh
acquire_radio_lock() { :; }
check_direct_target() { :; }
install_built_for_kernel() { touch changed; }
DOCTOR_SCRIPT=./saturn-xdma-doctor.sh
activate_direct_module 6.18 .
"""
        self.invoke("bash", "-c", cmd, ok=False)
        calls = (self.root / "calls").read_text().splitlines()
        self.assertEqual([line for line in calls if "--show-depends" not in line], ["-r xdma"])
        self.assertFalse((self.root / "changed").exists())

    def test_scoped_file_rollback(self):
        (self.root / "var/tmp").mkdir(parents=True)
        update = self.root / "lib/modules/6.18/updates"
        (update / "dkms").mkdir(parents=True)
        old = update / "xdma.ko.xz"
        protected = update / "dkms/xdma.ko"
        old.write_bytes(b"known-good")
        protected.write_bytes(b"separate")
        cmd = """source ./fix-xdma.sh
snapshot_direct_module 6.18
echo new >lib/modules/6.18/updates/xdma.ko
rm lib/modules/6.18/updates/xdma.ko.xz
die "fixture failure"
"""
        self.invoke("bash", "-c", cmd, ok=False)
        self.assertEqual(old.read_bytes(), b"known-good")
        self.assertEqual(protected.read_bytes(), b"separate")
        self.assertFalse((update / "xdma.ko").exists())
        self.assertEqual((self.root / "calls").read_text().strip(), "depmod")


if __name__ == "__main__":
    unittest.main(verbosity=2)
