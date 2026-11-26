# SATURN-CONTINUITY-01 trial package

**Status:** Offline candidate. The physical piHPSDR, XDMA user ABI and G2 trial approval gates are open. **Hardware retirement:** `HARDWARE_RETIREMENT_UNVERIFIED`.

## Runtime and provenance

The implementation starts at managed `shared_backend.rs`. A binary built with `managed-puresignal` selects it when `SATURN_BRIDGE_TX_OWNER=shared`. The `SATURN_BRIDGE_RADIO_BACKEND` value selects the P2 or Direct receive adapter independently. Without explicit shared selection the existing Legacy entry points are used. The normal service and P2 startup configuration remain opt-in for this trial.

The baseline is `4da358817f8be4ca041dbe9aafb9923867d94bc1`. The local integration was built in a linked worktree to preserve in-progress FPGA and Remote Web edits. The earlier Direct trial build `8555278d831a1412c219c2da5ea8e9158dd25538` has the same Bridge source as the baseline. Review the [test ledger](RESULTS.md) and match the candidate's `--native-build-info` to the evidence manifest before any trial.

| Profile | Hardware owner | Receive path | RX DSP |
| --- | --- | --- | --- |
| Managed P2 | P2_app | Protocol 2 UDP → Bridge continuity storage | Bridge worker |
| Bridge Direct | Saturn Bridge | Existing XDMA reader → parser → Bridge continuity storage | Bridge worker |
| piHPSDR Direct | piHPSDR | Existing native XDMA character devices | piHPSDR |
| Independent P2 client | P2_app | Standard Protocol 2 to piHPSDR or Thetis | Selected P2 client |

