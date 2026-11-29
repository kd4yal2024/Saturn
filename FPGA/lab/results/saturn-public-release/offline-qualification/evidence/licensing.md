# Redistribution inventory

**LICENSE_DISTRIBUTION_PASS is blocked.** This evidence and the draft bundle are for internal qualification.

| Component | Observed license and action |
|---|---|
| Saturn repository | Root LICENSE contains GPLv3. Keep the applicable license and all notices. |
| Saturn-Go tree | update_manager/LICENSE declares CC BY-NC 4.0 for Saturn-Go. The Bridge manifest has no license field. Obtain written scope clarification for Bridge and permission for GPL-compatible distribution of any covered components in the combined work. |
| WDSP 2.11 | TAPR e69de50d carries GPLv2 text. Inspected code and NNR arrays say GPLv2-or-later. Preserve per-file notices and exact source and build adaptations. |
| Neural models | Four upstream GPL-header generated arrays are linked. The upstream tree lacks the referenced training checkpoints and export script. Confirm Corresponding Source and preferred form with the rightsholder. |
| piHPSDR port inputs | dl1ycf/pihpsdr 974acbac, wdsp/COPYING GPLv2. Preserve the exact port inputs and per-file notices. Standalone GUI and its settings are outside the bundle. |
| XDMA kernel sources | linuxdriver/LICENSE contains Xilinx BSD-3-Clause and COPYING contains GPLv2. The module reports Dual BSD/GPL. Preserve both texts and per-file notices. |
| Rust dependencies | Resolved artifact inventory records versions, licenses and dependency relationships. Preserve original notices, including Unicode terms. |
| FFTW | Dynamically linked libfftw3.so.3 under upstream GPL. Record exact supported distro packages, source and applicable terms. |
| Codec2 and Opus | optional dynamic libraries. Codec2 FreeDV header LGPL-2.1 and Opus BSD-style. Specify compatible packages and verify licenses against the selected distro version. |
| Browser assets | Lucide ISC, Feather MIT and IBM Plex OFL. Chart.js contains MIT notices. Complete exact origins and notices for legacy vendored JavaScript. |
| Kernel, FPGA, proprietary IP | Reference image and ABI identifiers only. The draft archive excludes proprietary IP, bitstreams and kernel binaries. |
| Trace data | Laboratory evidence. Public material should contain reviewed metadata and synthetic fixtures. Private IQ and arbitrary host files are outside the distribution. |

GPLv3 sections 1 and 6 cover Corresponding Source and object-code distribution. The intended network distribution needs equivalent access to complete corresponding source, including exact native adaptations, build/install instructions, locked dependencies and required model materials. The staged source archive and pinned source inventory support review. Obtain approval for the distribution terms and publisher trust key before public delivery.

- [GNU GPLv3 text](https://www.gnu.org/licenses/gpl-3.0.html)
- [FSF GPL FAQ](https://www.gnu.org/licenses/gpl-faq.html)
- [Pinned WDSP upstream](https://raw.githubusercontent.com/TAPR/OpenHPSDR-wdsp/e69de50d1d702216098019013899ad87534c64e0/README.md)
- [FFTW licensing](https://www.fftw.org/faq/section1.html)
- [Codec2 FreeDV header](https://raw.githubusercontent.com/drowe67/codec2/main/src/freedv_api.h)
