#!/usr/bin/env python3
"""Source-coupled contracts and native checks for offline XDMA hardening."""

import os
from pathlib import Path
import re
import shlex
import subprocess
import tempfile
import unittest

ROOT = Path(os.environ.get("XDMA_TEST_ROOT", Path(__file__).resolve().parents[1]))
DRIVER = ROOT / "linuxdriver" / "xdma"


def function(file, name):
    source = (DRIVER / file).read_text()
    start = re.search(rf"^\w[^;\n]*\b{name}\([^;]*?\n\{{", source, re.M)
    if start is None:
        raise AssertionError(f"{name} definition missing")
    end = source.index("\n}", start.end())
    return source[start.start():end + 2]


def native(code):
    with tempfile.TemporaryDirectory() as path:
        source = Path(path) / "test.c"
        binary = Path(path) / "test"
        source.write_text(code)
        subprocess.run(
            [*shlex.split(os.environ.get("CC", "cc")), "-std=gnu11",
             "-Wall", "-Wextra", "-Werror", "-pthread",
             *shlex.split(os.environ.get("XDMA_TEST_CFLAGS", "")),
             str(source), "-o", str(binary)],
            check=True,
        )
        subprocess.run([str(binary)], check=True)


class Hardening(unittest.TestCase):
    def test_descriptor_queue_rejection(self):
        submit = function("libxdma.c", "xdma_xfer_submit")
        start = submit.index("rv = transfer_queue(engine, xfer)")
        fail = submit[start:submit.index("goto unmap_sgl;", start)]
        self.assertIn("transfer_desc_release(engine, xfer, true)", fail)
        self.assertLess(fail.index("transfer_desc_release"), fail.index("mutex_unlock"))
        self.assertNotIn("engine->desc_used -=", submit)

    def test_descriptor_publication_boundary(self):
        start = function("libxdma.c", "engine_start")
        self.assertNotIn("return NULL", start[start.index("engine_start_mode_config(engine);"):])
        self.assertIn("Ordered MMIO publishes", start)

    def test_descriptor_ring(self):
        reserve = function("libxdma.c", "transfer_desc_reserve")
        release = function("libxdma.c", "transfer_desc_release_locked")
        native(r"""
#include <assert.h>
#include <errno.h>
#include <stdbool.h>
#include <pthread.h>
#include <string.h>
#define XDMA_TRANSFER_MAX_DESC 8
#define lockdep_assert_held(lock) ((void)(lock))
#define WARN_ON_ONCE(condition) (condition)
#define min_t(type, a, b) ((type)(a) < (type)(b) ? (type)(a) : (type)(b))
#define min(a, b) ((a) < (b) ? (a) : (b))
struct xdma_engine { int lock, desc_idx, desc_used; void *xdma_perf; };
struct xdma_transfer { int desc_num, desc_index; bool desc_reserved; };
""" + reserve + "\n" + release + r"""
static pthread_mutex_t lock = PTHREAD_MUTEX_INITIALIZER;
static pthread_barrier_t barrier;
static struct xdma_engine engine;
static struct xdma_transfer attempts[2];
static int results[2];
static void *attempt(void *arg)
{
    unsigned int choice = *(unsigned int *)arg;
    pthread_barrier_wait(&barrier);
    pthread_mutex_lock(&lock);
    results[choice] = transfer_desc_reserve(&engine, &attempts[choice], 2);
    pthread_mutex_unlock(&lock);
    return NULL;
}
int main(void)
{
    struct xdma_transfer transfer = {0}, second = {0};
    pthread_t threads[2];
    unsigned int choices[] = {0, 1};
    assert(transfer_desc_reserve(&engine, &transfer, 0) == -EINVAL);
    assert(transfer_desc_reserve(&engine, &transfer, 8) == 8);
    assert(engine.desc_used == 8 && engine.desc_idx == 0);
    assert(transfer_desc_reserve(&engine, &second, 1) == -EBUSY);
    transfer_desc_release_locked(&engine, &transfer, false);
    transfer_desc_release_locked(&engine, &transfer, false);
    assert(engine.desc_used == 0);
    assert(transfer_desc_reserve(&engine, &transfer, 7) == 7);
    transfer_desc_release_locked(&engine, &transfer, false);
    assert(engine.desc_idx == 7);
    assert(transfer_desc_reserve(&engine, &transfer, 8) == 1);
    assert(transfer.desc_index == 7 && engine.desc_idx == 0);
    transfer_desc_release_locked(&engine, &transfer, true);
    assert(engine.desc_idx == 7 && engine.desc_used == 0);
    assert(transfer_desc_reserve(&engine, &transfer, 1) == 1);
    transfer_desc_release_locked(&engine, &transfer, false);
    engine.xdma_perf = &engine;
    assert(transfer_desc_reserve(&engine, &transfer, 1) == -EBUSY);
    engine.xdma_perf = NULL;
    assert(pthread_barrier_init(&barrier, NULL, 2) == 0);
    for (int i = 0; i < 2; ++i)
        assert(pthread_create(&threads[i], NULL, attempt, &choices[i]) == 0);
    for (int i = 0; i < 2; ++i)
        assert(pthread_join(threads[i], NULL) == 0);
    assert((results[0] == 2 && results[1] == -EBUSY) ||
           (results[1] == 2 && results[0] == -EBUSY));
    assert(pthread_barrier_destroy(&barrier) == 0);
    return 0;
}
""")


if __name__ == "__main__":
    unittest.main(verbosity=2)
