# SATURN-RELEASE-01 public release qualification

**Disposition · RELEASE_BLOCKED**

| Release decision | Result |
|---|---|
| BRIDGE_PUBLIC_RELEASE_READY | BLOCKED. Physical audio A/B, supported external and Direct compatibility, independent security review, licensing and full-image install/recovery remain open. |
| XDMA_DRIVER_PUBLIC_RELEASE_READY | BLOCKED. Exact-core normal C2H visibility and abnormal retirement remain unproven. |
| FULL_PUBLIC_RELEASE_READY | BLOCKED. Both tracks and the cross-track hardware, application and distribution gates remain open. |
| PUBLIC_PREVIEW_ONLY | Potential scope after approval is device-independent documentation and eligible reviewed source, with explicit lab scope. Stable driver and binary distribution remain gated. |

The supplied Performance 02 ZIP passed both SHA-256 catalogs, covering 46 packaged entries. The bundle SHA-256 is 737eb5e55f92c3d4a1b28e5e56da4a399ac58d9d0c187080b838c6fb77a02bb9. Recomputed means match its paired reports. The host trace archive parsed 280 files with bounded event arrays. The frozen Bridge 91de4e0e rebuilt byte-for-byte on both platforms. The independent source references are the 44df99a9 reference, the cfc39e8e internal release candidate and the 8555278d driver. The local release branch has a frozen input tag and no publication remote. This session used only software builds, private local fixtures and inactive emulated guests. [Source and binary hashes](results/saturn-public-release/binary-provenance.json) · [ZIP and evidence audit](results/saturn-public-release/trial-package-audit.json)

## Track A · Bridge and Continuity Engine

The browser build lock had eight advisory-bearing entries, including two critical. Replaced the affected Vite/Vitest toolchain, kept the previous output targets, verified exact manifest/lock agreement and regenerated the stale control inventory. The final full npm and Bridge RustSec audits returned zero vulnerabilities. The manager's separate audit reports an unmaintained Chrono dependency and zero known vulnerabilities. The candidate fixes Clippy's unsafe FFI annotation findings and shares the duplicated native test fixture. Clippy correctness and suspicious pass, with broader pre-existing warnings and formatting debt preserved. The combined npm, native and C test artifacts are scope-specific. [Security report](results/saturn-public-release/security.md) · [Browser SBOM](results/saturn-public-release/sbom-browser-build-cyclonedx.json)

Both native targets link genuine WDSP 2.11. Two clean builds per target from distinct extracted roots and empty Cargo homes matched byte-for-byte after build-path normalization. The packaged browser IIFE also reproduced exactly. ARM64 native-info ran in a minimal Debian 13 runtime on emulated Cortex-A72. The executable needs glibc 2.39 or newer. Native full regression passed 872 tests, plus selected legacy Direct, native hold/replay, mixed load and both NR5/NR6 workloads. Those use real WDSP, regular-file Direct and loopback P2. A new bounded P2/TCI Rust parser campaign ran 25,000 seeded inputs. The P2_app decoder ran 250,000 sanitizer-backed inputs. Install, upgrade, manifest and rollback tests use isolated staging/stand-in services. [Compatibility matrix](results/saturn-public-release/compatibility.md) · [Build and installation](results/saturn-public-release/build-and-install.md)

### Matched offline audio

A repeat run used ten alternating reference/candidate pairs per backend. Each arm measured six seconds at 384 kcomplex/s with stereo Opus, a 120 ms cap, and a 3.2-second sequence of 100 ms passband changes. The shipped Worklet ran on the deterministic render clock and priming is counted separately.

| Managed backend | Mean underruns | Mean rendered gaps | 95% paired improvement intervals |
|---|---:|---:|---|
| P2 | 9.0 → 0.9 | 648.0 → 48.5 ms | 88.6–92.3% fewer underruns and 91.5–94.2% less gap time |
| Direct XDMA | 6.8 → 0.1 | 438.4 → 3.6 ms | 95.6–100% fewer underruns and 97.5–100% less gap time |

These are six-second offline windows. The corresponding Chromium replay used native captured Opus and the real AudioWorklet. P2 fell from 9 underruns and 616 ms of rendered gaps to 1 and 53.3 ms. Direct fell from 8 and 537.3 ms to zero in that run. Its clock-offset uncertainty was approximately ±1.05 ms for the local relay measurement. The independently injected sustained-underproduction result remains about 2.16 seconds of rendered gaps in both frozen arms. Neither upstream production nor a reader explanation for the historical incident has been established. The short, prior authorized 91de4e0e check only verified initial guarded reception and measured IQ rate. [New paired results](results/saturn-public-release/paired-controls-offline.json) · [Chromium results](results/saturn-public-release/chromium-native-replay.json) · [Negative control](results/saturn-public-release/negative-control-underproduction.json) · [Prior physical readout](results/saturn-public-release/prior-physical-readiness.json)

## Track B · XDMA

Reviewed all 19 commits. The exact vendor-kernel W=1 rebuild matches the known 2020.1.8 module SHA-256 d68baa36cf485c60311e8e8f856b4858eb2579e3691f1412e48449af91cf84ae, source version 4745E576BDC5683B877F5CE and GNU build ID c8ec09f45ecc31a6242f7f67cbc4dc5daf9efff2. The retained ABI uses the original device nodes. The isolated CPU-facing tests passed the 22-case host suite and three Cortex-A72 QEMU fixtures, including KASAN/lockdep. Guest modules reject PCI binding and carry no device passthrough. [Commit register](results/saturn-public-release/xdma-commits.txt) · [Source review](results/saturn-public-release/source-review.md) · [Fresh module provenance](results/saturn-public-release/driver-kbuild-provenance.txt)

The repository XCI identifies xdma:4.1 revision 23. The AMD register guide describes descriptor accounting. Exact core and root-complex premises for final C2H payload visibility after terminal 0x1048 remain open. An outstanding published transfer after abnormal stop, reset or removal also needs a distinct physical containment or retirement witness. CPU worker drain and a boot change alone cannot establish either condition. The broker's software quarantine remains part of the trial profile. The internal Bridge package excludes the driver module. **HARDWARE_RETIREMENT_UNVERIFIED** remains in force. [AMD PG195](https://docs.amd.com/r/en-US/pg195-pcie-dma/C2H-Channel-Completed-Descriptor-Count-0x48) · [Physical qualification and rollback procedure](results/saturn-public-release/physical-qualification.md)

## Distribution

The signed internal archive supports inspection and offline builds. The local qualification key is distinct from an approved publisher identity. The Bridge/manager license boundary, corresponding WDSP/NNR source and exact legacy browser notices need written resolution. Keep the binary, firmware and unqualified kernel module out of public publication. An eligible source or documentation preview needs the matching license notices and explicit publication approval.

Every required gate is recorded in the [acceptance matrix](results/saturn-public-release/gates.tsv). Follow the [evidence catalog](results/saturn-public-release/SHA256SUMS), [distribution inventory](results/saturn-public-release/licensing.md) and [separately approved bench procedures](results/saturn-public-release/physical-qualification.md). The physical matrix includes target audio, CPU/memory and endurance, cold starts, piHPSDR and multi-application ownership, stock-versus-hardened driver comparison and recovery.
