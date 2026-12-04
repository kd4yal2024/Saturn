#!/usr/bin/env python3
"""Exercise uninstall failure paths against an isolated filesystem and services.

The production script refuses this fixture root when executed as root. These
tests neither inspect nor stop the host's services and never open radio nodes.
"""

import fcntl
import hashlib
import json
import os
from pathlib import Path
import subprocess
import tempfile
import unittest


SCRIPT = Path(__file__).resolve().parents[1] / "update_manager/uninstall_saturn_go_nginx.sh"
UNITS = ["saturn-go.service", "saturn-bridge.service", "saturn-go-watchdog.service",
         "saturn-go-watchdog.timer", "saturn-fftw-wisdom.service", "saturn-fftw-wisdom.timer"]
COMMAND_FIXTURE = r'''#!/usr/bin/env python3
import json, os, pathlib, sys
root=pathlib.Path(os.environ['SATURN_UNINSTALL_TEST_ROOT'])
name=pathlib.Path(sys.argv[0]).name
args=sys.argv[1:]
with (root/'calls.jsonl').open('a') as f: f.write(json.dumps([name,*args])+'\n')
if name=='pgrep': raise SystemExit(int(os.environ.get('FAKE_PGREP_STATUS','1')))
if name=='nginx': raise SystemExit(int(os.environ.get('FAKE_NGINX_INVALID','0')))
if name!='systemctl': raise SystemExit(0)
units=json.loads((root/'units.json').read_text())
if args[0] in ('list-unit-files','list-units'):
    if os.environ.get('FAKE_INVENTORY_FAILURE')==args[0]: raise SystemExit(1)
    for unit in units: print(unit+' enabled')
elif args[0]=='stop':
    if os.environ.get('FAKE_STOP_FAILURE')==args[1]: raise SystemExit(5)
elif args[0]=='disable':
    if os.environ.get('FAKE_DISABLE_FAILURE')==args[1]: raise SystemExit(6)
elif args[0]=='show':
    if args[1]=='nginx':
        print(os.environ.get('FAKE_NGINX_STATE','active'))
        raise SystemExit(0)
    print('ActiveState='+os.environ.get('FAKE_ACTIVE_STATE','inactive'))
    print('MainPID='+os.environ.get('FAKE_MAIN_PID','0'))
    print('ControlPID='+os.environ.get('FAKE_CONTROL_PID','0'))
    print('ControlGroup='+(os.environ.get('FAKE_CONTROL_GROUP','') if args[1]=='saturn-go.service' else ''))
elif args[:2]==['reload','nginx']:
    counter=root/'nginx-reloads'
    n=int(counter.read_text()) if counter.exists() else 0
    counter.write_text(str(n+1))
    mode=os.environ.get('FAKE_NGINX_RELOAD_FAILURE','')
    if mode=='always' or (mode=='first' and n==0): raise SystemExit(7)
'''


