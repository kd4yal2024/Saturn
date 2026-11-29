# Open hardware and audio evidence

## Abnormal DMA retirement

The corrected Track B revision is `0ff93661ff748c61405d8d317dc3ff9381300d75`. Its exact target module build and isolated host and ARM fixture passes are in the preceding EOP supplement.

The remaining fault path crosses three ownership boundaries. `xdma_xfer_submit` can follow its timeout or signal path into descriptor release, then DMA unmapping and request freeing. `char_sgdma_read_write` uses a stack-owned I/O control block and releases the pinned pages after submission returns. `xdma_device_close` drains CPU interrupt and worker activity, then destroys engines and frees the device object. Fixing only one cleanup site would leave other references or allocations exposed. See `linuxdriver/xdma/libxdma.c` and `linuxdriver/xdma/cdev_sgdma.c` at the corrected revision.

The November 25 recovery fixtures exercise a retained, generation-bound request with synthetic drain or containment witnesses. They provide a starting point for software lifetime tests. The production design needs a single owner of the SG table, pinned pages, mapped DMA addresses, request and descriptor reservation from publication through retirement. CPU work and live file handles need independent lifetime references. On a published fault, the owner broker needs the corresponding quarantined generation. An approved witness must cover both future accesses and previously issued traffic before cleanup or re-admission. The supplied driver still has its legacy cleanup paths.

Linux requires DMA activity to have finished before scatterlist unmapping. AMD's RUN bit description allows a busy engine to finish its current descriptor after a stop request. The candidate lifecycle therefore needs a qualified witness beyond the stop request, an idle sample, software worker drain or callback completion. [Linux DMA API guide](https://docs.kernel.org/6.18/core-api/dma-api-howto.html#using-streaming-dma-mappings) · [AMD PG195 RUN semantics](https://docs.amd.com/r/4.1-English/pg195-pcie-dma/C2H-Channel-Control-0x04?contentId=jq44YWQnXy91YTysGrl7nw)

## Normal C2H visibility

The repository XCI records XDMA 4.1 revision 23 and an AXI memory-mapped interface. The C2H completed-descriptor register is at channel offset 0x48, or 0x1048 in the current engine register block. AMD's published 4.1 guide describes completed-descriptor accounting and defines C2H write request completion at PCIe issuance. The description leaves the CPU-visibility ordering contract open. Ask AMD for the relationship among terminal descriptor accounting, final posted write ordering, MSI and MMIO observations for the exact generated 4.1 revision 23 endpoint. Verify the relationship at the CM4 root complex with the actual DMA mapping and synchronization path. An ILA can establish the FPGA-side event order. The witness also needs a host-memory observation. [AMD C2H accounting](https://docs.amd.com/r/4.1-English/pg195-pcie-dma/C2H-Channel-Completed-Descriptor-Count-0x48?contentId=RAoPoMqLRvEDNObJKo6SAA) · [AMD C2H write issuance](https://docs.amd.com/r/4.1-English/pg195-pcie-dma/C2H-Channel?contentId=SngSU01rW1nA54xvMhZuUQ)

Linux describes the ordering of a device's data writes before a subsequent MSI. Applying that rule here requires the endpoint to issue the matching generation's terminal MSI after its final DMA write. Confirm that premise for the generated core and retain the CPU DMA synchronization requirements. [Linux MSI guide](https://docs.kernel.org/6.18/PCI/msi-howto.html#why-use-msis)

`HARDWARE_RETIREMENT_UNVERIFIED` still covers both gates. The operating G2 stays outside all fault, removal, reset and ownership-transition cases.

## Historical sustained-audio capture

The existing bounded host recorder in `rx_audio_trace.rs` reports microseconds from its own origin. Its `audio_write_complete` event records the packet sequence, which can be joined with the Worklet incident report after scoping both sides to one listener and a single connection and codec generation. Sequence joins establish ordering. The existing `saturn_ping` echo supplies RTT without a server timestamp. Host and browser phase timings therefore need a bounded clock anchor before cross-clock subtraction.

For a separately approved receive-only capture, pair packet sequences around the first playback gap and record multiple four-timestamp probes with both endpoint monotonic clocks. Preserve the host trace generation and probe times relative to that host origin. Derive offset bounds from each request and response, preserve uncertainty and reject intervals with reconnects, clock steps or ambiguous sequence reuse. Capture interval DSP skip counts and audio production, socket enqueue/write and browser arrival/render windows together. If a browser-only incident produces no DSP skip or delayed write, obtain a separately bounded host snapshot around the browser event. The earlier 50 underruns and cumulative DSP skips alone cannot locate the first missed deadline.

The controlled repeated-filter improvement and deliberate underproduction remain distinct experiments. Keep the 120 ms cap and both impairment controls. Only a defined physical workload with repeated rendered-audio measurements can close the live gate.
