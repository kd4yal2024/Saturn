# Saturn Release 01 offline qualification follow-up

**Release disposition `RELEASE_BLOCKED`.** Two of nineteen gates pass. The work used isolated source checkouts, test fixtures and a disposable image overlay. The operating G2 remained outside this round.

## Exact sources and builds

The previous supplement recovered all exact RC1 installer inputs and verified all eleven isolated installer suites. It also rebuilt the driver at `0ff93661ff748c61405d8d317dc3ff9381300d75` for `6.18.50+rpt-rpi-v8`, with the updated EOP regression and separate ARM64 fixtures.

This round ran the recorded Rust 1.98.1 formatter on Bridge and Manager. Bridge formatting is `640a159dcc94d1082b2158d5e6d9b0e36704f0de` and Manager formatting is `745f08af9ce88e7f6e335498f25b4e7b14cee944`. The latter is the source identity of the new offline builds. The signed RC1 still identifies `cfc39e8e`. Dependency lockfiles and browser source match the previous source. [Provenance](evidence/provenance.txt) · [Format check](evidence/rustfmt.log)

Both adapted WDSP 2.11 archives rebuilt from the signed bundle's source and matched the original bytes. x86-64 used Ubuntu GCC 11.4. ARM64 used Debian GCC 14.2 and Debian binutils 2.44 with Cortex-A72 settings. The libraries preserve the recorded optimization split for DSP and model-data translation units. [x86-64 WDSP rebuild](evidence/wdsp-repro-x86.log) · [ARM64 WDSP rebuild](evidence/wdsp-repro-arm.log)

Two clean locked Bridge builds matched on each architecture, including an independent build with the freshly rebuilt WDSP archives. The native x86-64 release suite passed 873 tests and recorded 84 ignored cases. A separate real-WDSP Continuity Engine test passed injected stalls and exact IQ replay through both managed P2 and managed Direct adapters. The Manager suite passed 161 tests with one ignored. Both crates passed the Clippy correctness and suspicious lint gates. Broader lint warnings are recorded. [Bridge tests](evidence/formatted-native-test.log) · [Dual-backend regression](evidence/formatted-native-continuity.log) · [Manager tests](evidence/formatted-manager-test.log)

## Image and release scope

The image smoke used the saved March 22 Raspberry Pi OS G2 image's Debian 13.2 root filesystem. The QEMU machine used Cortex-A72 emulation and an isolated copy-on-write disk without a network interface or device passthrough. The Raspberry Pi kernel did not boot to a usable console on the Pi 3 machine model. A Debian `6.12.118+deb13-arm64` guest kernel booted the image's original systemd 257 and userspace. This covers the userspace runtime. The target-kernel module ABI remains covered by the separately recorded exact Raspberry Pi build and fixtures.

Both the original Bridge and the formatted ARM64 Bridge ran `--native-build-info` with glibc 2.41, FFTW 3.3.10 and the saved image's packages. The original root-executed activator fixture stopped when the test-root override was refused. The production guard is intact. The unprivileged fixture rerun passed. Across the image runs, all four selected cases passed. The immutable install ran as root. Activator guards, transactional restore and 56 configuration tests ran under the image account. Transactional restore required the jq test dependency, which was supplied from pinned Debian packages inside the fixture.

Full installed-image upgrade, uninstall, public route exposure and physical rollback remain open. The image fixture does not open radio devices. [Guest test results](evidence/image-cases.txt) · [Initial image run](evidence/g2-image-tty-guest.log) · [Restore and configuration](evidence/g2-image-restore-guest.log) · [Physical qualification plan](evidence/physical-qualification.md)

## Conditions for a release decision

Normal C2H payload visibility, abnormal DMA retirement and the historical audio incident still need their independent evidence. The physical compatibility, CM4 resources, startup, listening and endurance matrix needs an approved bench. Independent maintainer and security sign-off, license clearance and approved publisher signing remain open. [Gate ledger](evidence/gates.tsv) · [Hardware and audio evidence requirements](evidence/hardware-and-audio.md) · [Licensing](evidence/licensing.md)

The internal ZIP contains the formatted source archive, patches, isolated guest fixture inputs and evidence. The unsigned builds and guest disk remain local to the development workstation.
