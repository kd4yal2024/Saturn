# Saturn Release 01 offline blocker follow-up

**Disposition `RELEASE_BLOCKED`.** This is unsigned internal engineering material. Both release tracks remain blocked. All new work ran in local checkouts or test fixtures. The operating G2, FPGA, acquisition owner and installed software were untouched.

## What changed

| Component | Exact revision | Evidence |
|---|---|---|
| Bridge RC1 | `cfc39e8e1158be60ccb914f33e2c44a0e31e05a6` | Repaired build archive matches every one of its 861 regular files to the local Git object, preserving all 635 original regular files and adding 226 exact source and test inputs. |
| Bridge packaging verifier | `917fd5a9549c9a792feaf97ef606e050b2b7e654` | Checks the source pin before extraction. The verifier rejects the original omission, a modified header, a duplicate member and an invalid path. |
| XDMA driver correction | `0ff93661ff748c61405d8d317dc3ff9381300d75` on `8555278d831a1412c219c2da5ea8e9158dd25538` | The streaming C2H EOP path now records the cumulative completion count. After repeated observations `1, 1, 2, 2` the queued transfer retains count 2. |
| Release decision | Both tracks | See [the follow-up ledger](evidence/gates.tsv) and [physical qualification plan](evidence/physical-qualification.md). |

The signed RC1 bundle and manifest validated against the internal qualification key, and all 126 catalog entries matched. This repaired archive belongs alongside that bundle. The supplied sandbox supplement was unavailable from the original workstation. The repair and correction in this folder come from the exact local Git objects. The original signed artifacts stay intact.

## Software verification

- **Bridge builds.** The repaired archive reproduces both shipped RC1 binaries byte-for-byte using the signed bundle's pinned WDSP 2.11 archives and vendored crates. The verified native source pin is `40deb69432a3ca3517372bc6b3824116514c6fba3eb9306104896ed1a61681b3` across 516 scoped files. See [x86 build](evidence/rebuild-complete-x86.log) and [ARM build](evidence/rebuild-complete-arm.log).
- **Driver builds.** The new module compiled with `W=1` against the Raspberry Pi `6.18.50+rpt-rpi-v8` headers. The log records kernel-doc warnings. The local ARM64 module SHA-256 is `00c1735501d2db86f8dc9c0df0f9ca94917bdbe1f76ca40c95334bbe9642f4c4`, GNU build ID `422f537c474ce001240466eb6996ecd70ea1bd07`, srcversion `003D146114C6FD587A8CFEB`. See [Kbuild](evidence/eop-driver-kbuild.log) and [module identity](evidence/eop-driver-identity.txt).
- **Driver regression.** The assertion fails on the original source and passes on the correction. The 23-case host suite passed in GCC and in Clang with ASan, UBSan and leak detection. Two vendor-kernel QEMU guests at the minimum and maximum lengths and one KASAN/lockdep guest passed. The guest modules disable PCI binding and the guests have no device passthrough. These are CPU-side tests.
- **Install and P2.** All eleven exact-RC1 installer suites passed, including 176 Python cases. The installer fixtures use isolated temporary roots and service stand-ins. The P2 C suite exercises loopback and stubbed device interfaces. Earlier projected archives exposed missing installer inputs. The repaired projection restores those files directly from RC1. See [install summary](evidence/complete-install-summary.txt) and [P2 tests](evidence/repaired-p2-regression.log).
- **Browser.** Exact RC1 JavaScript and TypeScript passed 112 test files with 1,143 tests, plus typecheck, template seam and build. This run restored `overview.html`, `p23test.html`, `saturn-swl.csv` and `contracts.ts` as local test inputs from exact Git. The previous 1,153-test count is historical evidence. The local CSV and other browser test overlays are outside this supplement.
- **Native tests.** The fresh release-profile x86-64 real-WDSP suite passed 873 tests, with 84 ignored. See [the real-WDSP suite log](evidence/repaired-native-test-observer.log). The explicit dual-backend Continuity Engine fixture passed injected stalls and bit-exact IQ replay through real WDSP. See [managed P2 and Direct fixture](evidence/repaired-native-continuity.log). The native test harness links the reviewed, separately compiled test observer. This observer is outside the release binary. The initial test link without the observer identified missing fixture symbols. Build-only commands use the unchanged release linkage.

## Reproduce the verified build

Verify the original RC1 archive and its catalog with the internal qualification key. Work from a separate extraction and replace its `sources/saturn-cfc39e8e1158be60ccb914f33e2c44a0e31e05a6.tar.gz` with the repaired archive in this supplement. Verify this supplement's SHA-256 catalog separately. Use the included build script with the original bundle's verified native and vendor inputs. The original catalog stays with the original package.

```sh
bash tools/saturn-release-rebuild-native.sh EXTRACTED_REPAIR_INPUT x86_64-unknown-linux-gnu NEW_BUILD_DIRECTORY
bash tools/saturn-release-rebuild-native.sh EXTRACTED_REPAIR_INPUT aarch64-unknown-linux-gnu NEW_ARM_BUILD_DIRECTORY
```

For the ARM build, set the reviewed cross-linker and sysroot from the original ARM build environment. The helper requires an empty, newly created build directory and uses locked Cargo builds offline. Both binaries should match the hashes in [RC1 binary provenance](evidence/rc1-binary-provenance.json). On the original workstation the reviewed linker settings are in `/home/jd/builds/xdma-hardening-native-bridge/arm64-env.sh`.

For the driver, apply the EOP patch on top of exact `8555278d`. Run `python3 tests/test-xdma-hardening-offline.py` from that tree. The kernel fixture is under `tests/xdma-hardening-kernel/`. Use the exact Raspberry Pi headers and the separate KASAN/lockdep kernel, with `XDMA_HARDENING_OFFLINE` for guest builds. The target-built module stays on the development workstation.

## Release blockers

- **DMA normal ordering.** Establish that the final C2H payload is CPU-visible after terminal `0x1048` accounting, for the exact XDMA IP and CM4 root complex.
- **DMA abnormal retirement.** Prove drain or containment before old descriptors, mappings and pages can be reclaimed or a replacement owner admitted. Linux requires DMA activity to finish before scatter-gather unmapping. Keep `HARDWARE_RETIREMENT_UNVERIFIED` and the existing ownership quarantine. [Linux DMA API guide](https://docs.kernel.org/6.18/core-api/dma-api-howto.html#using-streaming-dma-mappings)
- **Historical audio failure.** This patch changes completion accounting for C2H streaming/EOP. The sustained G2 audio incident still lacks aligned DSP, Opus, transport and Worklet evidence. Matched physical A/B, CM4 resources and endurance, cold starts and actual piHPSDR/Direct/P2 interoperability remain open.
- **Release process.** Exact-source fixtures cover the source omission. Full-image installation, independent source and security review, licensing and publisher approval remain open. The internal ZIP contains source, patches, checksums and diagnostics for engineering review.
