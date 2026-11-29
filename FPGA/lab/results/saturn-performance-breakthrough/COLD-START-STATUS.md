# Direct receive trial installed on the G2

The hardened XDMA module is selected for kernel 6.18.50+rpt-rpi-v8 by a temporary trial depmod override. The original stock module and release remain on disk. The original broker, radio service configuration, boot ID and backend selection are archived under /var/lib/saturn-state/direct-trial-20261129-original. The trial profile prevents normal P2 service startup and puts the Direct Bridge behind a boot-specific ownership guard. Both services are disabled at boot. RF is inhibited in the trial service command.

The active trial profile expects an observed full power-off of both the CM4 and FPGA and a changed Linux boot ID. A reboot by itself does not establish a hardware reset. Verify the kernel release, hardened module source version and build ID, the three FPGA identity values and exclusive device ownership before starting the Direct service. Active stock and configured trial binaries must continue to match the recorded hashes.

The restore helper is for before the first trial acquisition. It refuses once the guard creates a hardware owner lease. It restores boot selection and the original broker and configuration without starting either radio service. Restore after an exercised lease requires the separately approved hardware recovery procedure.

## First hardware result

The G2 returned on a new Linux boot. The loaded module matched the installed hardened source version and build ID. The CM4 shutdown journal and the FPGA reset-state register reads are recorded in hardware-reset.json. The guarded Bridge started as the sole XDMA owner, PID 3518, with P2_app inactive.

A 20-second TCI receive smoke test measured 383,986 IQ pairs per second, 608 streamed IQ frames, 3,803 PCM messages, and 101 meter messages. Two concurrent reads of 16,384 retained IQ pairs produced identical bytes. The no-client follow-up averaged 384,002 IQ pairs per second over 60 seconds and 15.46 percent of one CPU core. Both steady-state windows had zero additional host drops, FIFO faults, or parser discontinuities.

The first steady-state snapshot already included 1,400 host-buffer drops, one header resync, and 256 continuity source discontinuities. All remained unchanged through both measurement windows. The startup loss warrants a separately measured follow-up. The trial left Bridge running receive-only.
