# Physical qualification procedures awaiting approval

## Admission and containment

Use a separately approved isolated receiving profile. Record board, CM4 image, kernel, loaded module hashes, boot ID, FPGA configuration and identity, WDSP, executable hashes, scheduler policy, owner lease, temperature and browser build. Use DDC6/ADC0 and keep RF inhibited. Inventory device holders and service states before admission. Preserve known-good images, module, operator and piHPSDR settings, unit configuration, previous lease and recovery evidence. Use the existing guard for each qualified boot.

Retain the fence on unexpected stop, DMA fault, counter discontinuity, competing owner, broken identity or insufficient evidence. Save host and FPGA captures before recovery. A new owner requires retirement or containment proof for the preceding generation and qualified recovery evidence for the current boot. Restore the saved settings and binaries after the appropriate admission checks. Fault injection, removal, RF and driver switching each require bench approval.

## Physical Bridge A/B and historical underproduction

Keep the driver, FPGA, WDSP, 384 ksample/s stream, gain, tuning, Opus, browser, network and 120 ms cap matched. Use reference 44df99a9 and the exact release candidate. Measure 60 seconds after priming during ordinary listening. In the controlled six-second workload, reproduce 32 filter changes in 3.2 seconds at 100 ms intervals. Alternate arm order with ten pairs per authorized backend, one independently prepared boot per arm. Record timing and all excluded trials and the reason. Verify the reference defect reproduces. Require at least 50% reduction in duration-normalized underruns and rendered gap time. Include intentional steady-state holds in gap time. Report paired bootstrap intervals, p95/p99 gaps, transport jitter and end-to-end latency uncertainty. Record distinct results for ordinary and repeated filter changes, tuning/band recall, mode, AGC, NR5/NR6, stop/start, reconnect, and two-listener 16,384-bin display at 100 ms.

Enable the bounded trace in a private directory. This candidate exports the first qualifying incident once per process. Save its host trace, browser recorder, service PID, boot and precise config. Exchange host and browser monotonic timing probes with client-send/receive and server-receive/send stamps. Keep offset confidence intervals and use overlapping windows for event attribution. Collect bounded scheduler events with XDMA, DSP, Wchan0, Opus and writer identities. Follow acquisition, publication, worker runnable timing, exchange, encoder, TCP outq, browser decode and rendering. Treat cumulative IQ skips as lifetime counters until events correlate. Use the offline 1.27-second DSP and writer holds and the 3.2-second exchange delay as controls.

## Resource, startup and endurance

Qualify managed P2 and Direct separately with two listeners, full display, NR5 and NR6, exact replay, control bursts and telemetry. Record process and thread CPU, policy, runnable wait, migrations, page faults, RSS high-water, swap, governor, CPU frequency, temperature, pool occupancy, continuity and encoder queue. Run at least 24 hours of normal load plus a separate heavy-load soak, targeting 72 hours for the broad supported profile. Plan 20 individual approved cold starts per required profile. Compare stream enable, first DMA and dequeue, first publication, first PCM and first audible output, with startup host-drop deltas and DMA pool high-water. Preserve controlled stop and worker-join evidence. Keep physical reset and hardware-owner changes manual.

## P2 and standalone piHPSDR

Use P2_app as sole hardware owner for P2. Verify discovery, leasing, rate and receiver changes, tune, RX audio/IQ and reconnect. Record exact Thetis and piHPSDR network releases. For standalone Direct, use a separate single-owner profile with Bridge Direct and P2_app idle. Launch unchanged piHPSDR through the existing guard wrapper. Verify its original user and C2H/H2C devices, firmware identification, receiver selection, tuning, speaker and codec. Exercise mic/codec/control initially with RF inhibited. Record actual holders through transitions.

## Two DMA safety premises

Ask AMD whether the exact generated core establishes CPU visibility of final C2H writes when 0x1048 is terminal for the selected request attributes, requester, traffic class, reset state and read ordering. Combine this with CM4 root-complex and Linux MMIO/DMA sync evidence. An approved sacrificial bench can compare a distinct per-descriptor pattern and final cache-line sentinel with terminal observation across alignments, scatter-gather, transfer sizes and load. Retain all DMA targets and use independently observed CPU data after the documented sync. ILA provides endpoint timing only.

Abnormal retirement needs a separate observable drain or containment witness. Keep mappings, pages and descriptors pinned and use independent generation sentinels under a proven containment boundary on an approved sacrificial bench. Cover abort, timeout, removal with live FDs/VMAs and supported reset classes. Require proof that an old request cannot access a reclaimed or reused target after the witness. Preserve the current quarantine where evidence is incomplete. RUN/BUSY, interrupt silence, worker drain and a changed boot ID are insufficient observations on their own.

Compare stock and hardened driver CPU, startup and DMA latency with the same Bridge binary and workload, independently from Bridge A/B. Verify loaded module hashes and admission/reset records for every separately approved arm.