@unittest.skipIf(os.geteuid() == 0, "fixture-root execution deliberately refuses root")
class Uninstall(unittest.TestCase):
    def setUp(self):
        self.temporary = tempfile.TemporaryDirectory(prefix="saturn-uninstall-")
        self.root = Path(self.temporary.name)
        self.addCleanup(self.temporary.cleanup)
        (self.root / "bin").mkdir()
        for name in ("systemctl", "pgrep", "nginx", "apt-get"):
            p = self.root / "bin" / name
            p.write_text(COMMAND_FIXTURE)
            p.chmod(0o755)
        (self.root / "units.json").write_text(json.dumps(UNITS))
        self.files = [f"etc/systemd/system/{name}" for name in UNITS] + [
            "etc/nginx/sites-available/saturn", "etc/nginx/conf.d/saturn_sse_map.conf",
            "etc/nginx/.htpasswd", "etc/sudoers.d/saturn-go-maintenance",
            "opt/saturn-go/bin/saturn-go", "var/lib/saturn-web/operator.txt",
            "var/lib/saturn-state/settings.json", "var/cache/saturn-bridge/derived-cache",
            "usr/local/lib/saturn-go/saturn-health-watchdog.sh",
            "usr/local/lib/saturn-go/scripts/saturn-fftw-wisdom.sh",
            "usr/local/lib/saturn-go/scripts/operator-custom.sh",
            "opt/saturn/releases/retained-release/bin/p2app"]
        for relative in self.files:
            p = self.root / relative
            p.parent.mkdir(parents=True, exist_ok=True)
            p.write_text(f"fixture: {relative}\n")
        link = self.root / "etc/nginx/sites-enabled/saturn"
        link.parent.mkdir(parents=True)
        link.symlink_to("../sites-available/saturn")
        self.policy = self.root / "etc/default/saturn-release-activate"
        self.policy.parent.mkdir(parents=True)
        self.policy_original = '# operator settings\nACTIVATION_ENABLED="1"\nREADY_TIMEOUT_SECONDS="30"\n'
        self.policy.write_text(self.policy_original)
        self.policy.chmod(0o640)

    def run_uninstall(self, *args, **overrides):
        env = dict(os.environ, SATURN_UNINSTALL_TEST_ROOT=str(self.root), **overrides)
        result = subprocess.run(["bash", str(SCRIPT), "--yes", *args], env=env,
                                capture_output=True, text=True, timeout=15)
        return result

    def calls(self):
        p = self.root / "calls.jsonl"
        return [json.loads(line) for line in p.read_text().splitlines()] if p.exists() else []

    def assert_original_files(self):
        for relative in self.files:
            self.assertEqual((self.root / relative).read_text(), f"fixture: {relative}\n", relative)
        self.assertEqual(self.policy.read_text(), self.policy_original)

    def test_success_disables_activation_atomically_preserving_policy_metadata(self):
        original = self.policy.stat()
        with self.policy.open() as held:
            result = self.run_uninstall()
            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertEqual(held.read(), self.policy_original, "the old open inode must not be rewritten in place")
        self.assertEqual(self.policy.read_text(), self.policy_original.replace('ACTIVATION_ENABLED="1"', 'ACTIVATION_ENABLED="0"'))
        current = self.policy.stat()
        self.assertNotEqual(original.st_ino, current.st_ino)
        self.assertEqual((current.st_uid, current.st_gid, current.st_mode),
                         (original.st_uid, original.st_gid, original.st_mode))

    def test_custom_activation_lock_excludes_uninstall(self):
        self.policy_original += 'LOCK_FILE="/run/lock/custom-activation.lock"\n'
        self.policy.write_text(self.policy_original)
        lock = self.root / "run/lock/custom-activation.lock"
        lock.parent.mkdir(parents=True)
        with lock.open("w") as held:
            fcntl.flock(held, fcntl.LOCK_EX | fcntl.LOCK_NB)
            result = self.run_uninstall()
        self.assertEqual(result.returncode, 75, result.stderr)
        self.assert_original_files()
        self.assertEqual(self.calls(), [])

    def test_unsafe_activation_policy_is_rejected_before_service_changes(self):
        self.policy.chmod(0o666)
        result = self.run_uninstall()
        self.assertNotEqual(result.returncode, 0)
        self.assert_original_files()
        self.assertEqual(self.calls(), [])

    def test_fifo_activation_policy_is_refused_without_waiting_for_writer(self):
        self.policy.unlink()
        os.mkfifo(self.policy, 0o600)
        result = self.run_uninstall()
        self.assertNotEqual(result.returncode, 0)
        self.assertEqual(self.calls(), [])

    def test_duplicate_activation_settings_are_all_disabled(self):
        self.policy.write_text(self.policy_original + "ACTIVATION_ENABLED='1'")
        result = self.run_uninstall()
        self.assertEqual(result.returncode, 0, result.stderr)
        settings = [line for line in self.policy.read_text().splitlines() if line.startswith("ACTIVATION_ENABLED=")]
        self.assertEqual(settings, ['ACTIVATION_ENABLED="0"', 'ACTIVATION_ENABLED="0"'])

    def test_absent_activation_policy_stays_absent(self):
        self.policy.unlink()
        result = self.run_uninstall()
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertFalse(self.policy.exists())

    def test_success_preserves_auth_state_custom_helpers_and_release_sources(self):
        result = self.run_uninstall()
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        for relative in ("etc/nginx/.htpasswd", "opt/saturn-go/bin/saturn-go",
                         "var/lib/saturn-state/settings.json", "var/lib/saturn-web/operator.txt",
                         "usr/local/lib/saturn-go/scripts/operator-custom.sh",
                         "opt/saturn/releases/retained-release/bin/p2app"):
            self.assertTrue((self.root / relative).exists(), relative)
        for unit in UNITS:
            self.assertFalse((self.root / "etc/systemd/system" / unit).exists())
        self.assertFalse((self.root / "etc/nginx/sites-enabled/saturn").is_symlink())
        calls = self.calls()
        self.assertLess(calls.index(["systemctl", "stop", "saturn-go-watchdog.timer"]),
                        calls.index(["systemctl", "stop", "saturn-go.service"]))
        self.assertFalse(any(c[0] == "apt-get" for c in calls))

    def test_explicit_remove_auth(self):
        result = self.run_uninstall("--remove-auth")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertFalse((self.root / "etc/nginx/.htpasswd").exists())

    def test_default_keep_auth_preserves_existing_symlink(self):
        auth = self.root / "etc/nginx/.htpasswd"
        auth.unlink()
        with tempfile.TemporaryDirectory(prefix="saturn-other-auth-") as outside:
            target = Path(outside) / "credentials"
            target.write_text("other site credentials")
            auth.symlink_to(target)
            result = self.run_uninstall()
            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertTrue(auth.is_symlink())
            self.assertEqual(target.read_text(), "other site credentials")

    def test_purge_removes_legacy_runtime_but_preserves_auth_and_immutable_release(self):
        result = self.run_uninstall("--purge")
        self.assertEqual(result.returncode, 0, result.stderr)
        for relative in ("opt/saturn-go", "var/lib/saturn-web", "var/lib/saturn-state"):
            self.assertFalse((self.root / relative).exists(), relative)
        self.assertTrue((self.root / "etc/nginx/.htpasswd").exists())
        self.assertTrue((self.root / "opt/saturn/releases/retained-release/bin/p2app").exists())

    def test_dry_run_changes_no_owned_files_and_calls_no_mutation(self):
        result = self.run_uninstall("--dry-run", "--purge", "--remove-auth", "--remove-packages")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assert_original_files()
        self.assertFalse((self.root / "run").exists())
        self.assertEqual([c[:2] for c in self.calls()], [
            ["systemctl", "list-unit-files"], ["systemctl", "list-units"]])

    def test_inventory_failures_retain_files_and_stop_nothing(self):
        for command in ("list-unit-files", "list-units"):
            with self.subTest(command=command):
                result = self.run_uninstall(FAKE_INVENTORY_FAILURE=command)
                self.assertNotEqual(result.returncode, 0)
                self.assert_original_files()
        self.assertFalse(any(c[:2] == ["systemctl", "stop"] for c in self.calls()))

    def test_dry_run_fails_when_inventory_unreachable(self):
        result = self.run_uninstall("--dry-run", FAKE_INVENTORY_FAILURE="list-units")
        self.assertNotEqual(result.returncode, 0)
        self.assert_original_files()
        self.assertNotIn("[OK]", result.stdout)

    def test_shared_lock_permissions_survive_failed_uninstall(self):
        result = self.run_uninstall(FAKE_INVENTORY_FAILURE="list-unit-files")
        self.assertNotEqual(result.returncode, 0)
        directory = self.root / "run/lock/saturn-maintenance"
        self.assertEqual(directory.stat().st_mode & 0o777, 0o750)
        self.assertEqual(directory.stat().st_gid, (self.root / "var/lib/saturn-state").stat().st_gid)
        for lock in directory.glob("*.lock"):
            self.assertEqual(lock.stat().st_mode & 0o777, 0o660, lock.name)
            self.assertEqual(lock.stat().st_gid, directory.stat().st_gid, lock.name)

    def test_stop_failure_retains_all_files(self):
        result = self.run_uninstall(FAKE_STOP_FAILURE="saturn-bridge.service")
        self.assertNotEqual(result.returncode, 0)
        self.assert_original_files()
        self.assertFalse(any(c[:2] == ["systemctl", "daemon-reload"] for c in self.calls()))

    def test_still_active_or_owned_process_retains_files(self):
        for env in ({"FAKE_ACTIVE_STATE": "deactivating"}, {"FAKE_MAIN_PID": "123"},
                    {"FAKE_CONTROL_PID": "456"}):
            with self.subTest(env=env):
                result = self.run_uninstall(**env)
                self.assertNotEqual(result.returncode, 0)
                self.assert_original_files()

    def test_disable_failure_retains_all_files(self):
        result = self.run_uninstall(FAKE_DISABLE_FAILURE="saturn-go.service")
        self.assertNotEqual(result.returncode, 0)
        self.assert_original_files()

    def prepare_cgroup(self, content=None):
        base = self.root / "sys/fs/cgroup"
        base.mkdir(parents=True)
        (base / "cgroup.controllers").write_text("cpu memory pids\n")
        target = base / "system.slice/saturn-go.service"
        if content is not None:
            target.mkdir(parents=True)
            (target / "cgroup.events").write_text(content)
        return target

    def test_zero_main_pid_with_leftover_cgroup_workers_retains_all_files(self):
        self.prepare_cgroup("populated 1\nfrozen 0\n")
        result = self.run_uninstall(FAKE_CONTROL_GROUP="/system.slice/saturn-go.service", FAKE_ACTIVE_STATE="failed")
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("remaining workers", result.stderr)
        self.assert_original_files()

    def test_removed_cgroup_after_stop_is_allowed(self):
        self.prepare_cgroup()
        result = self.run_uninstall(FAKE_CONTROL_GROUP="/system.slice/saturn-go.service")
        self.assertEqual(result.returncode, 0, result.stderr)

    def test_empty_cgroup_after_stop_is_allowed(self):
        self.prepare_cgroup("populated 0\nfrozen 0\n")
        result = self.run_uninstall(FAKE_CONTROL_GROUP="/system.slice/saturn-go.service")
        self.assertEqual(result.returncode, 0, result.stderr)

    def test_unreadable_referenced_cgroup_retains_all_files(self):
        target = self.prepare_cgroup("populated 0\n")
        events = target / "cgroup.events"
        events.chmod(0)
        result = self.run_uninstall(FAKE_CONTROL_GROUP="/system.slice/saturn-go.service")
        self.assertNotEqual(result.returncode, 0)
        self.assert_original_files()

    def test_missing_events_in_present_cgroup_retains_all_files(self):
        target = self.prepare_cgroup("populated 0\n")
        (target / "cgroup.events").unlink()
        result = self.run_uninstall(FAKE_CONTROL_GROUP="/system.slice/saturn-go.service")
        self.assertNotEqual(result.returncode, 0)
        self.assert_original_files()

    def test_unmanaged_process_or_failed_process_query_retains_files(self):
        for status in ("0", "2"):
            with self.subTest(status=status):
                result = self.run_uninstall(FAKE_PGREP_STATUS=status)
                self.assertNotEqual(result.returncode, 0)
                self.assert_original_files()

    def test_concurrent_maintenance_refuses_before_service_changes(self):
        lock = self.root / "run/lock/saturn-maintenance/release.lock"
        lock.parent.mkdir(parents=True)
        with lock.open("w") as held:
            fcntl.flock(held, fcntl.LOCK_EX | fcntl.LOCK_NB)
            result = self.run_uninstall()
        self.assertEqual(result.returncode, 75, result.stderr)
        self.assert_original_files()
        self.assertEqual(self.calls(), [])

    def test_failed_nginx_validation_restores_config_and_retains_all_files(self):
        result = self.run_uninstall("--purge", "--remove-auth", FAKE_NGINX_INVALID="1")
        self.assertNotEqual(result.returncode, 0)
        self.assert_original_files()
        link = self.root / "etc/nginx/sites-enabled/saturn"
        self.assertTrue(link.is_symlink())
        self.assertEqual(os.readlink(link), "../sites-available/saturn")
        self.assertEqual(list((self.root / "etc/nginx").glob(".saturn-uninstall.*")), [])
        self.assertFalse(any(c[:2] == ["systemctl", "reload"] for c in self.calls()))

    def test_failed_nginx_reload_restores_files_and_reports_failure(self):
        for mode in ("first", "always"):
            with self.subTest(mode=mode):
                count = self.root / "nginx-reloads"
                if count.exists(): count.unlink()
                result = self.run_uninstall("--purge", "--remove-auth", FAKE_NGINX_RELOAD_FAILURE=mode)
                self.assertNotEqual(result.returncode, 0)
                self.assert_original_files()
                self.assertEqual(count.read_text(), "2")
                self.assertNotIn("[OK]", result.stdout)
                self.assertEqual(list((self.root / "etc/nginx").glob(".saturn-uninstall.*")), [])

    def test_inactive_nginx_is_not_started_or_reloaded(self):
        result = self.run_uninstall(FAKE_NGINX_STATE="inactive")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertFalse(any(c[:2] == ["systemctl", "reload"] for c in self.calls()))
        self.assertFalse(any(c[:2] == ["systemctl", "start"] for c in self.calls()))

    def test_transitioning_nginx_retains_all_files(self):
        result = self.run_uninstall(FAKE_NGINX_STATE="deactivating")
        self.assertNotEqual(result.returncode, 0)
        self.assert_original_files()

    def test_pending_nginx_recovery_is_preserved(self):
        pending = self.root / "etc/nginx/.saturn-uninstall.interrupted"
        pending.mkdir()
        (pending / "manifest.json").write_text("preserved recovery record")
        result = self.run_uninstall()
        self.assertNotEqual(result.returncode, 0)
        self.assert_original_files()
        self.assertEqual((pending / "manifest.json").read_text(), "preserved recovery record")
        self.assertEqual(self.calls(), [])

    def test_symlink_parent_refused_without_touching_external_directory(self):
        with tempfile.TemporaryDirectory(prefix="saturn-uninstall-outside-") as outside:
            outside_path = Path(outside)
            (outside_path / "sentinel").write_text("unchanged")
            (self.root / "var/lib/saturn-state/settings.json").unlink()
            (self.root / "var/lib/saturn-state").rmdir()
            (self.root / "var/lib/saturn-state").symlink_to(outside_path)
            result = self.run_uninstall("--purge")
            self.assertNotEqual(result.returncode, 0)
            self.assertEqual((outside_path / "sentinel").read_text(), "unchanged")
            self.assertEqual(self.calls(), [])


if __name__ == "__main__":
    unittest.main()
