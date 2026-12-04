"""Controls for the offline C2H capture checker, with independent fixture bytes."""

import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

TOOL = Path(__file__).resolve().parents[1] / "sw_tools" / "IQdmatest" / "verify-c2h.py"

# Trial 0x80, transfers 0 and 1. Each has two full words and one tail byte.
FIRST = bytes.fromhex("8000000000000000 0000000000000000 8000000000000000 8100000000000000 82")
SECOND = bytes.fromhex("8000000000000000 0100000000000000 8100000000000000 8200000000000000 83")


class PayloadChecker(unittest.TestCase):
    def check_capture(self, data, trial="0x80"):
        with tempfile.TemporaryDirectory() as temp:
            path = Path(temp) / "capture.bin"
            path.write_bytes(data)
            return subprocess.run(
                [sys.executable, str(TOOL), str(path), "--trial", trial,
                 "--block-bytes", "33", "--blocks", "2"],
                text=True, capture_output=True, check=False,
            )

    def test_pass(self):
        result = self.check_capture(FIRST + SECOND)
        self.assertEqual(result.returncode, 0, result.stderr)

    def test_incorrect_capture_is_rejected(self):
        for description, capture, trial, diagnostic in (
            ("short", FIRST + SECOND[:-1], "0x80", "expected 33 bytes"),
            ("duplicate", FIRST + FIRST, "0x80", "transfer 1, byte 8"),
            ("stale", FIRST + SECOND, "0x81", "transfer 0, byte 0"),
            ("damaged tail", FIRST + SECOND[:-1] + b"\x00", "0x80", "transfer 1, byte 32"),
            ("extra", FIRST + SECOND + FIRST, "0x80", "extra capture data"),
            ("reordered", SECOND + FIRST, "0x80", "transfer 0, byte 8"),
        ):
            with self.subTest(description=description):
                result = self.check_capture(capture, trial)
                self.assertEqual(result.returncode, 1)
                self.assertIn(diagnostic, result.stderr)


if __name__ == "__main__":
    unittest.main()
