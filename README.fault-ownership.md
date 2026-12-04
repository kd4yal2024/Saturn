# XDMA bounded fault ownership candidate

This change applies after the cdev/VMA lifecycle patch (root integration `69fc172629ecf8846b2ef4a43736d1ceac5ab73b`). It changes production driver code and executable host tests. It is a source candidate; no target kernel module build, module load, physical DMA retirement or target-image execution was performed for this change.

## Ownership and normal operation

Each engine has one serialized DMA owner, used by either synchronous character I/O or a cyclic performance run. The owner acquires module, PCI-device and xdma-device references before descriptors can be published. Synchronous I/O uses a heap-allocated IOcb containing its SG table and zeroed private driver-owned DMA pages. A per-engine user_io mutex covers allocation through submission, normal copy/free or quarantine; queued callers cannot each allocate another payload. Performance start uses the same allocation gate. H2C data is copied in before publication; C2H data is copied out only after validated normal completion and DMA unmap. The private SG pages preserve the original within-page offset and alignment contract. Normal terminal completion uses the existing completion contract, releases descriptors and DMA mappings, and returns the completed byte count. Unpublished failures unwind the entire temporary allocation.

`xdma_xfer_submit` is an internal, non-exported function. Its sole active caller now passes that owned IOcb. Its signature is changed in the internal include header; character device names and read/write/ioctl numbers remain unchanged. Legacy asynchronous entry points remain `-EOPNOTSUPP` and are not enabled by this change. The modern source tree now explicitly rejects Linux versions below 5.18, matching the already-retired pre-5.18 tree. This is a supported-source floor, not a claim that every newer kernel configuration has been compiled.

Normal C2H payload visibility remains dependent on the separately qualified hardware completion contract. This patch does not convert a stop, idle sample, readback, IRQ drain or CPU work completion into a DMA-retirement witness.

## Published faults and permanent quarantine

A timeout, interrupted wait, hardware-error completion, removal/offline cancellation, or a defensive post-publication queue error preserves the complete potentially device-owned request. Its IOcb, private pages, SG list, DMA mapping, request metadata and descriptor reservation remain reachable from the engine. A fault after earlier completed chunks returns a negative error rather than a successful partial count. An error on a later unpublished chunk can still return the earlier, normally completed byte count.

The first uncertain binding is fenced OFFLINE and QUARANTINED, with a recorded generation, timestamp and first error. Other active engines are stopped and their waiters awakened into the same retention path. Stop reduces work but does not authorize release. New DMA owners and descriptor mutations are rejected. A single retained binding reference protects the module, PCI object and xdma device after files close. A BDF registry prevents this driver from probing a new binding for the same domain/bus/device/function during that boot.

BAR page faults use nonblocking read admission. A copy_user fault that recurses from an admitted file operation therefore cannot wait behind a removal writer that is draining that same operation; a refused fault returns SIGBUS.

The cdev layer closes admission and schedules BAR mapping revocation through its existing CPU lifetime gate. Work scheduling is serialized with removal. Removal marks a sticky REMOVING fence before scanning owners, so an already-admitted file operation that is still allocating private pages cannot publish after the scan. An already-admitted ONLINE ioctl cannot clear that fence, including at its final transition. No lifecycle mutex is held while waiting for cdev readers.

Removal drains IRQ/work consumers and releases CPU-visible BAR mappings, while retaining every coherent descriptor/writeback/result pool for a quarantined device. There is deliberately no automatic DMA-memory release, module-unload or rebind recovery for uncertain DMA. Reboot/recovery requires the platform's real reset/retirement qualification; the code supplies no invented acknowledgement. Privileged rebinding to another driver and platform IOMMU/hot-remove behavior are outside this software ownership proof.

The device never receives a DMA address for the application buffer. A timeout never copies data from retained private storage into userspace. The caller may reuse or free its own buffer after an error without leaving that allocation exposed to late DMA. Private storage still remains retained while retirement is uncertain. This allocation/copy change adds CPU and memory traffic; earlier CM4 throughput measurements must not be attributed to this candidate without new target measurements.

Streaming C2H result lengths are validated against each descriptor capacity and the remaining request length. Completed descriptor count must be positive and bounded. Every nonfinal completed descriptor must be full. A short final descriptor is accepted only with eop_flush, which ends the request before any later chunk. Without eop_flush all descriptors in the transfer must complete at full length. Other sparse/short patterns return EIO and quarantine; they are never copied as a misleading contiguous byte count. H2C copy faults unwind before publication. A C2H copy_to_user fault after normal retirement returns EFAULT and safely frees the private storage.

## Cyclic/performance and configuration operations

Performance start owns the same DMA slot and takes lifetime references before enabling/publishing its loop. A synchronous request cannot overwrite the cyclic descriptor pool. Performance buffer size remains explicitly bounded to 4 MiB. Failure before publication unwinds; defensive failure after publication retains the transfer, coherent buffer and performance control object.

Performance STOP requests a stop, returns the sampled statistics, then quarantines the binding and returns `-EIO` (`-EFAULT` if the result cannot be copied). It does not falsely report safe retirement or free the cyclic buffer. A benchmark cannot be restarted in that binding. This is a deliberate fail-closed diagnostic behavior until an actual retirement witness is implemented and qualified.

Address-mode changes serialize with the DMA owner slot. They reject a cyclic/owned or fenced engine and do not write registers following a bad user pointer. This avoids changing a running transfer's addressing contract.

## Explicit memory bounds and caller compatibility

