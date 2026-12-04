"""Verify raw, consecutive C2H transfers from a deterministic FPGA source.

Each transfer starts with its little-endian uint64 trial ID and zero-based
transfer number. The first payload word is trial_id XOR transfer_number.
Successive little-endian uint64 words increment by one, modulo 2**64.
A partial final word contributes only its low bytes. Use a new nonzero
trial ID for each independent capture.
"""

import argparse
import struct
import sys

WORD_MASK = (1 << 64) - 1
HEADER = struct.Struct("<QQ")
WORD = struct.Struct("<Q")


def expected_block(trial, number, size):
    data = bytearray(HEADER.pack(trial, number))
    seed = trial ^ number
    for index in range((size - HEADER.size + WORD.size - 1) // WORD.size):
        data.extend(WORD.pack((seed + index) & WORD_MASK))
    return data[:size]


def verify(stream, trial, block_bytes, blocks):
    for number in range(blocks):
        actual = stream.read(block_bytes)
        if len(actual) != block_bytes:
            raise ValueError(f"transfer {number}: expected {block_bytes} bytes, got {len(actual)}")
        expected = expected_block(trial, number, block_bytes)
        if actual != expected:
            offset = next(i for i, (a, b) in enumerate(zip(actual, expected)) if a != b)
            raise ValueError(
                f"transfer {number}, byte {offset}: expected 0x{expected[offset]:02x}, "
                f"got 0x{actual[offset]:02x}"
            )
    if stream.read(1):
        raise ValueError(f"extra capture data after {blocks} transfers")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("capture", help="raw bytes saved from successful, exact-length reads")
    parser.add_argument("--trial", required=True, type=lambda value: int(value, 0))
    parser.add_argument("--block-bytes", required=True, type=int)
    parser.add_argument("--blocks", required=True, type=int)
    args = parser.parse_args()
    if not 0 < args.trial <= WORD_MASK:
        parser.error("--trial must be a nonzero uint64")
    if not 17 <= args.block_bytes <= 4 * 1024 * 1024:
        parser.error("--block-bytes must be between 17 and 4194304 bytes")
    if not 0 < args.blocks <= WORD_MASK:
        parser.error("--blocks must be a positive uint64")
    try:
        with open(args.capture, "rb") as stream:
            verify(stream, args.trial, args.block_bytes, args.blocks)
    except (OSError, ValueError) as error:
        print(error, file=sys.stderr)
        return 1
    print(f"Verified {args.blocks} transfers of {args.block_bytes} bytes for trial 0x{args.trial:016x}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
