#!/usr/bin/env python3
"""Isolated regressions for qualification disposition and process cleanup."""
import importlib.util
import json
import os
from pathlib import Path
import signal
import subprocess
import sys
import tempfile
import threading
import time
import unittest


SPEC = importlib.util.spec_from_file_location("qualification_runner", Path(__file__).with_name("run_offline.py"))
R = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(R)


class RunnerTests(unittest.TestCase):
    def setUp(self):
        self.temporary = tempfile.TemporaryDirectory(prefix="saturn-runner-test-")
        self.addCleanup(self.temporary.cleanup)
        self.root = Path(self.temporary.name)
        for name in ("logs", "jobs", "tmp"):
            (self.root / name).mkdir()
        self.runner = R.Runner(self.root, self.root, R.environment(self.root / "tmp"))
        # Keep the same TERM/KILL behavior with shorter fixture-only grace.
        self.original_grace = R.GROUP_TERM_SECONDS, R.GROUP_KILL_SECONDS
        R.GROUP_TERM_SECONDS = R.GROUP_KILL_SECONDS = 0.15
        self.addCleanup(self.restore_grace)

    def restore_grace(self):
        R.GROUP_TERM_SECONDS, R.GROUP_KILL_SECONDS = self.original_grace

    def test_shell_children_use_the_qualification_python(self):
        output = subprocess.check_output(
            ["sh", "-c", 'python3 -c "import sys; print(sys.executable)"'],
            env=self.runner.env, text=True).strip()
        self.assertEqual(output, sys.executable)

    def unit(self, body, *, exit=True):
        code = "import unittest\n" + body + f"\nunittest.main(exit={exit!r})\n"
        return self.runner.run(R.job("unit", [sys.executable, "-c", code], result_format="unittest"))

    def test_pass_requires_a_nonempty_complete_unittest_summary(self):
        result = self.unit("class Checks(unittest.TestCase):\n def test_one(self): self.assertTrue(True)")
        self.assertEqual(result["status"], "passed")
        self.assertEqual(result["test_summary"], {"tests_run": 1, "skipped": 0, "expected_failures": 0})
        self.assertEqual(result["process_group_cleanup"]["signals"], [])

    def test_success_with_a_skipped_test_is_explicitly_incomplete(self):
        result = self.unit("class Checks(unittest.TestCase):\n def test_one(self): self.assertTrue(True)\n"
                           " @unittest.skip('missing qualified tool')\n def test_two(self): self.fail('unreachable')")
        self.assertEqual(result["exit_code"], 0)
        self.assertEqual(result["status"], "passed_with_skips")
        self.assertEqual(result["test_summary"]["skipped"], 1)
        persisted = json.loads((self.root / "jobs/unit.json").read_text())
        self.assertEqual(persisted["status"], "passed_with_skips")

    def test_zero_discovered_tests_are_not_a_pass(self):
        self.assertEqual(self.unit("", exit=False)["status"], "no_tests_run")

    def test_expected_failure_is_not_an_unqualified_pass(self):
        result = self.unit("class Checks(unittest.TestCase):\n @unittest.expectedFailure\n"
                           " def test_one(self): self.fail('known failure')")
        self.assertEqual(result["status"], "passed_with_expected_failures")

    def test_missing_summary_is_not_a_pass(self):
        result = self.runner.run(R.job("missing", [sys.executable, "-c", "print('OK')"],
                                       result_format="unittest"))
        self.assertEqual(result["status"], "unrecognized_test_summary")

    def orphan(self, name, timeout=2, leader_sleep=0):
        pidfile = self.root / (name + ".pid")
        ready = self.root / (name + ".ready")
        code = ("import os,pathlib,signal,time\n"
                f"pidfile=pathlib.Path({str(pidfile)!r})\nready=pathlib.Path({str(ready)!r})\n"
                "pid=os.fork()\n"
                "if pid==0:\n signal.signal(signal.SIGTERM,signal.SIG_IGN)\n"
                " ready.write_text('ready')\n time.sleep(10)\n os._exit(0)\n"
                "pidfile.write_text(str(pid))\n"
                "while not ready.exists(): time.sleep(0.005)\n"
                f"time.sleep({leader_sleep})\n")
        return R.job(name, [sys.executable, "-c", code], timeout=timeout), pidfile

    @staticmethod
    def executing(pid):
        try:
            text = Path(f"/proc/{pid}/stat").read_text()
            return text[text.rfind(")") + 2:].split()[0] != "Z"
        except FileNotFoundError:
            return False

    def kill_fixture(self, pidfile):
        if pidfile.exists():
            pid = int(pidfile.read_text())
            if self.executing(pid):
                os.kill(pid, signal.SIGKILL)

    def test_successful_leader_cannot_hide_an_unfinished_descendant(self):
        control = subprocess.Popen([sys.executable, "-c", "import time; time.sleep(10)"], start_new_session=True)
        spec, pidfile = self.orphan("orphan")
        try:
            result = self.runner.run(spec)
            self.assertEqual(result["exit_code"], 0)
            self.assertEqual(result["status"], "incomplete_descendants")
            self.assertTrue(result["process_group_cleanup"]["complete"])
            self.assertIn("SIGKILL", result["process_group_cleanup"]["signals"])
            self.assertFalse(self.executing(int(pidfile.read_text())))
            self.assertIsNone(control.poll(), "an unrelated process group must remain untouched")
        finally:
            self.kill_fixture(pidfile)
            control.terminate()
            control.wait(timeout=2)

    def test_timeout_kills_a_descendant_after_the_leader_dies_from_term(self):
        spec, pidfile = self.orphan("timeout", timeout=0.1, leader_sleep=10)
        try:
            result = self.runner.run(spec)
            self.assertEqual(result["status"], "timed_out")
            self.assertTrue(result["process_group_cleanup"]["complete"])
            self.assertEqual(result["process_group_cleanup"]["signals"], ["SIGTERM", "SIGKILL"])
            self.assertFalse(self.executing(int(pidfile.read_text())))
        finally:
            self.kill_fixture(pidfile)

    def test_cancellation_and_worker_share_one_cleanup_disposition(self):
        spec, pidfile = self.orphan("cancel", leader_sleep=10)
        results = []
        thread = threading.Thread(target=lambda: results.append(self.runner.run(spec)))
        thread.start()
        try:
            deadline = time.monotonic() + 2
            while not (self.root / "cancel.ready").exists() and time.monotonic() < deadline:
                time.sleep(0.005)
            self.assertTrue((self.root / "cancel.ready").exists())
            self.runner.cancel()
            thread.join(timeout=2)
            self.assertFalse(thread.is_alive())
            self.assertEqual(results[0]["status"], "cancelled")
            self.assertEqual(results[0]["process_group_cleanup"]["reason"], "cancelled")
            self.assertFalse(self.executing(int(pidfile.read_text())))
        finally:
            self.runner.cancel()
            self.kill_fixture(pidfile)
            thread.join(timeout=2)

    @unittest.skipIf(os.geteuid() == 0, "the qualification CLI deliberately refuses root")
    def test_sigterm_of_the_cli_records_interruption_and_cleans_its_job(self):
        project = self.root / "project"
        (project / "qualification").mkdir(parents=True)
        (project / "qualification/run_offline.py").write_text(Path(R.__file__).read_text())
        (project / "tests").mkdir()
        (project / "tests/test-saturn-release-config.py").write_text(
            "import os,pathlib,signal,time\n"
            "root=pathlib.Path(os.environ['TMPDIR'])\n"
            "(root/'term-parent').write_text(str(os.getpid()))\n"
            "pid=os.fork()\n"
            "if pid==0:\n signal.signal(signal.SIGTERM,signal.SIG_IGN)\n"
            " (root/'term-ready').write_text('ready')\n time.sleep(10)\n os._exit(0)\n"
            "(root/'term-child').write_text(str(pid))\ntime.sleep(10)\n")
        pin = project / "update_manager/saturn-bridge/scripts/source-pin.py"
        pin.parent.mkdir(parents=True)
        pin.write_text("print('1'*64)\n")
        for args in (["init", "--quiet"], ["add", "."],
                     ["-c", "user.name=fixture", "-c", "user.email=fixture@example.invalid",
                      "commit", "--no-gpg-sign", "-qm", "fixture"]):
            subprocess.run(["git", "-c", "core.hooksPath=/dev/null", "-C", str(project), *args],
                           env=self.runner.env, check=True, capture_output=True, timeout=5)
        output = self.root / "cli-evidence"
        process = subprocess.Popen([sys.executable, str(project / "qualification/run_offline.py"),
                                    "--output", str(output), "--only", "release-config"],
                                   env=self.runner.env, stdout=subprocess.PIPE,
                                   stderr=subprocess.STDOUT, text=True, start_new_session=True)
        child = output / "tmp/term-child"
        parent = output / "tmp/term-parent"
        try:
            deadline = time.monotonic() + 5
            while not (output / "tmp/term-ready").exists() and time.monotonic() < deadline:
                if process.poll() is not None:
                    self.fail(process.communicate()[0])
                time.sleep(0.01)
            self.assertTrue((output / "tmp/term-ready").exists())
            process.send_signal(signal.SIGTERM)
            log, _ = process.communicate(timeout=5)
            self.assertNotEqual(process.returncode, 0, log)
            evidence = json.loads((output / "run.json").read_text())
            self.assertEqual(evidence["outcome"], "interrupted_or_runner_error")
            job = json.loads((output / "jobs/release-config.json").read_text())
            self.assertEqual(job["status"], "cancelled")
            self.assertTrue(job["process_group_cleanup"]["complete"])
            self.assertFalse(self.executing(int(child.read_text())))
        finally:
            if process.poll() is None:
                os.killpg(process.pid, signal.SIGKILL)
                process.communicate(timeout=2)
            if parent.exists():
                try:
                    os.killpg(int(parent.read_text()), signal.SIGKILL)
                except ProcessLookupError:
                    pass
            self.kill_fixture(child)


if __name__ == "__main__":
    unittest.main()
