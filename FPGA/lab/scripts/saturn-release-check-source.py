#!/usr/bin/env python3
"""Check a packaged Saturn source closure against the native build source pin."""

import argparse
import hashlib
import re
import tarfile
from pathlib import Path, PurePosixPath


PREFIXES = ("update_manager/saturn-bridge/", "update_manager/remote-web/")
FILES = {
    "update_manager/templates/saturn-remote-next.html",
    "update_manager/docs/puresignal/native-abi.h",
}


def verify_source(archive: Path, expected: str) -> int:
    records: dict[str, str] = {}
    seen = set()
    with tarfile.open(archive, "r|gz") as source:
        for member in source:
            path = PurePosixPath(member.name)
            if not path.parts or path.parts[0] != "saturn" or ".." in path.parts:
                raise ValueError(f"Unexpected source archive path {member.name}")
            if path in seen or not (member.isdir() or member.isfile()):
                raise ValueError(f"Duplicate entry or unsupported type at {member.name}")
            seen.add(path)
            if member.isdir():
                continue
            name = path.relative_to("saturn").as_posix()
            if name in FILES or name.startswith(PREFIXES):
                with source.extractfile(member) as payload:
                    records[name] = hashlib.file_digest(payload, "sha256").hexdigest()

    missing = sorted(FILES - records.keys())
    if missing:
        raise ValueError(f"Missing source-pin input {', '.join(missing)}")
    joined = "".join(f"{records[name]}  {name}\n" for name in sorted(records, key=str.encode))
    actual = hashlib.sha256(joined.encode()).hexdigest()
    if actual != expected:
        raise ValueError(f"Expected source pin {expected}, computed {actual}")
    return len(records)


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("archive", type=Path)
    parser.add_argument("expected", help="source pin from independently verified native metadata")
    args = parser.parse_args()
    if re.fullmatch(r"[a-f0-9]{64}", args.expected) is None:
        parser.error("The source pin must contain 64 lowercase hexadecimal characters")
    try:
        count = verify_source(args.archive, args.expected)
    except (OSError, ValueError, tarfile.TarError) as error:
        parser.exit(1, f"Source archive verification refused: {error}\n")
    print(f"Verified source pin {args.expected} for {count} files")


if __name__ == "__main__":
    main()
