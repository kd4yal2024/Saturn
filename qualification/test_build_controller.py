#!/usr/bin/env python3
"""Controller regressions. These do not simulate successful application builds."""
import argparse
import importlib.util
import json
import os
import signal
from pathlib import Path
import subprocess
import sys
import tempfile
import time
import unittest

sys.dont_write_bytecode = True
parser = argparse.ArgumentParser()
parser.add_argument("--source", type=Path, required=True)
parser.add_argument("--package", type=Path, required=True)
ARGS = parser.parse_args()
ARGS.source = ARGS.source.resolve(strict=True)
ARGS.package = ARGS.package.resolve(strict=True)
HERE = Path(__file__).resolve().parent
spec = importlib.util.spec_from_file_location("build_controller", HERE / "build_exact_candidate.py")
m = importlib.util.module_from_spec(spec)
spec.loader.exec_module(m)
SOURCE_COMMIT = m.git(ARGS.source, "rev-parse", "HEAD")


class ControllerTests(unittest.TestCase):
    def test_reaper_does_not_keep_a_finished_process_group_visible(self):
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            for name in ("logs", "jobs"):
                (root / name).mkdir()
            runner = object.__new__(m.Matrix)
            runner.out = root
            runner.profile = {"command_timeout_seconds": 4}
            runner.environment = m.clean_env()
            runner.qual = m.load(ARGS.source / "qualification/run_offline.py", "early_reaping")
            runner.interrupted = None
            code = r"""
import os,signal,subprocess,time
leader = subprocess.Popen(["sh","-c","sleep 30 & echo $!; wait"], stdout=subprocess.PIPE,
                          text=True, process_group=0)
assert leader.stdout.readline().strip().isdigit()
os.killpg(leader.pid, signal.SIGTERM)
assert leader.wait(timeout=1) != 0
deadline = time.monotonic() + 2
while time.monotonic() < deadline:
    try:
        os.killpg(leader.pid, 0)
    except ProcessLookupError:
        break
    time.sleep(.01)
else:
    raise AssertionError("retired group remained visible")
"""
            record = {"name": "early-reaping"}
            runner.command(record, [sys.executable, "-c", code], root)
            self.assertTrue(record["commands"][0]["cleanup"]["complete"])

    def test_recorded_catalog_contains_debug_only_and_serial_native_cases(self):
        commands = {job.get("test"): m.command_templates(job)[0]
                    for job in m.jobs() if job["action"] == "native-selected"}
        sstv = commands["robot36_roundtrips_and_playback_waits_for_key"]
        self.assertIn("--release", sstv)
        self.assertNotIn("--ignored", sstv)
        nnr = commands["nnr_models_follow_quality_and_voice_cw_mode"]
        self.assertIn("--ignored", nnr)
        self.assertIn("--test-threads=1", nnr)
        stub = next(job for job in m.jobs() if job["name"] == "bridge-stub-suite")
        self.assertNotIn("--features", m.command_templates(stub)[0])
        self.assertEqual(stub["dependencies"], ["prepare-bridge-inputs"])

    def test_ignored_inventory_requires_execution_for_each_identified_case(self):
        text = ("Running unittests src/main.rs (/tmp/saturn-bridge)\n"
                "module::selected: test\nmodule::not_selected: test\n"
                "Running tests/replay_e2e.rs (/tmp/replay)\nreplay_case: test\n")
        rows = m.ignored_inventory(text, "bridge")
        records = {
            "bridge-native-suite": {"test_summary": {"ignored": 3}},
            "bridge-ignored-inventory": {"status": "recorded", "ignored_tests": rows},
            "chosen": {"name": "chosen", "action": "native-selected", "test": "selected", "status": "passed", "test_summary": {"passed": 1, "ignored": 0}},
            "replay": {"name": "replay", "action": "replay", "test": "replay_e2e", "status": "passed", "test_summary": {"passed": 1, "ignored": 0}},
        }
        result = m.ignored_coverage(records)
        self.assertFalse(result["complete"])
        self.assertEqual([r["name"] for r in result["unresolved"]], ["module::not_selected"])
        records["remaining"] = {"name": "remaining", "action": "native-selected", "test": "not_selected", "status": "passed", "test_summary": {"passed": 1, "ignored": 0}}
        self.assertTrue(m.ignored_coverage(records)["complete"])
        records["remaining"]["test_summary"]["passed"] = 0
        self.assertFalse(m.ignored_coverage(records)["complete"])

    def test_nested_session_cleanup_survives_graceful_and_killed_wrappers(self):
        wrapper = r'''import importlib.util,signal,subprocess,sys,threading,time
from pathlib import Path
sys.dont_write_bytecode=True
spec=importlib.util.spec_from_file_location("q",sys.argv[1]);q=importlib.util.module_from_spec(spec);spec.loader.exec_module(q)
child=subprocess.Popen([sys.executable,"-c","import signal,time;signal.signal(signal.SIGTERM,signal.SIG_IGN);time.sleep(60)"],start_new_session=True)
child.qualification_cleanup_lock=threading.Lock();child.qualification_cleanup=None
Path(sys.argv[2]).write_text(str(child.pid))
def stop(number,frame):
 time.sleep(.2);q.cleanup_process_group(child,"nested-stop");raise SystemExit(128+number)
signal.signal(signal.SIGTERM,stop if sys.argv[3]=="graceful" else signal.SIG_IGN)
time.sleep(60)
'''
        for mode in ("graceful", "ignored"):
            with self.subTest(mode=mode), tempfile.TemporaryDirectory() as temporary:
                root = Path(temporary)
                runner = m.Matrix.__new__(m.Matrix)
                runner.out = root; runner.profile = {}; runner.environment = m.clean_env()
                runner.qual = m.load(ARGS.source / "qualification/run_offline.py", "nested_cleanup")
                runner.active = None; runner.interrupted = None; runner.cleaning = False; runner.launching = False
                for name in ("logs", "jobs"): (root / name).mkdir()
                script = root / "wrapper.py"; script.write_text(wrapper)
                record = {"name": "nested", "status": "running"}
                with self.assertRaises(subprocess.TimeoutExpired):
                    runner.command(record, [sys.executable, script, ARGS.source / "qualification/run_offline.py", root / "child.pid", mode], root, timeout=.5)
                child = int((root / "child.pid").read_text())
                current = m.process_table().get(child)
                self.assertTrue(current is None or current["state"] == "Z", current)
                self.assertTrue(record["commands"][0]["cleanup"]["complete"])
                self.assertEqual(record["commands"][0]["state"], "failed")

    def test_changed_output_cannot_pass_reproducibility_using_stale_receipts(self):
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary); runner = m.Matrix.__new__(m.Matrix)
            runner.out = root; runner.profile = {}; runner.results = {}
            for name in ("first", "second"):
                folder = root / name; folder.mkdir()
                (folder / "saturn-go").write_bytes(b"recorded artifact bytes")
                runner.results[name] = {"artifacts": [runner.artifact(folder / "saturn-go")]}
            (root / "second/saturn-go").write_bytes(b"changed after receipt")
            job = {"name": "compare", "action": "compare", "component": "manager", "dependencies": ["first", "second"]}
            with self.assertRaisesRegex(ValueError, "changed after"):
                runner.action(job, {"name": "compare"})

    def test_browser_reproducibility_binds_relative_output_names(self):
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary); runner = m.Matrix.__new__(m.Matrix)
            runner.out = root; runner.profile = {}; runner.results = {}
            for build, name in (("first", "a.js"), ("second", "b.js")):
                folder = root / build / "dist"; folder.mkdir(parents=True)
                file = folder / name; file.write_bytes(b"same bytes under different output names")
                runner.results[build] = {"artifacts": [runner.artifact(file)]}
            job = {"name": "compare", "action": "compare", "component": "browser", "dependencies": ["first", "second"]}
            with self.assertRaisesRegex(ValueError, "different output filenames"):
                runner.action(job, {"name": "compare"})

    def test_native_test_resolution_refuses_missing_or_ambiguous_targets(self):
        matrix = m.Matrix.__new__(m.Matrix)
        matrix.results = {"bridge-ignored-inventory": {"ignored_tests": [
            {"component": "bridge", "target": "lib", "name": "libmodule::selected"},
            {"component": "bridge", "target": "bin:saturn-bridge", "name": "binmodule::selected"}]}}
        self.assertEqual(matrix.native_test_identity("selected")["name"], "binmodule::selected")
        with self.assertRaises(ValueError): matrix.native_test_identity("absent")
        matrix.results["bridge-ignored-inventory"]["ignored_tests"].append(
            {"component": "bridge", "target": "bin:saturn-bridge", "name": "other::selected"})
        with self.assertRaises(ValueError): matrix.native_test_identity("selected")

    def test_full_graph_orders_browser_inputs_and_catalogues_all_source_ignored_cases(self):
        graph = m.jobs(); positions = {j["name"]: i for i, j in enumerate(graph)}
        self.assertEqual(len(positions), len(graph))
        for job in graph:
            self.assertTrue(all(positions[d] < positions[job["name"]] for d in job["dependencies"]))
        self.assertEqual(len(m.NATIVE_CASES), 79)
        # Conditional #[ignore] cannot be inferred from a text search. The
        # recorded Cargo inventory is reconciled by ignored_coverage().
        self.assertEqual(len({case["test"] for case in m.NATIVE_CASES}), 79)
        for job in graph:
            if job.get("kind") in {"chromium", "display", "browser-speech", "browser-ui"}:
                self.assertIn("stage-native-browser", job["dependencies"])

    def test_zero_tests_and_failed_summaries_cannot_pass(self):
        for text in ("", "test result: ok. 0 passed; 0 failed; 14 ignored;",
                     "test result: FAILED. 10 passed; 1 failed; 0 ignored;"):
            with self.subTest(text=text), self.assertRaises(ValueError):
                m.rust_summary(text)
        value = m.rust_summary("test result: ok. 873 passed; 0 failed; 82 ignored;\n"
                               "test result: ok. 0 passed; 0 failed; 0 ignored;")
        self.assertEqual(value, {"passed": 873, "failed": 0, "ignored": 82})

    def test_input_snapshot_refuses_symlink_and_wrong_fingerprint(self):
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary); source = root / "source"; source.mkdir()
            (source / "data").write_text("recorded source")
            (source / "link").symlink_to(source / "data")
            with self.assertRaises(ValueError): m.directory_inventory(source)
            (source / "link").unlink()
            with self.assertRaises(ValueError): m.snapshot_directory(source, root / "out", "0" * 64)
            self.assertFalse((root / "out").exists())
            fingerprint = m.directory_inventory(source)["sha256"]
            m.snapshot_directory(source, root / "out", fingerprint)
            self.assertEqual(m.directory_inventory(root / "out")["sha256"], fingerprint)

    def test_successful_leader_with_resident_descendant_is_not_accepted(self):
        with tempfile.TemporaryDirectory() as temporary:
            runner = m.Matrix.__new__(m.Matrix)
            runner.out = Path(temporary)
            for name in ("logs", "jobs"): (runner.out / name).mkdir()
            runner.profile = {"command_timeout_seconds": 5}
            runner.environment = m.clean_env()
            runner.qual = m.load(ARGS.source / "qualification/run_offline.py", "process_cleanup_regression")
            runner.active = None; runner.interrupted = None
            runner.cleaning = False; runner.launching = False
            record = {"name": "resident-child", "status": "running"}
            code = "import subprocess,sys; subprocess.Popen([sys.executable,'-c','import time; time.sleep(60)'])"
            with self.assertRaises(RuntimeError):
                runner.command(record, [sys.executable, "-c", code], runner.out)
            command = record["commands"][0]
            self.assertEqual(command["exit_code"], 0)
            self.assertEqual(command["state"], "failed")
            self.assertTrue(command["cleanup"]["complete"])
            self.assertTrue(command["cleanup"]["initial_members"])
            persisted = json.loads((runner.out / "jobs/resident-child.json").read_text())
            self.assertEqual(persisted["commands"][0]["log_sha256"], m.sha(runner.out / command["log"]))

    def test_real_candidate_plan_is_read_only_and_preserves_missing_inputs(self):
        with tempfile.TemporaryDirectory() as temporary:
            output = Path(temporary) / "new-output"
            result = subprocess.run([sys.executable, str(HERE / "build_exact_candidate.py"),
                                     "--source", str(ARGS.source), "--package", str(ARGS.package),
                                     "--profile", str(HERE / "build-profile.example.json"),
                                     "--expected-commit", SOURCE_COMMIT,
                                     "--output", str(output)], capture_output=True, text=True)
            self.assertEqual(result.returncode, 2, result.stderr)
            plan = json.loads(result.stdout)
            self.assertFalse(plan["executed"])
            self.assertEqual(plan["source"]["commit"], SOURCE_COMMIT)
            self.assertTrue(plan["requirements"]["rust"])
            self.assertTrue(plan["requirements"]["kernel"])
            self.assertFalse(output.exists())
            self.assertTrue(all(j["command_templates"] for j in plan["jobs"]))
            self.assertEqual(m.git(ARGS.source, "status", "--porcelain"), "")

    def test_manager_suite_selects_manager_source_before_any_process_runs(self):
        with tempfile.TemporaryDirectory() as temporary:
            profile = json.loads((HERE / "build-profile.example.json").read_text())
            matrix = m.Matrix(ARGS.source, ARGS.package, profile, Path(temporary), SOURCE_COMMIT)
            matrix.clone = lambda _: ARGS.source
            seen = []
            class InspectedWithoutExecution(Exception): pass
            def observe(record, argv, cwd, env=None, timeout=None):
                seen.append((argv, cwd, env))
                raise InspectedWithoutExecution()
            matrix.command = observe
            job = next(j for j in m.jobs() if j["name"] == "manager-suite")
            with self.assertRaises(InspectedWithoutExecution): matrix.action(job, {"name": job["name"]})
            self.assertEqual(seen[0][1], ARGS.source / "update_manager/rust-server")
            self.assertNotIn("managed-puresignal", seen[0][0])
            self.assertTrue(seen[0][2]["CARGO_HOME"].endswith("manager-cargo-home"))


if __name__ == "__main__":
    unittest.main(argv=[sys.argv[0]], verbosity=2)
