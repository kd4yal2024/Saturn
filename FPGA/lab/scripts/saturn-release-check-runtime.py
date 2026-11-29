#!/usr/bin/env python3
"""Check the qualified Bridge loading prerequisites without opening radio devices."""

import argparse
import ctypes
import hashlib
import os
from pathlib import Path
import platform
import re
import struct


def check_runtime(binary: Path, expected_sha: str) -> None:
    if platform.system() != "Linux" or platform.machine() != "aarch64":
        raise ValueError("the CM4 release requires 64-bit AArch64 Linux")
    glibc = os.confstr("CS_GNU_LIBC_VERSION") or ""
    version = re.fullmatch(r"glibc (\d+)\.(\d+)(?:\.\d+)?", glibc)
    if version is None or tuple(map(int, version.groups())) < (2, 39):
        raise ValueError(f"glibc 2.39 or newer is required (found {glibc or 'an unknown libc'})")
    if not Path("/lib/ld-linux-aarch64.so.1").is_file():
        raise ValueError("the AArch64 dynamic loader is missing")

    with binary.open("rb") as executable:
        elf = executable.read(20)
        if len(elf) != 20 or elf[:6] != b"\x7fELF\x02\x01" or struct.unpack_from("<H", elf, 18)[0] != 183:
            raise ValueError("the packaged Bridge must be a little-endian AArch64 ELF")
        executable.seek(0)
        if hashlib.file_digest(executable, "sha256").hexdigest() != expected_sha.lower():
            raise ValueError("the Bridge SHA-256 differs from the verified release manifest")

    for library in ("libfftw3.so.3", "libgcc_s.so.1"):
        try:
            ctypes.CDLL(library)
        except OSError as error:
            raise ValueError(f"install the compatible distribution package for {library}") from error


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path)
    parser.add_argument("sha256", help="value from the verified release manifest")
    args = parser.parse_args()
    if re.fullmatch(r"[a-fA-F0-9]{64}", args.sha256) is None:
        parser.error("sha256 must have 64 hexadecimal characters")
    try:
        check_runtime(args.binary, args.sha256)
    except (ValueError, OSError) as error:
        parser.exit(1, f"Bridge runtime preflight refused: {error}\n")
    print("Bridge loading prerequisites match the CM4 release profile")


if __name__ == "__main__":
    main()
