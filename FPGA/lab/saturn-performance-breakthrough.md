# SATURN-PERFORMANCE-01

## Disposition

**TRIAL_READY_WITH_HARDWARE_RESTRICTIONS** applies to the software candidate for an independently authorized, isolated receive-only trial. In a paired offline reproduction, the candidate eliminated host-pool loss in 20 starts. Physical startup, listening and matched driver-only CPU measurements remain open. **HARDWARE_RETIREMENT_UNVERIFIED** still applies.

## Baseline

The branch starts at Continuity Engine checkout 971c5d36. Work used a linked worktree on saturn/performance-01 to preserve unrelated firmware and browser edits in the primary checkout. The final trial binaries were built at 44df99a9 and verified on G2 using the Bridge native-info command and the manager ELF loader. An additional native regression demonstrates safe cleanup when Direct stream start fails before acquisition. The reference capture used PID 3518. The isolated receive-only trial runs 44df99a9 as PID 4293 after a verified host and FPGA reset.

| Component | Recorded inputs |
|---|---|
| Platform | CM4 Cortex-A72, ARM64, kernel 6.18.50+rpt-rpi-v8, glibc 2.41 |
| FPGA | PCB2 firmware 1.31.002, build 0x53460004 |
| Stock XDMA | DD915703FEAEE9AB2B0FAE7, compressed SHA-256 bca711ff7e3acf3149d18c4ada3ff7eb0e79475a7c8e4f7c431496f47ed30cc9 |
| Hardened XDMA | 4745E576BDC5683B877F5CE, SHA-256 d68baa36cf485c60311e8e8f856b4858eb2579e3691f1412e48449af91cf84ae, source ancestry 8555278d |
| Live Bridge | 63e8beaf7852e5100d41e122bff50050b393e8d4, SHA-256 e27636a071a4722945e47b7cd3d116d8567be7e166c15fbff8250935be611918 |
| WDSP | 2.11 revision e69de50d1d702216098019013899ad87534c64e0, ARM64 archive SHA-256 2b144f675b9fb6671b147a09c6a410a351090e685711043cf801810e5e922b3f |
| Live workload | DDC6, ADC0, 384 kcomplex/s, RX only, two TCI connections with audio and IQ active, 4 KiB minimum reads, 500 µs RX poll cap, FIFO priority 22 on CPU2 for Direct reader |
| Historical stock | Bridge 76c6dc1f, two 60-second windows, 250 µs poll cap, DDC6 at 384 kcomplex/s, 7.205 MHz, two connections with audio and IQ active |
| Historical CPU | Stock 40.6–41.4% of one core, hardened/Continuity about 56%. Bridge builds, frequencies, polling intervals and measurement windows differed. |
| Sustained RX | 3.73 billion IQ pairs in 2h 42m at 383,999.6 pairs/s, zero new host or publication drops, zero new DSP or display skips |

Historical DMA syscall p99 histogram bounds were 128 µs on stock and 256 µs in the longer hardened window. Completion gap and host queue age p99 buckets were 2,048 µs in both observations. The Direct reader used 6.2–7.4% of one core, WDSP Wchan0 used 22.3–22.7%, and the driver completion thread used about 1.6% in a 30-second window. Exact FPGA per-DDC loss coverage was disabled. These figures describe the complete recorded stacks. [G2 inventory](results/saturn-performance-breakthrough/g2-baseline.json) · [Thread and latency profiles](results/saturn-performance-breakthrough/direct-thread-window-summary.json) · [Target ABI check](results/saturn-performance-breakthrough/g2-arm64-final-check.log)

## Optimization ledger

| Iteration | Before | After | Decision |
|---|---|---|---|
| Startup, d7e79d2f → 66267c88 | Host-pool loss in 20/20 fresh fixture runs. 434–519 drops. First poll 801–886 ms after simulated stream start. Pool high-water mark 256. | 0/20 starts with drops. First poll 11–40 µs after simulated stream start. Pool high-water mark 1–2. | Retain. Cold G2 starts and actual time to first audible output still require measurement. |
| Worker notifications, 65105565 → 620e4919 | 2,197 notification batches per million accepted pairs in the 4 KiB Direct model and 4,202 in loopback P2. | About 975 and 976 respectively, reductions of 56% and 77%. Direct with 1,024 pairs per synthetic completion stayed at 977. | Retain. Replay and source counts passed during injected stalls. CM4 CPU savings remain unmeasured. |
| Telemetry executable identity and PID query, 2c858179 | Two systemctl calls per performance request and 16,548,032-byte file rehashed on each request. | One systemctl call. Hash only on a new executable identity. Tests covered in-place edits and replacement inodes. | Retain. 125 paired requests returned identical hashes. Cache timing was measured on x86 debug, outside the live G2 service. |
| Audio reserve experiment | 120 ms cap. A 110 ms delivery hold left 52–72 ms of silence in five virtual-clock offsets. | 180 ms target and 220 ms cap concealed those short holds. Startup audio moved from 40 to 160 ms. Over 1 s of silence remained during 1.27 s holds. | Keep as a lab comparison. The default stays 120 ms. |
| Direct read size | 4 KiB predicts 843.75 reads/s and 1.185 ms fill. | 8 KiB predicts 421.9 reads/s and 2.37 ms fill. 16 KiB predicts 210.9 reads/s and 4.74 ms fill. | Keep 4 KiB until a physical A/B measures kernel CPU, latency and FIFO margin. |

