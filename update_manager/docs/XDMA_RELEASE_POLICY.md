# Saturn G2 XDMA release and recovery

A build that installs cleanly still needs a separately approved G2 qualification.
Keep the previous module, its DKMS source and its boot policy until rollback has
been rehearsed. Never use a service stop, an IRQ, a count read or this readiness
check as the sole evidence that DMA memory is safe to reuse.

## Supported candidate

The hardened source requires Linux 5.18 or later. Qualify each target kernel,
architecture, configuration, symbol table, signature policy and FPGA profile.
The G2 release profile expects one 10ee:7024 function, the register device and
two C2H and two H2C channels on that same function. The driver name remains
`xdma`. Its base version alone does not uniquely identify the code.

The supported radio path uses synchronous positioned I/O. The candidate uses
private driver pages and limits a request to 4 MiB. A published transfer failure
can quarantine the whole binding, retain its DMA resources and prevent reload.
Validate every client against these limits before adoption. Do not assume support
for asynchronous, legacy zero-copy or other non-radio interfaces.

## Installation and activation

1. Record the current PCI function, binding, running GNU build ID, source version,
   selected module path, SHA-256, options, DKMS registrations and depmod rules.
   Check the current and intended boot kernels, including any initramfs copies.
   Preserve the service selection and the matching module and configuration
   together. A trial override for one kernel does not protect the next kernel.
2. Use one installation method. The managed path is
   `scripts/install-xdma-dkms.sh`. Its `--print-source-version` identifies
   the source and build recipe. An installed equivalent can be reused. The
   installer rejects an incompatible registered payload or recipe. Use a new
   version for a changed build. Keep pruning off during qualification.
   A direct trial selection requires a separately planned migration. Never
   discard the previous selection to make a verification error disappear.
3. The managed installer verifies the selected DKMS artifact and both name and
   PCI alias resolution. It preserves a locally modified options file. It
   disables the legacy manual post-install hook only after successful checks.
   A successful stage can coexist with a different loaded build. If selection
   verification fails after an install, keep acquisition stopped and restore
   the saved files and module index under a reviewed maintenance plan.
4. Direct repair with `scripts/fix-xdma.sh` is restricted to direct installs.
   Its `--stage-kernel` operation leaves the running module and services alone.
   Activation requires an authorized maintenance window, a confirmed safe
   owner shutdown, inactive P2 and Bridge services, and the broker lock. A
   failed unload stops the update. A failed file transaction attempts to
   restore only direct module files and retains a backup in `/var/tmp`.
   It never automatically restarts an owner or forces another unload.
5. Verify actual loaded and selected build IDs, binding, IRQ mode, and effective
   parameters. The standard options set completion priority 20 and the latency
   warning threshold to 5000 microseconds. The observed trial additionally
   sets `strict_completion=1 interrupt_mode=1 poll_mode=0`. Keep this separate
   option file paired with a compatible module. The Saturn validator requires
   explicit MSI when strict mode is selected. It checks the configured load
   plan. Verify effective runtime values independently.
6. Use the broker for any authorized owner start. P2 uses its readiness unit.
   A newly generated direct Bridge drop-in runs the same readiness helper
   before launching Bridge. Existing drop-ins need review during upgrade.
   A Bridge proxy in P2 mode is not a second acquisition owner. Check
   fresh receive data, counter deltas, kernel diagnostics and client continuity.
   Stop if ownership or the previous DMA lifetime remains unresolved.

## Readiness and recovery

`scripts/saturn-xdma-doctor.sh --skip-service-check --stage-only` performs a
read-only check. Do not use `--try-modprobe` during inventory. Package
`saturn-xdma-verify.sh` beside every doctor, installer and direct repair helper.
The check requires kmod, coreutils, binutils and the relevant compressor.
The read-only `xdma_state` PCI attribute exposes software admission state.
An older driver with no attribute reports unknown and can pass legacy node
checks. It cannot qualify the new state interface.

Quarantine, unresolved service shutdown, a lingering service PID, an unknown
service state or a failed rollback must stop further handoff. Preserve the
transaction record and diagnostics. Keep buffers and acquisition fenced. Do
not unbind, unload, launch a competing reader or retry service startup to clear
the fault. Require verified drain or independently qualified containment and
an authorized recovery procedure before reuse. The broker lock and transaction
record coordinate software during this boot. They provide no physical drain
guarantee.

A rollback requires matching the saved module to its original options and
depmod policy, rebuilding any affected boot indexes and checking the selected
file and PCI alias before controlled activation. Recheck the loaded build and
sole owner, then repeat the same receive qualification. An explicit DKMS
`--uninstall` removes the selected version for **all kernels**. It preserves
the options and hook policy if other registrations remain. The last removal
restores a saved legacy hook and removes only unchanged managed options.
Uninstall alone does not restore a working driver.

## Offline checks

From a clean repository root run the following unprivileged checks.

```bash
python3 tests/run-xdma-production-offline.py --sanitize
python3 tests/test-xdma-activation.py
bash tests/test-xdma-dkms-idempotency.sh
bash tests/test-saturn-radio-backend-switch.sh
bash tests/test-xdma-telemetry-ui.sh
cargo test --locked --manifest-path update_manager/rust-server/Cargo.toml xdma
```

Require a matching ARM64 kernel build, MODPOST, a no-endpoint load test and
a separate real-device qualification. Software fixtures cannot establish
PCIe payload ordering or abnormal-stop containment.
