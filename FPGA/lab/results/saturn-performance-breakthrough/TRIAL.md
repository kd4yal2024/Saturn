# Isolated G2 performance trial and rollback

**Review package. Receive-only. HARDWARE_RETIREMENT_UNVERIFIED.**

| Arm | Independently verified loaded driver | Bridge receive selection |
|---|---|---|
| A | Stock DD915703FEAEE9AB2B0FAE7 | SATURN_BRIDGE_TX_OWNER=legacy |
| B | Hardened 4745E576BDC5683B877F5CE | SATURN_BRIDGE_TX_OWNER=legacy |
| C | Stock DD915703FEAEE9AB2B0FAE7 | SATURN_BRIDGE_TX_OWNER=shared |
| D | Hardened 4745E576BDC5683B877F5CE | SATURN_BRIDGE_TX_OWNER=shared |

Use the 44df99a9 Bridge, kernel 6.18.50+rpt-rpi-v8 and FPGA 1.31.002 build 0x53460004. Start with DDC6/ADC0, 384 kcomplex/s, 4 KiB minimum read, 500 µs maximum RX polling interval. Use SATURN_BRIDGE_RADIO_BACKEND=xdma, SATURN_REMOTE_TX_RF_ENABLED=0 and SATURN_PS_MANAGED_RF_PERMITTED=0. Start with SATP and RXC1 disabled. Treat an enabled variant as a distinct measured workload. Pin signal and frequency, receive filters and AGC, NR mode, display contract, client roles, audio codec and playout, CPU policy, firmware and network path. Record the running binary digest, loaded module identity and service invocation for every arm.

Every physical arm requires separate approval, a verified boot boundary and an exclusive reservation through the established guard. Do not seed boot or recovery receipts from this bundle. Driver artifacts are identified inputs for separately approved boot media. Never hot-load or unload a driver, force a timeout, reset PCIe, flash firmware or automatically hand off the device during this trial.

After the initial A/D checks, collect paired samples with identical settings. Record repeat count and variance. Capture from process start to first IQ, display and audible audio. The startup criterion requires reference reproduction and 20 comparable physical candidate starts with zero startup host-buffer drops. Profile the exact intended display settings with NR5 and NR6 independently. Record queue age, net and scheduler timing, thermal and memory data and audible gap lengths with time-aligned observations. Use saturn-perf-capture-arm.py to validate loaded driver identity, exact executable hash, processing path and stable RX telemetry. It records the same process and thread data for either Direct path. The shared Direct acquisition study also retains window histogram buckets. Legacy exports lifetime percentile bounds and interval fields. Keep those scopes visible when comparing results. Preserve the raw data, including archived IQ range checks and first-drop provenance.

For P2, approve P2_app as sole hardware owner and test managed/legacy Bridge, Thetis and piHPSDR Protocol 2 clients individually. For standalone piHPSDR Direct, use the existing guard launcher and existing GUI binary in its own profile. Check native discovery, RX, tuning, antenna and speaker path and on-disk microphone and IQ endpoints. Live device-path TX and RF qualification require a separate approved protocol.

## Rollback

Preserve and verify the known-good boot image, module selection, Bridge, P2_app and WDSP binaries, libraries, service and radio configuration, active lease, and piHPSDR executable and preferences. Restore the known-good image or equivalent only through the independently qualified recovery procedure for the actual condition. Before opening any XDMA nodes after recovery, verify kernel, driver, FPGA, lease and exclusive owner.

On unexpected exit, timeout, removal or ambiguous state, capture evidence and keep the device fenced. Ordinary process exit and a changed boot ID alone do not prove retirement. The pre-acquisition restore helper only applies before the guard records an owner lease. Leave the device unavailable for reassignment when a qualified recovery procedure is absent. Existing device permissions and the piHPSDR settings are part of rollback verification.