[Startup results](results/saturn-performance-breakthrough/startup-ab.json) · [20 paired repetitions against the final release source](results/saturn-performance-breakthrough/startup-final-ab.json) · [Direct 4 KiB notifications](results/saturn-performance-breakthrough/wake-direct-4k-ab.json) · [Native P2/Direct notifications](results/saturn-performance-breakthrough/wake-native-ab.jsonl) · [Hash A/B](results/saturn-performance-breakthrough/hash-ab.log) · [AudioWorklet A/B](results/saturn-performance-breakthrough/playout-ab.json)

## Startup loss mechanism

The first G2 smoke snapshot already contained 1,400 dropped 4 KiB buffers, a high-water mark of 256 buffers and a 302 ms maximum queue age. The original managed Direct path enabled DDC and started the sole DMA reader before allocating the continuity ring and initializing both native processing owners. At the measured DMA rate the pool holds about 303 ms of completions before it reclaims unread buffers.

The real managed Bridge startup, native WDSP, parser and 256-buffer pool ran against modeled 4 KiB completions at 3,456,000 bytes/s. Both arms injected the same 400 ms initialization delay. The first baseline reclaim was at synthetic DMA sequence 256 before the first dequeue. The candidate completes initialization before stream enable. The existing stream-enable, FIFO-reset and single-reader transaction remains in the Direct session, and P2 retains its existing RUN sequence. The trace reports preparation, ring and native owner readiness, stream enable, first completion, first dequeue, first reclaim sequence and first IQ. The historical G2 capture lacks those timestamps. The reproduced ordering failure is consistent with it, and the precise historical cause remains unconfirmed.

The startup fixture ran fresh processes with default and Premium preferences. It tests buffer exposure during initialization. The connected spectrum and audio fixtures test their own workloads. Physical tests need both display and DSP enabled, with time to usable audio measured from process start. [Original G2 smoke](results/saturn-performance-breakthrough/COLD-START-STATUS.md)

## Audio, display and replay

Native WDSP and actual Bridge writer holds were injected independently for 1.27 s. The representative candidate retained about 487,000–488,000 exact IQ pairs per hold in both P2 and Direct with zero publication drops and source gaps. The writer hold discarded 34 live IQ deliveries per backend. Live audio frames resumed after release. On the still-running historical G2 Bridge, two reads of the same 384,000-pair interval produced identical payloads in 49 and 47 ms. The owner stayed at PID 3518 with zero restarts. The package includes the actual single-epoch CF32 segment for later offline tests. Export timing ends at the archive client and does not measure listener playout. [G2 export record](results/saturn-performance-breakthrough/g2-recorded-iq.log) The reproduced injected holds establish containment. The historic long socket-call elapsed time still needs correlation with thread scheduling, TCP output queue and browser handling.

The real worklet in a virtual render loop compared held delivery, missing source audio and missing render callbacks. The central long-delivery repeat produced 1,232 ms versus 1,112 ms of silence, with p95 tagged PCM playback delay of 100 versus 200 ms. A client render stall remained about 1.27 s with either reserve. These measurements exclude acoustic output delays. The existing split control/media connection can still carry audio and IQ on one media lane. The historical observations leave audio and bulk-IQ interference unresolved.

The offline x86 native WDSP profile used about 2.2 times more inference work per second for Premium speech than Standard. Premium CW runs every 8 ms and Standard CW runs every 16 ms. The upstream raw diagnostic uses a fixed 16 ms caption, so correct the Premium CW compute ratio against observed geometry. With real WDSP, each of the two clients received 29 full 16,384-bin rows and 562–563 audio frames in the three-second x86 test window, under separately selected Standard and Premium speech modes. Both P2 and Direct passed. No additional publication drops or consumer skips were observed. Live CM4 audio timing and listening comparisons remain open. [Exact replay capture](results/saturn-performance-breakthrough/wake-candidate-replay.log) · [NNR geometry](results/saturn-performance-breakthrough/nnr-model-geometry.log) · [WDSP archive contract test](results/saturn-performance-breakthrough/nnr-x86-contract.log) · [Standard display load](results/saturn-performance-breakthrough/NNR-display-stress.log) · [Premium display load](results/saturn-performance-breakthrough/NNR_PREMIUM-display-stress.log)

