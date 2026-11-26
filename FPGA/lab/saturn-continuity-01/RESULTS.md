# SATURN-CONTINUITY-01 test ledger

| Item | Identity |
| --- | --- |
| Baseline | `4da358817f8be4ca041dbe9aafb9923867d94bc1` |
| Built Bridge | `63e8beaf7852e5100d41e122bff50050b393e8d4` |
| Real WDSP | 2.11, `e69de50d1d702216098019013899ad87534c64e0` |
| x86_64 WDSP archive SHA-256 | `447c032a79b44d5bc5ea92576a9dc3cf11fd7aaaca493f30468a348e074384e0` |
| ARM64 WDSP archive SHA-256 | `2b144f675b9fb6671b147a09c6a410a351090e685711043cf801810e5e922b3f` |
| Rust | `1.98.1`, commit `48a229cea` |
| ARM64 target | AArch64 ELF, Cortex-A72, GLIBC through 2.39 |
| Build and test environment | See `evidence/build-provenance.txt` and SHA-256 manifest in the trial archive |

The native baseline and candidate used the real WDSP libraries. A test-only observer called the native IQ correction and sample-rate match interfaces. Installed runtime linkage excludes the observer. The ARM build rejected an unreviewed archive, then linked with the pinned Debian-binutils archive. An ELF check confirmed the native `OpenChannel`, `fexchange0` and `GetWDSPVersion` symbols.

The baseline default matrix passed 864 tests and skipped 81 explicitly ignored cases. The candidate default matrix passed 871 tests and skipped 82 explicitly ignored cases. Selected ignored tests ran separately. The native role-order replay initially exceeded its 120-second cold FFT planning allowance. Replays with host FFTW wisdom through 65,536 then passed in about 17 seconds. The harness now uses the same startup budget as the other native replay tests.

## 384 ksample/s fault injection

The first native run below used the same production receive code as the final build. Real WDSP and TCI ran with loopback Protocol 2 and ordinary-file Direct XDMA fixtures. Each hold requested 1,270 ms. No hardware or RF path was active.

| Backend | Paused component | Retained IQ pairs compared bit-for-bit | Publication drops | Source gaps | TCI IQ delivery drops |
| --- | --- | ---: | ---: | ---: | ---: |
| P2 | WDSP | 486,400 | 0 | 0 | 0 |
| P2 | WebSocket writer | 488,448 | 0 | 0 | 34 |
| Direct XDMA | WDSP | 488,448 | 0 | 0 | 0 |
| Direct XDMA | WebSocket writer | 487,424 | 0 | 0 | 34 |

The muxed writer briefly lost media from its own bounded queue. The continuity recorder reproduced the original retained IQ. Live WDSP skipped about 486,000 to 487,000 old published pairs when it jumped forward after its pause. Replay remained available independently. The working ring and bounded storage measured 15,641,424 bytes in the fixture.

Recorded host arrival-to-display-consumer age was at most 3.84 ms in these snapshots. Direct consumer p95 upper bounds were 256 µs. P2 consumer p95 upper bounds were up to 3.89 ms. Recorded producer work maxima were 66.3 µs for P2 and 15.7 µs for Direct. These measurements are within the host process and use simulated input pacing. The full snapshots include accepted and published samples, consumer skips and pending samples, native exchange timing, and the Direct parser and host queue counters.

The two-CPU resource screen used a 1.5 GiB address-space limit, the 16 MiB continuity allocation limit and one low-priority competing computation. One overlapping workload caused the Direct fixture to observe 354,304 pairs during its WDSP pause, below its 450,000-pair test floor. The isolated rerun under the same explicit limits passed both backends in 7.43 seconds with peak RSS of 330,904 KiB. Both results are preserved. The CM4 scheduling and RSS envelope remains open.

## Baseline comparison

The isolated x86_64 receive-meter fixture ran each build three times in alternating order, with the same two-CPU affinity and native library. The harness covers both backends sequentially in one process.

| Median of three | Baseline | Candidate |
| --- | ---: | ---: |
| Wall time | 1.85 s | 1.88 s |
| Process CPU time, user plus system | 1.60 s | 1.66 s |
| Process peak RSS | 254,896 KiB | 329,920 KiB |

The fixture measured about 73 MiB higher peak RSS. This includes both backends, native FFT allocations and the test process. The G2 process runs one backend. Record its peak RSS and sustained throughput before qualifying the candidate for a CM4 profile.

## Gate status

| Gate | Result |
| --- | --- |
| `MANAGED_P2_CONTINUITY_PASS` | Offline. Actual managed receiver, P2 parser, real WDSP and TCI. Native stall and replay tests passed. |
| `MANAGED_DIRECT_CONTINUITY_PASS` | Offline. Actual managed receiver, Direct parser and host-pool fixture, real WDSP and TCI. Native stall and replay tests passed. |
| `LEGACY_P2_COMPAT_PASS` | Offline. Real Bridge and WDSP with P2 loopback discovery, RUN, IQ/audio delivery, 48-to-96 kHz change and clean RUN clear. |
| `LEGACY_DIRECT_COMPAT_PASS` | Offline. Real Bridge and WDSP with the existing file/receive shim. RX settings, restart, invalid state handling and role ordering passed. |
| `IQ_REPLAY_BIT_EXACT_PASS` | Offline. Known IQ from both adapters, bit comparisons, slot overwrite, concurrent readers and local socket export passed. |
| `WDSP_STALL_ISOLATION_PASS` | Offline. The acceptance-rate fixtures kept acquisition running through the 1.27-second consumer pause. |
| `WRITER_STALL_ISOLATION_PASS` | Offline. Acquisition and archive output continued while the real Bridge writer was paused. Bounded network drops were counted separately. |
| `TUNING_TX_EPOCH_FENCE_PASS` | Host scope. Retune and MOX lifecycle plus stale PCM, Opus, raw IQ and meter admission passed. RF application and post-write transport are separate open conditions. |
| `TX_SAFETY_REGRESSION_PASS` | Offline. Selected native lifecycle, rear PTT/MOX, PureSignal, restoration and acquisition error cases passed. |
| `OWNER_COLLISION_GUARD_PASS` | Offline for the supported launcher and guarded profiles. Eight fixture checks and both existing broker regressions passed. |
| `FULL_NATIVE_ARM64_LINK_PASS` | Genuine pinned ARM64 linkage and ABI requirements verified from ELF. Target execution and libraries still require confirmation. |
| `PIHPSDR_DIRECT_COMPAT_PASS` | Open. The unchanged piHPSDR build must run on the actual G2 under each approved driver profile. |
| `XDMA_USER_ABI_PASS` | Open. Physical device and I/O behavior remains to be exercised on the target. |
| `TRIAL_PACKAGE_VALIDATED` | Software package hashes are verified. Physical profile approval and verified recovery remain open. |

Overall `TRIAL_READY` remains open. All executions in this ledger used host fixtures. G2 approval needs actual piHPSDR Direct compatibility, a qualified recovery boundary, target resource and library checks, and receive-only profile results. Physical DMA payload visibility and abnormal-stop retirement remain independent XDMA qualifications.
