#!/usr/bin/env python3
"""Regression checks for the offline input handoff, without build toolchains."""
import hashlib
import importlib.util
import io
import json
import os
from pathlib import Path
import tarfile
import tempfile
import tomllib
import unittest


ROOT = Path(__file__).resolve().parents[1]
SPEC = importlib.util.spec_from_file_location(
    "saturn_preparation", ROOT / "qualification/prepare_bridge_inputs.py")
P = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(P)


class InputPreparationTests(unittest.TestCase):
    def setUp(self):
        self.temporary = tempfile.TemporaryDirectory(prefix="saturn-input-regression-")
        self.root = Path(self.temporary.name)
        self.addCleanup(self.temporary.cleanup)

    def test_cargo_configuration_preserves_non_bmp_and_quoted_paths(self):
        vendor = self.root / 'radio-\U0001f4fb "quoted"' / "vendor"
        config = tomllib.loads(P.cargo_configuration(vendor))
        self.assertIs(config["net"]["offline"], True)
        self.assertEqual(config["source"]["vendored-sources"]["directory"], str(vendor))

    def test_snapshot_keeps_verified_bytes_when_caller_replaces_input(self):
        source = self.root / "input"
        target = self.root / "private/snapshot"
        original = b"recorded archive bytes"
        source.write_bytes(original)
        P.snapshot_input(source, target, hashlib.sha256(original).hexdigest(), len(original))
        source.unlink()
        source.write_bytes(b"replacement input")
        self.assertEqual(target.read_bytes(), original)
        self.assertEqual(target.stat().st_mode & 0o777, 0o444)

    def test_snapshot_refuses_wrong_hash_and_wrong_length(self):
        source = self.root / "input"
        source.write_bytes(b"abcd")
        with self.assertRaisesRegex(ValueError, "checksum mismatch"):
            P.snapshot_input(source, self.root / "wrong-hash", "0" * 64, 4)
        with self.assertRaisesRegex(ValueError, "regular file of 3 bytes"):
            P.snapshot_input(source, self.root / "wrong-length", "0" * 64, 3)

    def test_snapshot_refuses_symlink_and_fifo_without_waiting(self):
        source = self.root / "input"
        source.write_bytes(b"abcd")
        link = self.root / "link"
        link.symlink_to(source)
        with self.assertRaises(OSError):
            P.snapshot_input(link, self.root / "link-output", "0" * 64, 4)
        fifo = self.root / "fifo"
        os.mkfifo(fifo)
        with self.assertRaisesRegex(ValueError, "regular file"):
            P.snapshot_input(fifo, self.root / "fifo-output", "0" * 64, 0)

    def archive(self, entries):
        path = self.root / "archive.tar.gz"
        with tarfile.open(path, "w:gz") as archive:
            for name, data, kind in entries:
                item = tarfile.TarInfo(name)
                item.type = kind
                item.size = len(data) if kind == tarfile.REGTYPE else 0
                if kind in (tarfile.SYMTYPE, tarfile.LNKTYPE):
                    item.linkname = "../../outside"
                archive.addfile(item, io.BytesIO(data) if item.isfile() else None)
        return path

    def test_archive_admits_regular_nested_files(self):
        archive = self.archive([("a/b", b"data", tarfile.REGTYPE)])
        P.unpack(archive, self.root / "out", 4)
        self.assertEqual((self.root / "out/a/b").read_bytes(), b"data")

    def test_archive_refuses_traversal_links_and_duplicates_before_extraction(self):
        cases = [
            [("../outside", b"bad", tarfile.REGTYPE)],
            [("/outside", b"bad", tarfile.REGTYPE)],
            [("link", b"", tarfile.SYMTYPE)],
            [("link", b"", tarfile.LNKTYPE)],
            [("same", b"a", tarfile.REGTYPE), ("same", b"b", tarfile.REGTYPE)],
        ]
        for index, entries in enumerate(cases):
            with self.subTest(index=index):
                destination = self.root / f"out-{index}"
                with self.assertRaises(ValueError):
                    P.unpack(self.archive(entries), destination, 100)
                self.assertFalse(destination.exists())

    def test_archive_size_bound_is_checked_before_extraction(self):
        archive = self.archive([("large", b"12345", tarfile.REGTYPE)])
        with self.assertRaisesRegex(ValueError, "bounded expected size"):
            P.unpack(archive, self.root / "out", 4)
        self.assertFalse((self.root / "out").exists())

    def test_missing_registry_checksum_cannot_match_missing_vendor_package(self):
        vendor = self.root / "vendor"
        vendor.mkdir()
        lock = self.root / "Cargo.lock"
        lock.write_text('[[package]]\nname="absent"\nversion="1.0.0"\nsource="registry+https://example.invalid/index"\n')
        with self.assertRaisesRegex(ValueError, "missing or mismatched"):
            P.vendor_check(vendor, lock)

    def test_vendor_file_hash_and_locked_package_hash_are_both_required(self):
        vendor = self.root / "vendor"
        package = vendor / "example"
        package.mkdir(parents=True)
        manifest = b'[package]\nname="example"\nversion="1.0.0"\n'
        (package / "Cargo.toml").write_bytes(manifest)
        checksum = "a" * 64
        (package / ".cargo-checksum.json").write_text(json.dumps({
            "package": checksum, "files": {"Cargo.toml": hashlib.sha256(manifest).hexdigest()}}))
        lock = self.root / "Cargo.lock"
        lock.write_text('[[package]]\nname="example"\nversion="1.0.0"\nsource="registry+https://example.invalid/index"\nchecksum="' + checksum + '"\n')
        self.assertEqual(len(P.vendor_check(vendor, lock)), 1)
        (package / "Cargo.toml").write_bytes(manifest + b"# modified\n")
        with self.assertRaisesRegex(ValueError, "vendored file checksum mismatch"):
            P.vendor_check(vendor, lock)


if __name__ == "__main__":
    unittest.main()