A synchronous read/write is limited to 4 MiB, checked before private allocation. Oversize requests return `-EMSGSIZE`; zero-length calls still return zero. There are at most eight engines, and no engine can retain a second owner. Retained synchronous payload is therefore at most 32 MiB per device, plus page-boundary rounding and metadata. A request can allocate at most 4096 software descriptor entries, so an unusually small `desc_blen_max` cannot amplify metadata without bound. The fixed coherent engine pools and SG/page-pointer arrays are additional, bounded allocations. Cyclic and synchronous owners are mutually exclusive on each engine.

The current supplied Bridge uses DDC reads up to 32768 bytes, microphone reads of 128 bytes, speaker writes of 4096 bytes and DUC writes up to 15840 bytes. Supplied P2 uses DDC reads up to 32768 bytes, wideband reads bounded to 65536 bytes, speaker buffers bounded to 32768 bytes and DUC writes up to 15840 bytes. These fit the 4 MiB limit.

An upstream piHPSDR source comparison found DDC reads up to 32768 bytes, microphone reads of 128 bytes, speaker writes of 256 bytes and DUC writes of 1440 bytes in `src/saturnmain.c`: repository `dl1ycf/pihpsdr`, observed master tree `1100a2a4297733a531c3c695e8bb8511583e3dc1`, Git blob `8da7df970a09ec8edd18dcfd8f0e1578a6da81b4`, recovered file SHA-256 `1e2a37fc81ce032b4b0486eb54e42243fc6c282b2b531344b9d7de95784e68f8`. This is a source compatibility comparison, not identification or qualification of the installed standalone piHPSDR build.

The generic DMA tools now split large requests into at most 4 MiB calls. Ordinary memory addresses advance with each chunk; `IOCTL_XDMA_ADDRMODE_GET` fixed-address mode reuses the requested base, including zero. Aperture callers keep their existing per-aperture outer loop. The 32 MiB diagnostic input can therefore be transferred through bounded calls. These tools were compiled on the host and their chunk lengths/offsets were exercised with modeled file operations; no FPGA was accessed.

## Executable validation

Run from this source tree:

```sh
python3 tests/run-xdma-production-offline.py --output-dir /tmp/xdma-host-checks
python3 tests/run-xdma-production-offline.py --sanitize --output-dir /tmp/xdma-sanitized-checks
make -C linuxdriver/tools
```

The runner executes 23 hardening tests, 9 cdev/VMA lifetime tests and 24 new fault-ownership tests, including normal multi-chunk completion, each unpublished unwind stage, timeout/signal/hardware-error retention, failure after an earlier chunk, late access to retained metadata, BDF fencing, opposite-direction concurrent waiters, deterministic removal paused before owner acquisition, bounded allocation with concurrent callers, private-page alignment/copy/OOM unwind, late DMA after application-buffer reuse, sparse-result rejection, sticky online/removal behavior, work/remove lock ordering, retained coherent pools, cyclic stop, address-mode admission, the version guard and chunked tool offsets. The new tests compile the actual relevant production C functions against host shims. They model CPU lifetime and fault transitions; they are not kernel ABI, MMU, DMA or physical-hardware tests.

The sanitizer run uses GCC ASan and UBSan. Leak detection is disabled because permanent retention is an intentional tested outcome; this is not a LeakSanitizer result. The existing isolated kernel page fixture was adapted to private page allocation and failure cleanup, but was not compiled or run here.

Target build requirements are the exact G2 kernel build tree/headers and configuration, generated headers and Module.symvers, the matching ARM64 compiler/toolchain, plus the kernel fixture's isolated KASAN/lockdep environment. The analogous x86-64 kernel configuration is needed for that build. A target-independent command is `make -C linuxdriver/xdma KDIR=/path/to/exact/kernel/build`. These inputs were unavailable during this candidate's host validation, so no `.ko` or target-kernel result is provided.

## Kernel API and lock review

Linux v6.18 `mm/memory.c` (Git blob `b59ae7ce42ebc743c062b9f91756eee31c8fec8f`) was inspected from the official source. `__do_fault` enters the driver's callback without a PTE or address-space interval-tree lock; `vmf_insert_pfn` reaches `insert_pfn`, which obtains the PTE lock. `unmap_mapping_range` reaches `unmap_mapping_pages`, which takes `i_mmap_lock_read` in v6.18 and zaps matching VMAs; it does not re-enter the driver's fault callback. VMA open only acquires a mapping-context reference; VMA close drops its mapping mutex before releasing the inode. The host tests exercise the driver lock transitions and close/revocation races; actual target lockdep remains separate validation.

Official source: https://github.com/torvalds/linux/blob/v6.18/mm/memory.c

## XDMA 4.1 qualification profile

Start the qualification module with `strict_completion=1 interrupt_mode=1 poll_mode=0`.
The strict option requires effective MSI and a PCIe Device Control readback with
Relaxed Ordering permission clear. It rechecks that permission on the idle
online path. PCIe transaction attributes and the payload-to-terminal-count
ordering relationship still require evidence on the exact FPGA and CM4.

PCI error notification fences the binding, wakes pending requests, and
drains software IRQ and completion consumers with XDMA register access
disabled for the fault. The PCI error handler requests disconnection and
provides no slot-reset resume callback. A terminal fault retains the binding
until the kernel goes away. The proposed recovery must verify full FPGA and
CM4 power removal before starting a fresh owner. A new boot identifier only
identifies a new kernel instance.

The offline capture verifier in `sw_tools/IQdmatest/verify-c2h.py` defines a
little-endian pattern for consecutive raw transfers. On the isolated bench,
capture exact-length transfers, record each trial ID and require a byte-for-byte
match. Retain the device and host trace for the same request generation. The
pattern format and checker controls are available for FPGA integration. A
bitstream and physical qualification must be tied to the recorded source
and images.
