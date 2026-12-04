#!/usr/bin/env python3
"""Run source-coupled host qualification; never opens a device or loads a module."""
import argparse
import json
import os
from pathlib import Path
import re
import subprocess
import sys
import time


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--sanitize', action='store_true')
    parser.add_argument('--output-dir', type=Path)
    args = parser.parse_args()
    tests = Path(__file__).resolve().parent
    output = args.output_dir
    if output:
        output.mkdir(parents=True, exist_ok=True)
    env = dict(os.environ)
    if args.sanitize:
        env['XDMA_TEST_CFLAGS'] = '-fsanitize=address,undefined -fno-omit-frame-pointer -g -O1 -no-pie'
        env['ASAN_OPTIONS'] = 'detect_leaks=0'
    names = ('test-xdma-hardening-offline', 'test-xdma-cdev-lifetime', 'test-xdma-fault-ownership')
    results = []
    for name in names:
        start = time.monotonic()
        result = subprocess.run([sys.executable, str(tests / (name + '.py'))],
                                env=env, text=True, stdout=subprocess.PIPE,
                                stderr=subprocess.STDOUT, timeout=55)
        match = re.search(r'Ran (\d+) tests? in', result.stdout)
        record = {'suite': name, 'exit_code': result.returncode,
                  'tests': int(match.group(1)) if match else None,
                  'seconds': round(time.monotonic() - start, 3)}
        results.append(record)
        if output:
            log = output / (name + '.log')
            log.write_text(result.stdout)
            record['log'] = str(log.resolve())
        print(json.dumps(record), flush=True)
        if result.returncode:
            print(result.stdout, file=sys.stderr)
    report = {'scope': 'source-coupled host contracts', 'sanitize': args.sanitize,
              'hardware_access': False, 'kernel_module_build': False,
              'leak_sanitizer': False, 'results': results}
    if output:
        (output / 'results.json').write_text(json.dumps(report, indent=2) + '\n')
    return int(any(record['exit_code'] for record in results))


if __name__ == '__main__':
    raise SystemExit(main())
