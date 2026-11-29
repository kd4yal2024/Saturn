# Reproduce the offline audio comparison

Check out instrumented reference `e1faa05d9720882ce92d7540a7856b6e531057e5` and combined candidate `91de4e0ef1fd9ac9a09462ee4e6bf85635b14831`. Reference `44df99a985df4d828df761c2173183e339e5d29b` supplies the original audio behavior. The reference fixture adds the same observation and injection hooks as the candidate. Bind fixtures to loopback and use the regular-file Direct adapter.

## Build

Use the reviewed native environment and Cortex-A72 cross sysroot documented in [the continuity build script](../../saturn-continuity-01/verify-offline.sh). Reuse its pinned WDSP 2.11 environment and the reviewed native observer for x86 test linking. Set `SATURN_BUILD_COMMIT`, `SATURN_BUILD_DIRTY=false` and `SATURN_BRIDGE_SOURCE_PIN` from each checkout. Use native archive SHA-256 `447c032a79b44d5bc5ea92576a9dc3cf11fd7aaaca493f30468a348e074384e0` for x86-64 and `2b144f675b9fb6671b147a09c6a410a351090e685711043cf801810e5e922b3f` for ARM64.

From each checkout's Bridge crate, build the native test binary and record its executable path from the Cargo compiler-artifact record.

    cargo test --locked --offline --features managed-puresignal \
      --target x86_64-unknown-linux-gnu --bin saturn-bridge --no-run --message-format=json

Build release executables separately with `cargo build --release --locked --offline --features managed-puresignal --target TARGET`. Use `--native-build-info` for the x86 executable and inspect both ELF files and the cross sysroot. The ARM64 binary uses Cortex-A72 code generation and the pinned Debian ARM64 native archive.

## Matched audio measurements

Run from the candidate checkout. Use the same workstation FFTW wisdom for both arms. Each run creates a new evidence directory and refuses an existing output directory.

    taskset -c 0-3 python3 FPGA/lab/scripts/saturn-audio-native-ab.py \
      --reference REF_TEST --candidate CANDIDATE_TEST \
      --wisdom HOST_FFTW_WISDOM --out OUT --pairs 10 --workload controls

Measured native socket arrivals are replayed using the shipped Worklet on a deterministic virtual render clock. The audio tags count output gaps after first audible output at a 120 ms cap. Conditional `normal` and `underproduction` modes exercise a steady workload and the separate injected 16 ms-per-exchange hold. The `underproduction` run is a negative control, with the same impairment for both arms. The report includes arm order, executable digests, per-run results and a paired bootstrap estimate. The procfs thread samples are workstation scheduling evidence.

For actual Chromium decode and render, use the browser fixture reference `506a65d4e198bf3a8a86600ea31ae3d3a6f6fbcd` and combined candidate `91de4e0ef1fd9ac9a09462ee4e6bf85635b14831`. The earlier passband-only comparison used `7d07c8849294ead9b35afc8bc1492191a602f884`. Capture both arms from identical loopback and regular-file workloads.

    SATURN_BRIDGE_FFTW_WISDOM_PATH=HOST_FFTW_WISDOM \
      SATURN_RX_AUDIO_TRACE_DIR=EXISTING_TRACE_DIR \
      SATURN_FIXTURE_AUDIO_WORKLOAD=controls SATURN_FIXTURE_OPUS_CAPTURE=1 \
      TEST_BIN --exact shared_backend::runtime_tests::actual_run_inner_continuity_stalls_and_exact_replay_both_backends \
      --ignored --nocapture > ARM.log 2>&1
    node FPGA/lab/scripts/saturn-audio-chromium-replay.mjs \
      update_manager/templates/saturn-remote-next.html REFERENCE.log CANDIDATE.log

The Chromium relay serves only localhost. It uses recorded Opus payloads and the packets' observed cadence, measures host clock offset uncertainty, and reports source shortfall and intentional Worklet rebuffer silence separately from initial priming. It measures digital render on the replay host.

## Companion workloads

- Run the native continuity fixture with the workload variable absent to inject independent 1.27 s DSP and writer holds and verify bit-exact replay. Use `SATURN_FIXTURE_AUDIO_WORKLOAD=mixed` on the combined candidate for concurrent replay, a 16,384-bin viewer, raw IQ and live controls.
- Run `actual_run_inner_wan_spectrum_receive_both_backends` with `SATURN_FIXTURE_NNR_STRESS=NNR` and `NNR_PREMIUM` independently. Two listeners must acknowledge full-resolution 100 ms spectrum rows. Use the existing WDSP dialog and 48 kHz audio contracts.
- For replay cost, build `ab4052de` and `91de4e0e` and run both with `--exact rx_continuity::tests::recent_iq_window_from_full_history --ignored --nocapture` in alternating order. A trial performs 200 exact reads of 16,384 IQ pairs near the end of a full five-second ring.
- Run the full native Cargo suite, then the applicable ignored lifecycle and legacy Direct RX-state tests listed in the continuity verification script. Run the legacy P2 loopback probe against the actual release binary, `make -C sw_projects/P2_app test` and the isolated owner-guard fixture.

The archives contain the raw trace, scheduling and Worklet results. For each host event, the duration's scope depends on the stage. IQ publication duration starts at the first contributing observation. The DSP read age includes publication and scheduling. Native exchange duration includes WDSP wait. Audio write completion age includes the application queue. Arrival traces in the fixture share a single process clock. Reports for a different machine need a fresh offset estimate with uncertainty.