The Remote Web suite passed 1,153 tests. Chromium also passed the existing bounded-playout comparison through the actual page and AudioWorklet. This is separate from the 120 ms versus 220 ms virtual fault study and from G2 listening. [Browser suite](results/saturn-performance-breakthrough/remote-web-after.log) · [Chromium evidence](results/saturn-performance-breakthrough/browser-validation.json)

## First live G2 browser trial

On 2026-11-29, the candidate published readiness 2.190 s after startup with zero host-buffer drops. A 20-second loopback smoke delivered 383,990 IQ pairs/s and PCM. Two reads of the same 16,384-pair capture produced identical IQ bytes. The browser's 18:31:38 UTC WebSocket close preceded the candidate startup. The previous Bridge journal records both old sockets disconnecting at that time. The new split session connected at 18:43:57 UTC.

The 18:46:49 UTC browser export recorded 50 AudioWorklet underruns, eight overflows, 55,691 missing output frames and 6.96 s of intentional playout hold. Opus decoded 25,391 frames with zero sequence gaps or decoder errors. The displayed PCM F32 label describes decoded audio. From 18:45:37.441 to 18:45:40.643 UTC, 41 consecutive 20 ms Opus packet intervals delivered 820 ms of audio over 3.20 s. The worklet repeatedly emptied. A 220 ms cap would cover only a fraction of that supply deficit. The browser kept 16,384-point FFTs and WebGL2 display active.

By 18:47:21 UTC, the Bridge had skipped 2,643,968 already-published pairs on the DSP consumer, equivalent to 6.89 s of IQ at 384 kcomplex/s. The display consumer recorded zero skips. Host-buffer drops, source discontinuities and continuity publication drops were zero. The DSP backlog reached 42 blocks. The consumer jumps to a recent block above its 32-block limit. Native WDSP exchange reported a 32.768 ms lifetime p99 upper bound and 43.864 ms maximum. That timing includes native-worker wait. The evidence prioritizes measuring WDSP processing and scheduling alongside audio production and send timestamps. The available lifetime counters cannot establish the timing of individual skips or the NR mode throughout the underrun burst. The state file saved NR2 at 18:45:51 UTC.

A subsequent 24-second profile with one browser, two sockets and IQ and audio active observed zero additional DSP skips, display skips or host-buffer drops. The Bridge used 50.6% of one core. WDSP Wchan0 accounted for 20.5%, the XDMA reader 5.9%, Opus encoding 4.2% and the display consumer 1.8%. These observations capture the post-burst workload. The first physical startup adds one zero-drop observation. The browser trial leaves the audible improvement and matched-driver gates open. [G2 thread profile and counters](results/saturn-performance-breakthrough/g2-44df99a9-browser-rx-thread-window.json)

## Qualification and remaining evidence

| Gate | Evidence |
|---|---|
| Native | 771 main Bridge tests, isolated lifecycle and startup-failure tests, and 161 manager tests passed. Genuine ARM64 WDSP linkage and G2 loader/native-info validation passed. |
| P2 and Direct | P2_app software tests, legacy P2 discovery and 48/96 kHz, legacy Direct RX-state, managed P2/Direct stalls, and TX lifecycle contracts passed offline. |
| Owner and driver | 22 hardening fixtures and owner/backend checks passed. Physical piHPSDR Direct with both modules and complete physical XDMA ABI evidence remain open. |
| Safety | Receive-only package. Final 0x1048 payload ordering and abnormal published-request retirement still require appropriate hardware evidence. |
| Operator outcome | Reproduced startup losses eliminated offline. Twenty representative physical starts, live audible improvement, matched CPU headroom and end-to-end physical replay latency remain open. |

The same executable selects the legacy or shared receive path. The switch also selects the TX owner implementation, so compare those arms as receive stacks with RF inhibited. Comparing the same receive selection and binary under the two drivers isolates the driver. Propose a CM4 budget of at most 256 MiB Bridge RSS and at least 128 MiB system MemAvailable with audio, replay and display active. Compare only identical spectrum settings, including the existing 16,384-point / 100 ms full-resolution and 4,096-point / 33 ms fast profiles. Keep the raw-IQ path at its existing full rate.

[Reproduction commands](results/saturn-performance-breakthrough/REPRODUCE.md) · [Trial and rollback](results/saturn-performance-breakthrough/TRIAL.md) · [Native suite](results/saturn-performance-breakthrough/native-main-final.log) · [Native lifecycle](results/saturn-performance-breakthrough/native-lifecycle-after.log) · [Driver and ownership](results/saturn-performance-breakthrough/driver-ownership-after.log) · [P2_app](results/saturn-performance-breakthrough/p2-app-regression.log) · [Checksums](results/saturn-performance-breakthrough/SHA256SUMS)
