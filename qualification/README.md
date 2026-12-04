# Reproducing the integrated Saturn candidate

This directory provides an executable handoff for the recovered and hardened
source tree. The Git commit, tree, file inventory and Bridge source pin identify
the candidate actually exercised. Historical release archives keep their original
identities; their binaries and results do not become results for this candidate.

## Run the isolated software checks

Use a clean checkout of the supplied Git bundle and an ordinary user account:

```sh
git clone --branch production-candidate saturn-candidate.bundle saturn
cd saturn
python3 qualification/run_offline.py --list
python3 qualification/run_offline.py --output ../offline-evidence --jobs 3
```

The output directory must be new and outside the checkout. The runner makes a
separate checkout of the exact committed source, removes inherited Saturn
environment overrides, and runs command fixtures and native utility builds.
It records individual commands, tool versions, deadlines, log hashes and the
complete tracked-source inventory. A failed, skipped, unavailable or interrupted
check remains distinguishable from a completed pass. Partial selections made
with `--only` are identified as partial plans.

These jobs exercise code and isolated installer/recovery fixtures. They do not
install a driver, run system services on an appliance, change radio settings or
authorize a release. A successful fixture suite is not a target-kernel build or
a physical DMA, listening, endurance or target-image result.

## Prepare the recorded Bridge dependencies

The candidate package includes `inputs/` containing the original hash-pinned
Bridge vendor archive, adapted WDSP C source and both WDSP static archives:

```sh
python3 qualification/prepare_bridge_inputs.py \
  --inputs ../inputs --output ../bridge-inputs
```

The same command accepts the extracted `SATURN-RELEASE-01-rc.1-internal`
directory as its input. It performs no downloads and executes no input file.
It snapshots the exact opened bytes into a private output tree, verifies all
48 locked registry packages and every listed vendored source checksum, and
checks the native header contract. Both architecture directories contain the
headers, pinned `calcc.c` layout source and `libwdsp.a` required by the managed
PureSignal build. The complete adapted C source remains in `wdsp-source/`.

`inputs.json` identifies the input hashes, source dependency contracts, preparer,
available Git identity and every prepared file. The native static archives retain
their historical build identities; preparation does not rebuild them.

An actual Bridge build additionally requires the repository-pinned Rust compiler,
the appropriate target compiler/linker, FFTW and other native dependencies named
by the build scripts. Manager and browser dependency caches are separate from
the 48-crate Bridge vendor archive. No fixture compiler is a substitute for these
tools. Build and test execution must retain its own source and input identities.

The build entrypoint validates those inputs and prints the exact build plan:

```sh
python3 qualification/build_bridge_offline.py \
  --source-root . --prepared-inputs ../bridge-inputs \
  --toolchain-bin /opt/rust-1.98.1/bin \
  --target x86_64-unknown-linux-gnu --output ../bridge-x86-build
```

Use the actual installed compiler directory. Add `--build` to execute the plan
when its prerequisites are present. ARM cross builds additionally take
`--target aarch64-unknown-linux-gnu`, `--sysroot` and `--linker`. The entrypoint
uses a fresh output directory, explicit offline dependencies and stable source,
native-input and output path remapping. It records running and final build state,
manages only its own compiler process group, and never executes the resulting
Bridge. A build plan that reports an absent compiler has not compiled anything.

The DMA design and exact fault behavior are described in
`README.fault-ownership.md`. The private-page design caps each request at 4 MiB,
serializes allocation per engine and keeps uncertain DMA storage out of the
application's allocation. Sanitized host checks can be repeated separately:

```sh
python3 tests/run-xdma-production-offline.py \
  --sanitize --output-dir ../xdma-sanitized-evidence
```

## Incident evidence and deployment behavior

The RX capture procedure and timestamp meanings are in
`update_manager/docs/rx-audio-capture.md`. Capture is opt-in. A browser incident
can seal only the host trace matching its frozen packet history and current
connection, codec, Worklet and owner generations. Analysis is provided by
`FPGA/lab/scripts/saturn-audio-analyze-capture.py`.

The uninstaller preserves authentication by default, verifies service exit and
remaining cgroup workers before removing files, and preserves recovery state on
failure. Its isolated fixture root cannot be used as a privileged host override.
Release activation and queued updates bind their complete validated policy to
the operation performed under the maintenance locks.

`SOURCE-ORIGINS.json` describes the immutable source import. Subsequent Git
commits describe the hardening changes. Do not rewrite the original import
hashes to make them describe modified files. The packaged test evidence and
peer-review reproductions describe their actual scope; they do not provide an
independent maintainer or redistribution approval.
# Exact build and test matrix

Use Python 3.11 or later to run `qualification/build_exact_candidate.py`. Pass
the full reviewed Git commit with `--expected-commit`, a verified dependency
`--package`, a populated `--profile`, and a new `--output` directory.
The default prints the plan and any missing inputs. Add `--execute` to run it.
The example profile records the supported input fields. For split kernel
headers and Kbuild files, set `kernel.input_root` to their common directory,
list manifest paths relative to it, and set `kernel.compiler` to the reviewed
compiler executable when it differs from the cross-prefix default.

The matrix reconciles Cargo's target-specific opt-in inventory against
executed cases. It retains the exact commands, logs, source identities, and
artifact hashes. Each command uses an isolated short temporary path for browser
profiles. Browser measurement evidence is retained with the other artifacts.
These software results are one input to the physical and image acceptance gates.