piHPSDR Direct continues to use `/dev/xdma0_user`, `/dev/xdma0_c2h_0`, `/dev/xdma0_c2h_1`, `/dev/xdma0_h2c_0` and `/dev/xdma0_h2c_1`. Its GUI, direct discovery, DSP and device I/O stay native. The trial launcher only asks the guard to reserve the owner before launching the existing executable as the GUI user. [piHPSDR device I/O](https://github.com/dl1ycf/pihpsdr/blob/master/src/saturndrivers.c), [piHPSDR device definitions](https://github.com/dl1ycf/pihpsdr/blob/master/src/saturnregisters.h)

## Acquisition and accounting

- The producer copies parsed float32 IQ into 1,024-pair blocks. The default payload holds 1,920,000 pairs at 384 ksample/s. The measured backing store, metadata and bounded copy buffers are below 16 MiB. `SATURN_RX_CONTINUITY_MAX_BYTES` lowers the ceiling and reduces retention. Short blocks at boundaries also reduce retained time.
- The producer uses nonblocking slot acquisition. A reader can hold only one slot during its bounded private copy. Contention at reuse creates an accounted publication gap. DSP, WebSocket delivery, FFT and replay I/O take place after the slot is released.
- The live DSP and display cursors jump to the newest complete block when backlog exceeds 32 blocks. The recovery counts retained pairs skipped by each consumer independently of producer gaps. IQ replay preserves overwritten intervals as unavailable and records any known source gaps separately.
- Accepted positions count decoded pairs admitted to the continuity stream. P2 datagram gaps count packets, and XDMA discontinuities retain the DMA-read identifier range. The current source metadata does not establish the number of missing pairs in either case. Transition-excluded samples have a separate counter.
- The P2 epoch fence records the successful host UDP send and rejects older kernel arrivals. The Direct fence records the register-write boundary and rejects host DMA reads starting before it, including parser records spanning an older read. The IQ formats lack a source-side applied-center tag. RF settle time, P2 command application and residual FPGA FIFO contents can leave the first post-fence RF samples ambiguous. The recorder identifies which host observation supported the epoch.
- TCI IQ, spectrum, PCM, Opus and RX meter data selected under an expired epoch are discarded before socket admission. TCP bytes already accepted by the socket and WebSocket frames already partially written can outlive that admission boundary. The application cannot assign a new epoch to those bytes.
- The managed P2 rate follows the configured startup rate and retains the existing shared feedback geometry restrictions. The established runtime P2 rate controls remain on Legacy P2. Direct retains the fixed 384 ksample/s geometry and its existing rejection of incompatible rate requests.
- RX preservation allows offline recovery of captured IQ. It does not fill a live audio gap caused by WebSocket delivery or WDSP being unavailable.

## Offline IQ export

Set `SATURN_RX_IQ_REPLAY_SOCKET` to an absolute path in a private directory owned by the Bridge account. Use permissions `0700` on the directory. The socket is local and mode `0600`. It handles one bounded request at a time and provides neither radio controls nor an audio playback path.

Send `BOUNDS\n` for the best-effort retained pair interval. Send `READ FIRST END\n` for a half-open pair interval. Each `IQ` line has these fields in order.

```text
IQ first_pair pairs backend receiver generation epoch rate_hz center_hz epoch_evidence source_first source_last clock_stage host_us boundary gap missing_packets
```

Read exactly `pairs * 8` little-endian bytes after each header. Samples are interleaved float32 I/Q. `host_us` is signed and relative to recorder construction on the same host monotonic clock. Discard the result if it lacks the matching `DONE FIRST END` footer. Requesting an interval which is too old, contains an unpublished gap or intersects a contested slot can return an explicit error. For an offline data integrity check, compare sample bits and preserve the epoch and gap fields when passing the resulting data to a decoder.

## Ownership guard and trial restrictions

The examples in [profiles](profiles) are intended for isolated boot profiles. Both managed hardware units run the guard before opening XDMA, and the manual piHPSDR launcher calls the same guard. Admission checks the selected owner, a separately verified boot identity, a non-empty recovery evidence reference, the expected kernel release and loaded XDMA module source version, conflicting service states and relevant file descriptors. The guard persists an invocation reservation before its read-only FPGA identity check. The three identity registers and loaded module version must match the approved profile. A failed check or terminated owner leaves the reservation fenced.

The existing backend switch and release activation refuse a guarded profile. On the Legacy path they check for foreign XDMA file descriptors before a start or replacement. The persistent lease at `/var/lib/saturn-radio-backend/owner-lease.json` is independent of the short transaction lock and survives a reboot. An exit, missing process, expired lock or reboot alone provides no evidence of hardware retirement.

The guard is a userspace admission protocol. Unwrapped programs that have permission to open the existing XDMA nodes can bypass it. Isolate every physical profile and start piHPSDR through the provided launcher. Leave the XDMA interfaces and normal user permissions intact. [Broker](../../../update_manager/scripts/saturn-radio-backend-switch-root.sh), [owner guard](../../../update_manager/scripts/saturn-radio-owner-guard.py), [piHPSDR launcher](../../../update_manager/scripts/saturn-pihpsdr-direct.sh)

## Reproduce offline

Use real, pinned WDSP 2.11 archives for both targets and the reviewed ARM64 linker and sysroot. The script expects the native workspace layout from the previous XDMA track and regenerates a test-only observer using the same private native headers. It uses loopback sockets, ordinary files and a simulated writer pause. It never starts a service or opens hardware. Native replay uses host-local FFTW wisdom covering sizes through 65,536. The script generates it once unless a compatible file is supplied with `SATURN_CONTINUITY_REPLAY_WISDOM`.

```bash
./FPGA/lab/saturn-continuity-01/verify-offline.sh \
  /path/to/xdma-hardening-native-bridge /path/to/results
```

Verify `sha256sum -c SHA256SUMS` from the results directory. The ARM64 artifact uses `/lib/ld-linux-aarch64.so.1`, FFTW and the matching runtime libraries. Compare its ELF version requirements against the target root filesystem before installing it into an isolated image.

## Physical G2 execution after approval

1. Record the exact installed piHPSDR and P2_app commits, kernel `uname -r`, XDMA `modinfo`, loaded module `srcversion`, FPGA build identity, service configuration, active units and participants. Record the candidate and existing binary hashes. Confirm all five XDMA nodes and inspect their users with privilege. Inaccessible or uncertain ownership is a refusal.
2. Preserve the known-good boot image, Bridge and WDSP binaries, P2_app and unit files, device and module configuration, backend selection, guard state and piHPSDR executable and settings. Record where each snapshot can be recovered and verify hashes before selecting a profile.
3. Prepare one isolated boot profile and obtain the separately qualified recovery record for that boot. Fill the version 2 policy using the verified boot ID and measured identity. A prepared profile must not inherit an unresolved lease. Leave both alternate hardware owners unavailable within the profile.
4. For **managed P2**, start P2_app as the sole hardware owner. Start the candidate Bridge as the Protocol 2 controller using the reviewed managed environment and `SATURN_REMOTE_TX_RF_ENABLED=0`. Verify discovery, lease, 384 ksample/s reception, tuning, meter and TCI audio. Repeat in a separately prepared P2 profile with piHPSDR and Thetis as independent controllers. Run clients individually.
5. For **Bridge Direct**, start the Bridge as the sole hardware owner using the reviewed managed environment and RF disabled. Confirm application receipt, correct tuned signals, accepted IQ growth, zero pool drops in a normal run, parser/FIFO telemetry, expected clipping and headroom and bounded resident memory. Capture replay and browser audio results separately. Record per-stage latency, `/run/saturn-bridge/perf.json`, kernel log and socket scheduler observations.
6. For **piHPSDR Direct**, leave Bridge Direct and P2_app inactive. Start the unchanged GUI via `saturn-pihpsdr-direct.sh /path/to/pihpsdr`. Verify native discovery, FPGA ID, RX1/RX2, tuning, attenuation, antenna selection, speaker path and close. Run the baseline and hardened modules under separate prepared profiles. Dedicated microphone, DUC, PTT/MOX and RF qualification require separate authorization and a qualified test setup.
7. Stop on DMA timeout, unexpected exit, module removal, inconsistent identity, FIFO fault or unknown ownership. Save logs, boot ID, lease, processes and `perf.json`. Preserve the quarantine.

## Rollback

Use the known-good image or another independently qualified restoration procedure. Verify the kernel and XDMA module identity, boot selection, owner reservation state, Bridge/P2_app binaries and piHPSDR configuration against the recorded snapshot. Confirm one prepared owner before opening XDMA. A missing qualified reset procedure leaves the radio fenced for reassignment. The current package exposes no lease-clear or automatic owner-handoff command.
