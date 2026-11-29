#!/usr/bin/env python3
"""Save a single-epoch IQ fixture from the existing private replay socket."""

import argparse
import hashlib
import json
from pathlib import Path
import socket
import time


def request(path, text, receive):
    with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as conn:
        conn.settimeout(3)
        conn.connect(str(path))
        conn.sendall((text + "\n").encode("ascii"))
        with conn.makefile("rb") as stream:
            return receive(stream)


def read_range(path, first, end):
    def receive(stream):
        headers = []
        data = bytearray()
        position = first
        stream_key = None
        while True:
            words = stream.readline(256).decode("ascii").split()
            if words == ["DONE", str(first), str(end)]:
                if position != end:
                    raise ValueError("replay footer does not match delivered sample count")
                return (headers, data)
            if len(words) != 17 or words[0] != "IQ":
                raise ValueError(f"unexpected replay response: {words}")
            offset, pairs = map(int, words[1:3])
            if offset != position or pairs <= 0 or position + pairs > end:
                raise ValueError("noncontiguous replay payload")
            key = words[3:10]
            if (stream_key is not None and key != stream_key) or words[15] != "none":
                raise ValueError("recording crosses a configuration epoch or source gap")
            stream_key = key
            payload = stream.read(pairs * 8)
            if len(payload) != pairs * 8:
                raise ValueError("truncated replay payload")
            headers.append(words)
            data.extend(payload)
            position += pairs

    return request(path, f"READ {first} {end}", receive)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--socket", type=Path, default=Path("/run/saturn-bridge/replay/iq.sock"))
    parser.add_argument("--pairs", type=int, default=384_000)
    parser.add_argument("--output", type=Path, required=True)
    args = parser.parse_args()
    if not 1 <= args.pairs <= 1_000_000:
        parser.error("pairs must be between 1 and 1000000")
    if args.output.exists():
        parser.error("output directory already exists")
    result = request(args.socket, "BOUNDS", lambda stream: stream.readline(96).decode("ascii").split())
    if len(result) != 3 or result[0] != "BOUNDS":
        raise ValueError("IQ history is unavailable")
    retained, end = map(int, result[1:])
    first = end - args.pairs
    if first < retained:
        raise ValueError("history cannot fulfill the requested length")
    start = time.monotonic()
    headers, samples = read_range(args.socket, first, end)
    first_time = time.monotonic() - start
    start = time.monotonic()
    repeated_headers, repeated = read_range(args.socket, first, end)
    repeat_time = time.monotonic() - start
    if headers != repeated_headers or samples != repeated:
        raise ValueError("two reads from the same interval differed")
    args.output.mkdir()
    (args.output / "recorded-iq.cf32").write_bytes(samples)
    record = {"format": "saturn-contiguous-replay-fixture-v1",
              "sample_format": "interleaved little-endian float32 I,Q",
              "interval_pairs": [first, end], "pairs": args.pairs,
              "sha256": hashlib.sha256(samples).hexdigest(),
              "read_elapsed_seconds": [first_time, repeat_time],
              "frames": headers, "duplicate_read_bit_exact": True}
    (args.output / "recorded-iq.json").write_text(json.dumps(record, indent=2) + "\n")
    print(f"pairs={args.pairs} sha256={record['sha256']} first_read_s={first_time:.4f} repeat_read_s={repeat_time:.4f}")


if __name__ == "__main__":
    main()
