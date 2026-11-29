# Receive-only qualification and rollback

Status is **HARDWARE_RETIREMENT_UNVERIFIED**. The package is for an independently approved receive-only G2 trial. It contains an ARM64 executable and evidence. The physical DMA completion and containment questions remain open.

## Compare the same workload

Use kernel `6.18.50+rpt-rpi-v8`, FPGA 1.31.002 image `0x53460004`, the same hardened module `4745E576BDC5683B877F5CE`, and the same WDSP archive for both arms. The reference commit is `44df99a985df4d828df761c2173183e339e5d29b`. The candidate commit is `91de4e0ef1fd9ac9a09462ee4e6bf85635b14831`. Keep the owner guard, existing scheduling and safety controls in force. Use DDC6/ADC0, 384 kcomplex/s, 4 KiB minimum reads and a 500 µs RX polling cap. Confirm the settings through a fresh heartbeat and executable hash.

Use shared owner, Direct XDMA, no RF transmission and the existing loopback TCI listener. The reference and candidate use the same Opus, display, gain, network path and 120 ms buffer settings. Record the real audio device and clock, browser version and exact tuning, passband, AGC and NR settings. Run ordinary listening, the controlled passband sequence and independent NR5/NR6 workloads. Keep two viewers and the 16,384-point display contract in the stress case. Include the historical listening workload separately so spontaneous underruns can be distinguished from filter-command recovery. Exclude initial priming from steady-state gap results.

The [receive-only trial profile](trial-profile.json) records executable hashes and comparison settings. It is a review record for the existing owner-admission procedure.

The opt-in `SATURN_RX_AUDIO_TRACE_DIR` points to an existing writable directory for the isolated Bridge process. The exporter writes a bounded monotonic host timeline after a DSP skip, publication drop or excessive audio write age. Pair it with the browser's underrun and packet recorder. Synchronize clocks with paired timestamp exchanges and log the estimated uncertainty. Measure native worker scheduling and runnable wait on CM4 before attributing a spontaneous gap.

## Ownership and rollback

Each physical arm needs a qualified recovery record for the boot and admission through the existing exclusive owner lease. Preserve the current binaries, both SHA-256 manifests, service drop-ins, requested backend, guardian policy and quarantine evidence. Verify identity and clean shutdown before using a separately approved host and FPGA cold reset. A normal service stop or a changed boot ID leaves DMA retirement unresolved.

If the candidate fails a gate, collect the heartbeat, journal, host timeline and browser events. Keep failed ownership fenced. Restore the verified reference executable and original service configuration only through the qualified recovery and owner-admission procedure for that state. The existing guard handles admission and exit. This package grants no automatic restart, driver reload, PCIe reset, owner handoff or RF qualification.
