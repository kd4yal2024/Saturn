#!/usr/bin/env python3
"""Copy selected driver functions into the isolated kernel fixture."""

from pathlib import Path
import runpy
import sys

output = Path(sys.argv[1])
suite = Path(__file__).resolve().parents[1] / "test-xdma-hardening-offline.py"
function = runpy.run_path(str(suite))["function"]
for file, names in {
    "ring": ("libxdma.c", "transfer_desc_reserve", "transfer_desc_release_locked"),
    "irq": ("libxdma.c", "engine_interrupts_rearm"),
    "poll": ("xdma_thread.c", "xdma_thread_wake_engine", "xdma_thread_remove_work"),
    "pages": ("cdev_sgdma.c", "char_sgdma_unmap_user_buf",
              "char_sgdma_map_user_buf_to_sgl"),
}.items():
    source, *functions = names
    (output / f"{file}.inc").write_text(
        "\n\n".join(function(source, name) for name in functions) + "\n"
    )
