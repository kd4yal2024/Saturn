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
    start = re.search(rf"^\w[^;\n]*(?:\n[ \t]*)?\b{name}\([^;]*?\n\{{", source, re.M)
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


    def test_synchronous_mapping_owner(self):
        submit = function("libxdma.c", "xdma_xfer_submit")
        self.assertIn("if (mapped)", submit)
        self.assertEqual(submit.count("dma_unmap_sg("), 1)
        self.assertIn("sgt->orig_nents, dir", submit)
        self.assertNotIn("XFER_FLAG_NEED_UNMAP", submit)

    def test_page_acquisition_cleanup(self):
        cleanup = function("cdev_sgdma.c", "char_sgdma_unmap_user_buf")
        prepare = function("cdev_sgdma.c", "char_sgdma_map_user_buf_to_sgl")
        native(r"""
#include <assert.h>
#include <stdbool.h>
#include <errno.h>
#include <limits.h>
#include <stdlib.h>
#include <string.h>
#define __user
#define GFP_KERNEL 0
#define PAGE_SHIFT 12
#define PAGE_SIZE (1UL << PAGE_SHIFT)
#define PAGE_MASK (~(PAGE_SIZE - 1))
#define FOLL_WRITE 1
#define pr_err(...) ((void)0)
#define pr_info(...) ((void)0)
#define offset_in_page(buffer) ((unsigned long)(buffer) & (PAGE_SIZE - 1))
#define check_add_overflow(a, b, c) __builtin_add_overflow(a, b, c)
#define min_t(type, a, b) ((type)(a) < (type)(b) ? (type)(a) : (type)(b))
struct page { unsigned int held, dirty; };
struct scatterlist { struct page *page; };
struct sg_table { struct scatterlist *sgl; };
struct xdma_io_cb {
    struct page **pages;
    struct sg_table sgt;
    unsigned int pages_nr;
    void *buf;
    unsigned long len;
};
static struct page pages[4];
static unsigned int tables, arrays, flushes;
static int sg_error, array_error, acquired, duplicate;
static int sg_alloc_table(struct sg_table *table, unsigned int count, int flags)
{
    (void)flags;
    if (sg_error) return -ENOMEM;
    table->sgl = calloc(count, sizeof(*table->sgl));
    assert(table->sgl);
    ++tables;
    return 0;
}
static void sg_free_table(struct sg_table *table)
{
    if (table->sgl) {
        assert(tables-- == 1);
        free(table->sgl);
        table->sgl = NULL;
    }
}
static void *kcalloc(size_t count, size_t size, int flags)
{
    (void)flags;
    if (array_error) return NULL;
    ++arrays;
    return calloc(count, size);
}
static void kfree(void *ptr)
{
    if (ptr) {
        assert(arrays-- == 1);
        free(ptr);
    }
}
static int get_user_pages_fast(unsigned long start, int count, int flags,
                               struct page **result)
{
    (void)start; (void)count; (void)flags;
    for (int i = 0; i < acquired; ++i) {
        result[i] = &pages[duplicate ? 0 : i];
        ++result[i]->held;
    }
    return acquired;
}
static void put_page(struct page *page) { assert(page->held-- > 0); }
static void set_page_dirty_lock(struct page *page) { ++page->dirty; }
static void flush_dcache_page(struct page *page) { assert(page->held); ++flushes; }
static struct scatterlist *sg_next(struct scatterlist *sg) { return sg + 1; }
static void sg_set_page(struct scatterlist *sg, struct page *page,
                        unsigned int size, unsigned int offset)
{
    assert(size && offset + size <= PAGE_SIZE);
    sg->page = page;
}
""" + cleanup + "\n" + prepare + r"""
int main(void)
{
    struct xdma_io_cb request = { .buf = (void *)0x1000, .len = PAGE_SIZE * 2 };
    const int expected[] = { -ENOMEM, -ENOMEM, -EFAULT, -EFAULT, -EFAULT, -EFAULT, 0 };
    for (unsigned int i = 0; i < sizeof(expected) / sizeof(expected[0]); ++i) {
        sg_error = i == 0;
        array_error = i == 1;
        acquired = i == 2 ? -EFAULT : i == 3 ? 0 : i == 4 ? 1 : 2;
        duplicate = i == 5;
        assert(char_sgdma_map_user_buf_to_sgl(&request, false) == expected[i]);
        if (expected[i] == 0) {
            assert(request.pages_nr == 2 && flushes == 2);
            char_sgdma_unmap_user_buf(&request, false);
            assert(pages[0].dirty == 1 && pages[1].dirty == 1);
        }
        assert(!request.pages && !request.pages_nr && !request.sgt.sgl);
        char_sgdma_unmap_user_buf(&request, false);
        assert(!tables && !arrays && !pages[0].held && !pages[1].held);
    }
    request.len = 0;
    assert(char_sgdma_map_user_buf_to_sgl(&request, true) == -EINVAL);
    request.buf = (void *)0x1001;
    request.len = ULONG_MAX;
    assert(char_sgdma_map_user_buf_to_sgl(&request, true) == -EINVAL);
    return 0;
}
""")



    def test_partial_probe_unwind(self):
        probe = function("libxdma.c", "xdma_device_open")
        self.assertRegex(probe, r"probe_engines\(xdev\);\n\s*if \(rv\)\n\s*goto err_engines;")
        self.assertLess(probe.index("remove_engines(xdev)"), probe.index("unmap_bars(xdev"))
        self.assertLess(probe.index("irq_setup(xdev"), probe.index("pci_set_master(pdev)"))

    def test_character_probe_ownership(self):
        create = function("xdma_cdev.c", "create_xcdev")
        destroy = function("xdma_cdev.c", "xpdev_destroy_interfaces")
        driver_probe = function("xdma_mod.c", "probe_one")
        char_open = function("xdma_cdev.c", "char_open")
        self.assertIn("cdev_set_parent", create)
        self.assertLess(create.index("cdev_add("), create.index("xcdev->registered = true"))
        self.assertNotIn("unregister_chrdev_region", create)
        self.assertNotIn("xpdev_flag_test", destroy)
        self.assertIn("xpdev->major = 0", destroy)
        self.assertIn("smp_load_acquire", char_open)
        self.assertLess(driver_probe.index("xpdev_create_interfaces"), driver_probe.index("smp_store_release"))


    def test_interrupt_mask(self):
        probe = function("xdma_mod.c", "probe_one")
        self.assertIn("xdma_user_irq_mask(xpdev->user_max)", probe)
        mask = function("xdma_mod.c", "xdma_user_irq_mask")
        native(r"""
#include <assert.h>
#include <stdint.h>
#include <limits.h>
typedef uint32_t u32;
#define U32_MAX UINT32_MAX
""" + mask + r"""
int main(void)
{
    assert(xdma_user_irq_mask(-1) == 0);
    for (int count = 0; count <= 32; ++count)
        assert(xdma_user_irq_mask(count) == (UINT64_C(1) << count) - 1);
    assert(xdma_user_irq_mask(33) == 0);
    assert(xdma_user_irq_mask(INT_MAX) == 0);
    return 0;
}
""")


    def test_descriptor_length_contract(self):
        allocate = function("libxdma.c", "xdma_request_alloc")
        init = function("libxdma.c", "xdma_init_request")
        source = (DRIVER / "libxdma.c").read_text()
        self.assertIn("module_param_cb(desc_blen_max, &desc_blen_ops, &desc_blen_max, 0444)", source)
        self.assertEqual(init.count("desc_blen_max"), 1)
        self.assertIn("struct_size", allocate)
        self.assertLess(init.index("check_add_overflow(count"), init.index("xdma_request_alloc(count)"))

    def test_descriptor_length_boundaries(self):
        check = function("libxdma.c", "desc_blen_validate")
        count = function("libxdma.c", "transfer_desc_count")
        native(r"""
#include <assert.h>
#include <errno.h>
#include <limits.h>
#define XDMA_DESC_BLEN_MAX ((1U << 28) - 1)
""" + check + "\n" + count + r"""
int main(void)
{
    unsigned int limit = XDMA_DESC_BLEN_MAX;
    assert(desc_blen_validate(0) == -EINVAL);
    assert(desc_blen_validate(1) == 0);
    assert(desc_blen_validate(limit) == 0);
    assert(desc_blen_validate(limit + 1) == -EINVAL);
    assert(desc_blen_validate(UINT_MAX) == -EINVAL);
    assert(transfer_desc_count(0, limit) == 0);
    assert(transfer_desc_count(limit, limit) == 1);
    assert(transfer_desc_count(limit + 1, limit) == 2);
    assert(transfer_desc_count(UINT_MAX, limit) == 17);
    assert(transfer_desc_count(UINT_MAX, 1) == UINT_MAX);
    return 0;
}
""")


    def test_irq_offline_synchronization(self):
        service = function("libxdma.c", "engine_service_run")
        quiesce = function("libxdma.c", "xdma_device_quiesce_irqs")
        online = function("libxdma.c", "xdma_device_online")
        submit = function("libxdma.c", "transfer_queue")
        self.assertLess(service.index("engine_service(engine"), service.index("engine_interrupts_rearm(engine"))
        self.assertLess(quiesce.index("XDEV_FLAG_OFFLINE"), quiesce.index("channel_interrupts_disable"))
        self.assertLess(quiesce.index("irq_teardown"), quiesce.index("completion_service_lock"))
        self.assertLess(quiesce.index("irq_teardown"), quiesce.index("cancel_work_sync"))
        self.assertLess(online.index("recovery_required"), online.index("irq_setup"))
        self.assertLess(online.index("irq_setup"), online.index("xdma_device_flag_clear"))
        self.assertLess(submit.index("spin_lock_irqsave"), submit.index("XDEV_FLAG_OFFLINE"))

    def test_irq_rearm_decision(self):
        rearm = function("libxdma.c", "engine_interrupts_rearm")
        native(r"""
#include <assert.h>
#include <pthread.h>
#include <stdbool.h>
#define XDEV_FLAG_OFFLINE 1
#define ENGINE_SHUTDOWN_REQUEST 1
#define write_register(value, addr, off) record_write(value, addr)
#define lockdep_assert_held(lock) ((void)(lock))
#define spin_lock(lock) pthread_mutex_lock(lock)
#define spin_unlock(lock) pthread_mutex_unlock(lock)
struct xdma_dev { pthread_mutex_t lock; int flags, msix_enabled, writes; };
struct registers { int interrupt_enable_mask_w1s; };
struct xdma_engine {
    int lock, shutdown, interrupt_enable_mask_value, irq_bitmask;
    struct xdma_dev *xdev;
    struct registers *regs;
};
static void record_write(int value, int *addr) { *addr += value; }
static void channel_interrupts_enable(struct xdma_dev *device, int mask)
{
    device->writes += mask;
}
""" + rearm + r"""
int main(void)
{
    struct xdma_dev device = { .lock = PTHREAD_MUTEX_INITIALIZER };
    struct registers a = {0}, b = {0};
    struct xdma_engine first = { .xdev = &device, .regs = &a,
                                 .irq_bitmask = 1, .interrupt_enable_mask_value = 1 };
    struct xdma_engine second = { .xdev = &device, .regs = &b,
                                  .irq_bitmask = 2, .interrupt_enable_mask_value = 1 };
    for (int msix = 0; msix <= 1; ++msix) {
        device.msix_enabled = msix;
        device.flags = 0;
        device.writes = 0;
        first.shutdown = ENGINE_SHUTDOWN_REQUEST;
        engine_interrupts_rearm(&first);
        engine_interrupts_rearm(&second);
        assert(device.writes == (msix ? 0 : 2));
        assert(a.interrupt_enable_mask_w1s == 0);
        assert(b.interrupt_enable_mask_w1s == msix);
        device.flags = XDEV_FLAG_OFFLINE;
        first.shutdown = 0;
        engine_interrupts_rearm(&first);
        engine_interrupts_rearm(&second);
        assert(device.writes == (msix ? 0 : 2));
        assert(a.interrupt_enable_mask_w1s == 0);
        assert(b.interrupt_enable_mask_w1s == msix);
    }
    pthread_mutex_destroy(&device.lock);
    return 0;
}
""")


    def test_poll_worker_lifetime(self):
        wake = function("xdma_thread.c", "xdma_thread_wake_engine")
        remove = function("xdma_thread.c", "xdma_thread_remove_work")
        main = function("xdma_thread.c", "xthread_main")
        submit = function("libxdma.c", "xdma_xfer_submit")
        self.assertLess(wake.index("spin_lock_irqsave"), wake.index("thread = engine->cmplthp"))
        self.assertLess(remove.index("WRITE_ONCE(engine->cmplthp, NULL)"), remove.index("mutex_lock"))
        self.assertIn("mutex_lock(&thp->work_lock)", main)
        self.assertIn("atomic_xchg(&thp->scheduled, 0)", main)
        self.assertIn("xdma_thread_wake_engine(engine)", submit)
        self.assertNotIn("engine->cmplthp", submit)


    def test_irq_registration_unwind(self):
        setup = function("libxdma.c", "irq_setup")
        self.assertIn("irq_teardown(xdev);", setup)
        self.assertLess(setup.index("irq_msix_user_setup"), setup.index("prog_irq_msix_channel"))
        request = function("libxdma.c", "irq_msix_request")
        release = function("libxdma.c", "irq_msix_release")
        native(r"""
#include <assert.h>
#include <errno.h>
#include <stdbool.h>
#include <stddef.h>
#define KERNEL_VERSION(a,b,c) ((a) * 100 + (b))
#define LINUX_VERSION_CODE KERNEL_VERSION(6,18,50)
typedef int (*irq_handler_t)(int, void *);
struct xdma_dev { void *pdev; const char *mod_name; };
static unsigned int held, freed;
static int reject;
static int pci_irq_vector(void *pdev, int index)
{
    (void)pdev;
    return index < 0 ? -EINVAL : index;
}
static int request_irq(int irq, irq_handler_t handler, unsigned int flags,
                       const char *name, void *context)
{
    (void)handler; (void)flags; (void)name; (void)context;
    if (irq == reject) return -EBUSY;
    assert(!(held & (1U << irq)));
    held |= 1U << irq;
    return 0;
}
static void free_irq(int irq, void *context)
{
    (void)context;
    assert(held & (1U << irq));
    held &= ~(1U << irq);
    ++freed;
}
""" + request + "\n" + release + r"""
int main(void)
{
    struct xdma_dev device = {0};
    enum { CHANNELS = 4, VECTORS = 7 };
    for (reject = 0; reject <= VECTORS; ++reject) {
        int lines[VECTORS];
        for (int index = 0; index < VECTORS; ++index)
            lines[index] = -1;
        assert(irq_msix_request(&device, -1, NULL, &device, &lines[0]) == -EINVAL);
        for (int index = 0; index < VECTORS; ++index) {
            int err = irq_msix_request(&device, index, NULL, &device, &lines[index]);
            if (err) {
                assert(index == reject);
                assert(lines[index] == -1);
                break;
            }
        }
        freed = 0;
        for (int index = 0; index < CHANNELS; ++index)
            irq_msix_release(&lines[index], &device);
        for (int index = CHANNELS; index < VECTORS; ++index)
            irq_msix_release(&lines[index], &device);
        for (int index = 0; index < VECTORS; ++index)
            irq_msix_release(&lines[index], &device);
        assert(!held && freed == (unsigned int)reject);
    }
    return 0;
}
""")


    def test_performance_counter_vectors(self):
        counter = function("libxdma.c", "build_u64")
        native(r"""
#include <assert.h>
#include <stdint.h>
typedef uint32_t u32;
typedef uint64_t u64;
""" + counter + r"""
int main(void)
{
    assert(build_u64(0, 0) == 0);
    assert(build_u64(0x10000000, 0) == UINT64_C(0x1000000000000000));
    assert(build_u64(0x80000000, 0x98765432) == UINT64_C(0x8000000098765432));
    assert(build_u64(UINT32_MAX, UINT32_MAX) == UINT64_MAX);
    return 0;
}
""")

    def test_bar_unwind_and_dma_masks(self):
        bars = function("libxdma.c", "map_bars")
        self.assertRegex(bars, r'pr_err\("Failed to identify bars\\n"\);\n\s*goto fail;')
        masks = function("libxdma.c", "set_dma_mask")
        native(r"""
#include <assert.h>
#include <errno.h>
#include <stdint.h>
#include <stdbool.h>
#define DMA_BIT_MASK(bits) ((bits) == 64 ? UINT64_MAX : UINT32_MAX)
#define pr_err(...) ((void)0)
struct device { bool stream64, stream32, coherent64, coherent32; };
struct pci_dev { struct device dev; };
static int dma_set_mask(struct device *dev, uint64_t mask)
{
    bool ok = mask == UINT64_MAX ? dev->stream64 : dev->stream32;
    return ok ? 0 : -EIO;
}
static int dma_set_coherent_mask(struct device *dev, uint64_t mask)
{
    bool ok = mask == UINT64_MAX ? dev->coherent64 : dev->coherent32;
    return ok ? 0 : -EIO;
}
""" + masks + r"""
int main(void)
{
    struct pci_dev device = { .dev = { true, true, true, true } };
    assert(set_dma_mask(&device) == 0);
    device.dev.coherent64 = false;
    assert(set_dma_mask(&device) == 0);
    device.dev.stream64 = false;
    assert(set_dma_mask(&device) == 0);
    device.dev.coherent32 = false;
    assert(set_dma_mask(&device) == -EINVAL);
    device.dev.stream64 = true;
    assert(set_dma_mask(&device) == -EINVAL);
    return 0;
}
""")

    def test_no_unused_shared_irq_counter(self):
        self.assertNotIn("irq_count++", (DRIVER / "libxdma.c").read_text())
        self.assertNotRegex((DRIVER / "libxdma.h").read_text(), r"int irq_count;")


    def test_mapped_bar_limits(self):
        ctrl = function("cdev_ctrl.c", "ctrl_bar_range_valid")
        mmap = function("cdev_ctrl.c", "bridge_mmap")
        bars = function("libxdma.c", "map_bars")
        self.assertIn("min_t(resource_size_t, INT_MAX", ctrl)
        self.assertLess(mmap.index("vma->vm_pgoff >"), mmap.index("vma->vm_pgoff <<"))
        self.assertLess(mmap.index("check_add_overflow"), mmap.index("io_remap_pfn_range"))
        self.assertIn("rv < (int)XDMA_BAR_SIZE || !is_config_bar", bars)


    def test_partial_probe_failure_execution(self):
        probe = function("libxdma.c", "xdma_device_open")
        native(r"""
#include <assert.h>
#include <errno.h>
#include <stdint.h>
#include <stdlib.h>
#include <stdbool.h>
typedef uint32_t u32;
#define MAX_USER_IRQ 16
#define XDMA_CHANNEL_NUM_MAX 4
#define XDEV_FLAG_OFFLINE 1
#define PCI_EXP_DEVCTL_RELAX_EN 1
#define PCI_EXP_DEVCTL_EXT_TAG 2
#define pr_info(...) ((void)0)
#define dbg_init(...) ((void)0)
enum stage { WORKER, LIST, ENABLE, REGIONS, BARS, MASK, ENGINE0, ENGINE1,
             VECTORS, IRQ, READY };
struct pci_dev { int unused; };
struct xdma_dev {
    const char *mod_name;
    int user_max, h2c_channel_max, c2h_channel_max, got_regions, engines;
    int regions_in_use;
    void *completion_task, *completion_wq;
};
static enum stage fault;
static unsigned int owns;
static unsigned int poll_mode;
static int acquire(enum stage stage)
{
    if (stage == fault) return -ENOMEM;
    assert(!(owns & (1U << stage)));
    owns |= 1U << stage;
    return 0;
}
static void release(enum stage stage)
{
    assert(owns & (1U << stage));
    owns &= ~(1U << stage);
}
static struct xdma_dev *alloc_dev_instance(struct pci_dev *pdev)
{
    struct xdma_dev *device;
    if (acquire(WORKER)) return NULL;
    device = calloc(1, sizeof(*device));
    assert(device);
    device->completion_task = device;
    (void)pdev;
    return device;
}
static void kthread_stop(void *task) { assert(task); release(WORKER); }
static void destroy_workqueue(void *wq) { assert(!wq); }
#define xdma_device_flag_set(xdev, flags) ((void)(xdev))
#define xdma_device_flag_clear(xdev, flags) ((void)(xdev))
#define xdev_list_add(xdev) acquire(LIST)
#define pci_enable_device(pdev) acquire(ENABLE)
#define pci_check_intr_pend(pdev) ((void)(pdev))
#define pci_enable_capability(pdev, cap) ((void)(cap))
#define pcie_set_readrq(pdev, size) (0)
#define pci_set_master(pdev) ((void)(pdev))
static int request_regions(struct xdma_dev *device, struct pci_dev *pdev)
{
    int result = acquire(REGIONS);
    device->got_regions = !result;
    (void)pdev;
    return result;
}
#define map_bars(xdev, pdev) acquire(BARS)
#define set_dma_mask(pdev) ((fault == MASK) ? -EIO : 0)
#define check_nonzero_interrupt_status(xdev) ((void)(xdev))
#define channel_interrupts_disable(xdev, mask) ((void)(mask))
#define user_interrupts_disable(xdev, mask) ((void)(mask))
#define read_interrupts(xdev) ((void)(xdev))
static int probe_engines(struct xdma_dev *device)
{
    if (acquire(ENGINE0)) return -ENOMEM;
    device->engines++;
    if (acquire(ENGINE1)) return -ENOMEM;
    device->engines++;
    return 0;
}
#define enable_msi_msix(xdev, pdev) acquire(VECTORS)
#define irq_setup(xdev, pdev) acquire(IRQ)
#define channel_interrupts_enable(xdev, mask) ((void)(mask))
#define disable_msi_msix(xdev, pdev) release(VECTORS)
static void remove_engines(struct xdma_dev *device)
{
    while (device->engines)
        release(ENGINE0 + --device->engines);
}
#define unmap_bars(xdev, pdev) release(BARS)
#define pci_release_regions(pdev) release(REGIONS)
#define pci_disable_device(pdev) release(ENABLE)
#define xdev_list_remove(xdev) release(LIST)
static void kfree(struct xdma_dev *device)
{
    assert(!device->engines && !device->completion_task);
    free(device);
}
""" + probe + r"""
int main(void)
{
    struct pci_dev pdev = {0};
    int user = 1, h2c = 2, c2h = 1;
    for (unsigned int attempt = 0; attempt < 2; ++attempt) {
        for (fault = WORKER; fault < READY; ++fault) {
            assert(!xdma_device_open("xdma-fixture", &pdev, &user, &h2c, &c2h));
            assert(!owns);
        }
        struct xdma_dev *device = xdma_device_open("xdma", &pdev, &user, &h2c, &c2h);
        assert(device && device->engines == 2);
        release(IRQ);
        release(VECTORS);
        remove_engines(device);
        release(BARS);
        release(REGIONS);
        release(ENABLE);
        release(LIST);
        kthread_stop(device->completion_task);
        device->completion_task = NULL;
        kfree(device);
        assert(!owns);
    }
    return 0;
}
""")

    def test_partial_character_device_teardown_execution(self):
        remove = function("xdma_cdev.c", "destroy_xcdev")
        remove_all = function("xdma_cdev.c", "xpdev_destroy_interfaces")
        native(r"""
#include <assert.h>
#include <stdbool.h>
#include <stddef.h>
#define MKDEV(major, minor) (major)
#define XDMA_MINOR_BASE 0
#define XDMA_MINOR_COUNT 255
#define smp_store_release(ptr, value) (*(ptr) = (value))
struct cdev { bool owned; };
struct xdma_cdev { bool registered; void *sys_device; struct cdev cdev; int cdevno; };
struct xdma_pci_dev {
    int h2c_channel_max, c2h_channel_max, user_max, major;
    bool interfaces_ready;
    struct xdma_cdev sgdma_h2c_cdev[2], bypass_h2c_cdev[2];
    struct xdma_cdev sgdma_c2h_cdev[2], bypass_c2h_cdev[2], events_cdev[2];
    struct xdma_cdev ctrl_cdev, user_cdev, xvc_cdev, bypass_cdev_base;
};
static void *g_xdma_class;
static unsigned int deleted, sys_removed, regions;
static void device_destroy(void *class, int number)
{
    (void)class; (void)number; ++sys_removed;
}
static void cdev_del(struct cdev *dev) { assert(dev->owned); dev->owned = false; ++deleted; }
static void unregister_chrdev_region(int dev, int count)
{
    assert(dev == 240 && count == XDMA_MINOR_COUNT);
    ++regions;
}
""" + remove + "\n" + remove_all + r"""
int main(void)
{
    for (unsigned int accepted = 0; accepted <= 14; ++accepted) {
        struct xdma_pci_dev device = {
            .h2c_channel_max = 2, .c2h_channel_max = 2, .user_max = 2,
            .major = 240, .interfaces_ready = true
        };
        struct xdma_cdev *nodes[] = {
            &device.ctrl_cdev, &device.events_cdev[0], &device.events_cdev[1],
            &device.sgdma_h2c_cdev[0], &device.sgdma_h2c_cdev[1],
            &device.sgdma_c2h_cdev[0], &device.sgdma_c2h_cdev[1],
            &device.bypass_h2c_cdev[0], &device.bypass_h2c_cdev[1],
            &device.bypass_c2h_cdev[0], &device.bypass_c2h_cdev[1],
            &device.bypass_cdev_base, &device.user_cdev, &device.xvc_cdev
        };
        for (unsigned int i = 0; i < accepted; ++i) {
            nodes[i]->registered = true;
            nodes[i]->cdev.owned = true;
            if (i + 1 < accepted)
                nodes[i]->sys_device = &device;
        }
        deleted = sys_removed = regions = 0;
        xpdev_destroy_interfaces(&device);
        xpdev_destroy_interfaces(&device);
        assert(!device.interfaces_ready && !device.major && regions == 1);
        assert(deleted == accepted && sys_removed == (accepted ? accepted - 1 : 0));
    }
    return 0;
}
""")


    def test_request_construction_failure_and_split(self):
        count = function("libxdma.c", "transfer_desc_count")
        prepare = function("libxdma.c", "xdma_init_request")
        native(r"""
#include <assert.h>
#include <stdbool.h>
#include <stddef.h>
#include <limits.h>
#include <stdint.h>
typedef uint64_t u64;
typedef uint64_t dma_addr_t;
struct scatterlist { dma_addr_t addr; unsigned int len; };
struct sg_table { struct scatterlist *sgl; unsigned int nents; };
struct sw_desc { dma_addr_t addr; unsigned int len; };
struct xdma_request_cb {
    struct sg_table *sgt;
    u64 ep_addr;
    unsigned int total_len, sw_desc_cnt;
    struct sw_desc sdesc[8];
};
static unsigned int desc_blen_max = 4096, allocated, alloc_calls;
static bool fail_alloc;
static struct xdma_request_cb request;
static struct xdma_request_cb *xdma_request_alloc(unsigned int count)
{
    allocated = count;
    ++alloc_calls;
    assert(count <= 8);
    return fail_alloc ? NULL : &request;
}
#define for_each_sg(sgl, sg, count, i) for ((i) = 0, (sg) = (sgl); (i) < (count); ++(i), ++(sg))
#define sg_dma_address(sg) ((sg)->addr)
#define sg_dma_len(sg) ((sg)->len)
#define check_add_overflow(a,b,c) __builtin_add_overflow(a,b,c)
#define min(a,b) ((a) < (b) ? (a) : (b))
""" + count + "\n" + prepare + r"""
int main(void)
{
    struct scatterlist sg[] = { {0x400000, 8193}, {0x800000, 4096} };
    struct sg_table table = { .sgl = sg, .nents = 2 };
    fail_alloc = true;
    assert(xdma_init_request(&table, 0xdead0000) == NULL);
    assert(allocated == 4 && alloc_calls == 1);
    fail_alloc = false;
    assert(xdma_init_request(&table, 0xdead0000) == &request);
    assert(request.ep_addr == 0xdead0000 && request.sgt == &table);
    assert(request.total_len == 12289 && request.sw_desc_cnt == 4);
    assert(request.sdesc[0].addr == 0x400000 && request.sdesc[0].len == 4096);
    assert(request.sdesc[1].addr == 0x401000 && request.sdesc[1].len == 4096);
    assert(request.sdesc[2].addr == 0x402000 && request.sdesc[2].len == 1);
    assert(request.sdesc[3].addr == 0x800000 && request.sdesc[3].len == 4096);
    sg[0].len = UINT_MAX;
    sg[1].len = 1;
    assert(xdma_init_request(&table, 0) == NULL);
    assert(alloc_calls == 2);
    return 0;
}
""")

    def test_lockless_wait_state_contract(self):
        submit = function("libxdma.c", "xdma_xfer_submit")
        final = function("libxdma.c", "engine_service_final_transfer")
        self.assertEqual(submit.count("READ_ONCE(xfer->state) != TRANSFER_STATE_SUBMITTED"), 2)
        self.assertIn("WRITE_ONCE(transfer->state, TRANSFER_STATE_COMPLETED)", final)
        self.assertIn("WRITE_ONCE(transfer->state, TRANSFER_STATE_FAILED)", final)


if __name__ == "__main__":
    unittest.main(verbosity=2)
