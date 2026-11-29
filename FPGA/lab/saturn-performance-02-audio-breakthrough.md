# SATURN-PERFORMANCE-02

## Disposition

**TRIAL_READY_WITH_HARDWARE_RESTRICTIONS** for the passband-continuity and replay candidate. The native offline passband workload exceeded the 2× threshold on managed P2 and Direct XDMA. The historical sustained G2 interruption still needs a causal capture, and no matched G2 listening result exists. **HARDWARE_RETIREMENT_UNVERIFIED** remains in effect. This work used local native, file-backed and loopback fixtures.

## Findings

The G2 capture at 18:46:49 UTC on November 29, 2026 recorded 50 browser underruns and 55,691 missing 48 kHz frames. A 3.20 s interval delivered 820 ms of Opus audio. The receipt counter showed zero sequence gaps and decoder errors. The Bridge recorded 2,643,968 DSP cursor skips, with zero acquisition drops, publication drops or display skips. Those were lifetime counters, so the skip timestamps could not be matched to individual audible gaps. [Original G2 capture analysis](saturn-performance-breakthrough.md#first-live-g2-browser-trial)

Two separate conditions were reproduced offline.

1. **Passband changes interrupted continuous audio.** With 384 kcomplex/s acquisition, 48 kHz stereo Opus and the original 120 ms cap, alternating the passband every 100 ms for 3.2 s reproduced playback gaps on both managed backends. The source remained continuous. A passband change invalidated the media epoch, stopped the native WDSP channel and cleared partial frames in Opus. The first captured P2 control changes discarded 1,472 queued frames over two Opus resets. Direct discarded 768 frames over two resets. The candidate captured zero additional Opus discards after the first passband command on either backend. Initial Direct setup discarded 832 frames in each arm. The first software-triggered disruption occurs at DSP reconfiguration, followed by the Opus discard and fewer delivered packets.
2. **Sustained processing delay starved the DSP consumer.** An explicit 16 ms delay after each native exchange during a 3.2 s window delivered about 1.04 s of audio. The first skip advanced across 33,792 already-published pairs when the backlog crossed its bound. Native exchanges themselves remained under 0.1 ms in that captured window. The injected delay preceded the skips. Post-skip native resets took about 2.3 ms. The reference and passband candidate rendered about 2.16 s of gaps in both arms of the two-pair test. The independent 1.27 s DSP and writer holds also interrupt audio and retain exact IQ for replay.

The historical browser trace does not identify the passband commands, DSP mode, immediate WDSP execution or run-queue wait during the burst. The live cause and its frequency are still open.

## Retained changes

| Iteration | Evidence | Decision |
|---|---|---|
| Defer the duplicate native restart, `bc639686` | P2 showed 10 versus 9 underruns and 661 versus 641 ms of rendered gaps in the initial matched run. Direct showed 7 versus 6 and 424 versus 417 ms. | Reverted in `bde66476`. |
| Keep audio continuous across passband-only configuration, `d739623f` | Running WDSP through passband changes and preserving partial Opus frames reduced both Worklet metrics in all ten initial matched pairs. | Retained. Replay and display still use the original stream epoch. Changes to tune, TX state, receiver layout, mode, DSP FFT size and latency mode still invalidate queued audio. |
| Limit historical replay prefix scans, `91de4e0e` | Replay copied every old 8 KiB IQ block while locating a near-tail request. The mixed fixture exposed an accounted 1,024-pair publication drop with the old scan. The candidate uses the maximum possible pairs per slot as a conservative starting bound and checks exact availability under the existing locks. | Retained after 2,000 exact 16,384-pair reads per arm. Replay payloads copy into private scratch. [Paired replay cost](results/saturn-performance-02/replay-paired10.txt) |

## Matched playout results

The reference for the audio A/B is `44df99a9` with shared diagnostic instrumentation at `e1faa05d`. Reference audio behavior is unchanged by its fixture hooks. Both arms use the same native WDSP 2.11 archive, loopback P2 or regular-file Direct input, 384 kcomplex/s, raw IQ, stereo 48 kHz Opus and the shipped Worklet. Repetitions alternate arm order. Each six-second measurement includes a 3.2 s burst of passband commands. Initial priming is measured separately.

The first ten-pair run isolated the passband change. P2 averaged 8.7 → 1.0 underruns and 631.2 → 56.1 ms of rendered gaps. The paired bootstrap 95% intervals for reduction were 88.1–88.9% and 90.7–91.4%. Direct averaged 6.5 → 0 underruns and 417.3 → 0 ms of rendered gaps. Zero in the ten Direct candidate windows is a finite observation. These figures describe the instrumented x86 fixture. [First paired result](results/saturn-performance-02/passband-controls-paired10.json)

The combined candidate repeated the comparison in ten new pairs with the replay change included.

| Managed backend | Mean underruns per 6 s | Mean rendered gaps per 6 s | Paired 95% reduction interval |
|---|---:|---:|---|
| P2 | 9.0 → 1.0 | 645.6 → 54.8 ms | 88.4–89.4% fewer underruns and 91.0–92.0% less rendered gap time |
| Direct XDMA | 6.4 → 0 | 414.9 → 0 ms | Zero in all ten candidate windows |

P2 standard deviations for rendered gaps were 20.1 ms reference and 5.2 ms candidate. Direct reference standard deviation was 61.3 ms. The virtual render uses only measured socket arrivals and the original Worklet. [Combined paired result](results/saturn-performance-02/final-controls-paired10.json)

One paired run for each candidate decoded every recorded native Opus packet in Chromium 153 and rendered it through the production AudioWorklet. With the final candidate on P2, 9 underruns and 648 ms of rendered gaps fell to 1 and 54.7 ms. Direct went from 8 and 537.3 ms to 0 and 0 ms. The cap stayed at 120 ms and all submitted packets decoded. The browser measured its offset to the replay host using nine bounded clock round trips. The narrowest interval was 1.70 ms, giving ±0.85 ms uncertainty for that sample. Native fixture arrivals were replayed relative to a fresh browser origin. Measurement ends at digital render, before acoustic output. [Chromium capture](results/saturn-performance-02/chromium-final-controls.json)

## Scheduling and coverage

The opt-in Bridge recorder retains a bounded host timeline around the first DSP skip, publication drop or excessive audio write age. It includes acquisition observation age, IQ publication and position, DSP wake and queue age, configuration, native exchange, PCM, Opus admission and encode, audio queue and WebSocket completion. A native exchange includes WDSP internal waiting. A completed write measures the Bridge socket path, which can terminate at a TLS proxy. Opus timing anchors the most recent contributing IQ block. Linux thread IDs and stream epochs travel with the host records. A separate exporter writes JSON. Hot paths use try-locks and record diagnostic contention losses.

Matched x86 windows include procfs per-thread CPU, scheduling policy, runnable wait, CPU placement and involuntary switch samples. The WSL perf wrapper lacks an event tracer for the running kernel. Exact CM4 wake-to-run timing, native semaphore wait and TLS proxy write timing at the historical event remain unmeasured. The read-only G2 follow-up from Performance 01 remains the only CM4 thread data for that incident. The mixed fixture process used 290–325 MiB peak RSS on x86 across successive backend runs. That number includes the test process and its embedded clients. CM4 memory headroom remains a trial gate. [Stage and thread summary](results/saturn-performance-02/stage-scheduling-summary.json)

In the first passband pair both DSP threads, both `Wchan0` workers and the observed Opus worker ran under ordinary time-sharing. Across the two backends and both arms, the largest sampled runnable-wait increments were 0.59 ms for `saturn-rx-dsp`, 3.18 ms for `Wchan0` and 0.94 ms for `rx-opus`. Those increments cover entire sample intervals. The profiles cannot establish the duration of any individual scheduling delay. [Raw scheduling samples](results/saturn-performance-02/host-traces.tar.gz)

The tail-replay change reduced median per-run p95 from about 1.12 ms to 0.44 ms in ten pairs. Three mixed runs passed on each backend with zero new publication drops and 120 exact 8,192-pair replay requests each. Each viewer received 27 full-size rows, including 18 in the 1.8 s after the last control-change window. Epoch churn can defer assembling a complete display row. [Mixed workload results](results/saturn-performance-02/mixed-workload.txt)

| Workload | Software verification |
|---|---|
| Normal reception | 384 kcomplex/s, full-rate IQ and audio. Both initial reference paths delivered 300 Opus packets in six seconds with zero rendered gaps. |
| Independent 1.27 s DSP and writer delays | Managed P2 and Direct retained exact IQ, recovered live delivery and preserved source and publication accounting. |
| Sustained underproduction | A native exchange hold produced the documented shortfall and cursor skips. |
| Heavy display and neural noise reduction | Native NR5 and NR6 ran independently with two listeners at 16,384 bins and 100 ms cadence. |
| Configuration changes and mixed demand | Both backends exercised live passband changes, retunes, AGC, noise reduction, Opus, full-rate IQ, 16,384-bin display, a PCM listener and concurrent bit-exact replay. The fixture records settled display cadence separately from deliberate epoch churn. |
| Compatibility | 871 native tests, 5 selected native lifecycle tests, legacy P2 48/96 kHz loopback, 3 legacy Direct RX-state tests, P2_app controller tests and 8 owner guard fixtures passed. Physical piHPSDR and physical Direct ABI testing remain open. |

## Handoff

Use the [reproduction guide](results/saturn-performance-02/REPRODUCE.md), [trial and rollback](results/saturn-performance-02/TRIAL.md) and [SHA-256 catalog](results/saturn-performance-02/SHA256SUMS). The trial package keeps both release executable identities and the ARM64 WDSP provenance. Keep the stock driver comparison independent of the audio A/B. Repeat the historical audio workload on CM4 under a separately approved receive-only protocol.
