# Reproduce the offline campaign

The startup ordering comparison builds two real native WDSP Bridge test binaries from d7e79d2f and 66267c88. The wake comparison builds 65105565 and 620e4919. Check out each revision in its own worktree. Use the pinned x86-64 WDSP 2.11 environment and test observer from the existing continuity package. Set SATURN_BUILD_COMMIT and SATURN_BRIDGE_SOURCE_PIN from the checkout. The build command from update_manager/saturn-bridge is:

    cargo test --locked --offline --features managed-puresignal --target x86_64-unknown-linux-gnu --bin saturn-bridge --no-run --message-format=json

Copy the executable named in the cargo compiler artifact record. Use FFTW wisdom generated for the workstation. The startup replay below starts a fresh test process per observation and alternates arm order. Start with an empty output path.

    python3 FPGA/lab/scripts/saturn-perf-startup-ab.py --before BEFORE --after AFTER \
      --wisdom HOST_WISDOM --output OUT --trials 20

Use the same runner with the wake pair and five samples for modeled 4 KiB Direct completion. Worker notifications are normalized by accepted IQ pairs. For P2 and the 1,024-pair Direct fixture, run each wake binary with:

    BEFORE --exact shared_backend::runtime_tests::actual_run_inner_continuity_stalls_and_exact_replay_both_backends --ignored --nocapture

Use AFTER in the same command. Repeat three times per arm and alternate order. Parse the continuity telemetry's worker_notification_batches, accepted_pairs, display and DSP age histograms, and publication drops. The representative raw sample and parsed results are included. Each synthetic hold injects 1,270 ms and the fixture asserts exact sample values during replay.

To repeat the 48 kHz PCM worklet comparison, apply experimental-180-220.patch with git apply --unidiff-zero to a disposable copy of the source template. The reference is the template at 67620429. Neither template requires audio devices:

    node FPGA/lab/scripts/saturn-perf-playout-ab.mjs REFERENCE_HTML EXPERIMENTAL_HTML

The manager executable hash test runs against any readable BRIDGE_BINARY:

    SATURN_PERF_EXECUTABLE=BRIDGE_BINARY cargo test --locked --offline --bin saturn-go \
      perf_executable_hash_ab -- --ignored --nocapture

Enable Standard and Premium individually in a fresh native process for each display stress run. Use the current performance branch with the test-only ACK fixture:

    SATURN_FIXTURE_NNR_STRESS=NNR cargo test --locked --offline --features managed-puresignal \
      --bin saturn-bridge actual_run_inner_wan_spectrum_receive_both_backends \
      -- --ignored --nocapture --test-threads=1

Repeat with SATURN_FIXTURE_NNR_STRESS=NNR_PREMIUM. Both readers assert the negotiated 16,384-point FFT and acknowledge delivery credit. The unacknowledged capture is retained to document why the original fixture underdrove the display.

For the ARM64 Bridge release use the reproduction environment in FPGA/lab/saturn-continuity-01/verify-offline.sh and pin the source and commit to 44df99a9. Use the reviewed ARM64 WDSP archive in the package. The manager uses the same cross-toolchain and source commit. The separately measured playback experiment and late test-only commits are independent of the ARM64 release source. Review readelf output, runtime library resolution and native build identity before use.

The four-arm collector is read-only and requires an already-running approved service. After saving the full intended workload settings in a JSON file, use:

    python3 FPGA/lab/scripts/saturn-perf-capture-arm.py D \
      --expected-exe-sha256 EXPECTED_SHA256 --workload SETTINGS.json --output ARM-D.json

The included four-second self-test used the already-running historical Bridge to validate capture, leaving the service untouched. It is not an A/B result.

The recorded CF32 file in the package is one second from the still-running guarded Bridge. The paired archive read required matching headers and payloads, a single epoch and a matching commit footer. To capture a fresh interval from an already-running, authorized owner:

    python3 FPGA/lab/scripts/saturn-perf-record-iq.py --output OUT

The command reads the existing private Unix socket. It opens no XDMA device and never keys or changes the receiver. The metadata includes the exact interval, read timings and SHA-256.

The checked-in log copies trim trailing whitespace. The original logs and individual paired-run logs remain in the local build evidence directory.
