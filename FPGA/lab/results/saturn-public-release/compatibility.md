# Compatibility scope

| Configuration | Offline coverage | Open physical or integration proof |
|---|---|---|
| Managed P2 | Native loopback, lifecycle, audio, display and replay | Actual P2_app radio with supported external network clients |
| Legacy P2 | Native 48/96 kHz loopback and audio | Thetis and piHPSDR network compatibility |
| P2_app | Native lease, protocol, C sanitizer and fuzz fixtures | Actual peer and single-owner profile |
| Managed Direct | File-backed native release adapter, exact replay and display/audio. Earlier authorized G2 boot provided short readiness evidence. | Physical listening, resource, endurance and XDMA safety |
| Legacy Direct | Native replay, RX state and faults | Physical ABI on supported CM4 image |
| piHPSDR Direct | Original native XDMA path and mocked owner conflict coverage | Separate boot and original register/codec/discovery/receiver behavior |
| Remote web | Native Opus Worklet replay and production bundle tests | Real audio device and supported browser listening including Safari/iOS |
| Install and recovery | Isolated staging roots and fake service lifecycle | Full genuine image install/uninstall and safe post-acquisition rollback |

The ARM64 binary requires the AArch64 loader, glibc 2.39 or newer, libfftw3.so.3 and libgcc_s.so.1. Optional FreeDV and Opus use compatible system libraries. Cortex-A72 emulation exercised a clean Debian 13 glibc 2.41 runtime subset and native-info. This verifies the loader and linked WDSP identity within that userspace.

For a later authorized P2 trial use P2_app as the hardware owner and one controller. For Direct verify the loaded module, FPGA identity and authorized boot record. Confirm a fresh receive heartbeat, PID and active lease. For audible gaps export browser recorder and host trace with clock offsets and counters. Preserve the trace and journal before any process change. A quarantined lease requires qualified recovery.

Stage versioned files, verify the SHA-256 catalog and approved signature, and snapshot the current release and operator settings. Physical installation, restart and rollback use the existing authorized owner-admission and recovery procedures. See the [continuity runbook](../../saturn-continuity-01/README.md), [trial record](../saturn-performance-02/TRIAL.md) and [physical qualification](physical-qualification.md).
