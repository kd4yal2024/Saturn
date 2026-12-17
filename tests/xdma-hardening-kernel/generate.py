#!/usr/bin/env python3
"""Copy selected driver functions into the isolated kernel fixture."""

from pathlib import Path
import runpy
import sys

output = Path(sys.argv[1])
suite = Path(__file__).resolve().parents[1] / "test-xdma-hardening-offline.py"
function = runpy.run_path(str(suite))["function"]
for file, names in {
    "state": ("xdma_mod.c", "xdma_state_show"),
    "ring": ("libxdma.c", "transfer_desc_reserve", "transfer_desc_release_locked"),
    "irq": ("libxdma.c", "engine_interrupts_rearm"),
    "eop": ("libxdma.c", "engine_service_final_transfer"),
    "poll": ("xdma_thread.c", "xdma_thread_wake_engine", "xdma_thread_remove_work"),
    "pages": ("cdev_sgdma.c", "char_sgdma_free_dma_buf",
              "char_sgdma_alloc_dma_buf"),
}.items():
    source, *functions = names
    (output / f"{file}.inc").write_text(
        "\n\n".join(function(source, name) for name in functions) + "\n"
    )
