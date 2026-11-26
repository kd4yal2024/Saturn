// SPDX-License-Identifier: GPL-2.0-only
/* Source-coupled tests. This module registers no devices and owns no MMIO. */
#include <linux/completion.h>
#include <linux/kernel.h>
#include <linux/kthread.h>
#include <linux/module.h>
#include <linux/overflow.h>
#include <linux/slab.h>

#include "xdma_mod.h"
#include "cdev_sgdma.h"

#include "ring.inc"
#include "poll.inc"

static unsigned int rearmed;

static void channel_interrupts_enable(struct xdma_dev *xdev, u32 mask)
{
	lockdep_assert_held(&xdev->lock);
	rearmed |= mask;
}

#define write_register(value, addr, off) do { *(addr) = (value); } while (0)
#include "irq.inc"
#undef write_register

enum page_fault {
	FAIL_TABLE,
	FAIL_ARRAY,
	FAIL_GUP,
	PIN_ZERO,
	PIN_ONE,
	PIN_TWO,
};

static enum page_fault inject;
static struct page *test_pages[2];
static int dirty;

static int fixture_sg_alloc(struct sg_table *table, unsigned int count, gfp_t gfp)
{
	if (inject == FAIL_TABLE)
		return -ENOMEM;
	return sg_alloc_table(table, count, gfp);
}

static void *fixture_calloc(size_t count, size_t size, gfp_t gfp)
{
	if (inject == FAIL_ARRAY)
		return NULL;
	return kcalloc(count, size, gfp);
}

static int fixture_gup(unsigned long start, int count, unsigned int flags,
		       struct page **pinned)
{
	int i, result;

	if (inject == FAIL_GUP)
		return -EFAULT;
	result = inject - PIN_ZERO;
	for (i = 0; i < result; ++i) {
		get_page(test_pages[i]);
		pinned[i] = test_pages[i];
	}
	return result;
}

static void fixture_dirty_page(struct page *page)
{
	dirty++;
}

#define sg_alloc_table fixture_sg_alloc
#undef kcalloc
#define kcalloc fixture_calloc
#define get_user_pages_fast fixture_gup
#define set_page_dirty_lock fixture_dirty_page
#define flush_dcache_page(page) do { } while (0)
#include "pages.inc"
#undef flush_dcache_page
#undef set_page_dirty_lock
#undef get_user_pages_fast
#undef kcalloc
#undef sg_alloc_table

static int check_pages(void)
{
	static const int expected[] = { -ENOMEM, -ENOMEM, -EFAULT, -EFAULT, -EFAULT, 0 };
	struct xdma_io_cb cb = { .buf = (void __user *)PAGE_SIZE, .len = 2 * PAGE_SIZE };
	int result = -ENOMEM;
	int i;

	for (i = 0; i < ARRAY_SIZE(test_pages); i++) {
		test_pages[i] = alloc_page(GFP_KERNEL);
		if (!test_pages[i])
			goto out;
	}

	result = -EINVAL;
	for (inject = FAIL_TABLE; inject <= PIN_TWO; inject++) {
		if (char_sgdma_map_user_buf_to_sgl(&cb, false) != expected[inject])
			goto release;
		if (inject == PIN_TWO)
			char_sgdma_unmap_user_buf(&cb, false);
		if (cb.pages || cb.pages_nr || cb.sgt.sgl)
			goto release;
		char_sgdma_unmap_user_buf(&cb, false);
		if (page_ref_count(test_pages[0]) != 1 ||
		    page_ref_count(test_pages[1]) != 1)
			goto release;
	}
	result = dirty == 2 ? 0 : -EINVAL;
release:
	char_sgdma_unmap_user_buf(&cb, false);
out:
	for (i = 0; i < ARRAY_SIZE(test_pages); i++) {
		if (test_pages[i])
			__free_page(test_pages[i]);
	}
	return result;
}

struct race {
	struct xdma_engine *engine;
	struct completion go;
	struct completion done;
	int action;
};

enum race_action {
	WAKE,
	DETACH,
	REARM,
	OFFLINE,
};

static int run_action(void *argument)
{
	struct race *race = argument;
	struct xdma_engine *engine = race->engine;
	unsigned long flags;

	wait_for_completion(&race->go);
	switch (race->action) {
	case WAKE:
		xdma_thread_wake_engine(engine);
		break;
	case DETACH:
		xdma_thread_remove_work(engine);
		break;
	case REARM:
		spin_lock_irqsave(&engine->lock, flags);
		engine_interrupts_rearm(engine);
		spin_unlock_irqrestore(&engine->lock, flags);
		break;
	case OFFLINE:
		xdma_device_flag_set(engine->xdev, XDEV_FLAG_OFFLINE);
		break;
	}
	kthread_complete_and_exit(&race->done, 0);
}

static int start_action(struct race *race, struct xdma_engine *engine, int action)
{
	struct task_struct *task;

	race->engine = engine;
	race->action = action;
	init_completion(&race->go);
	init_completion(&race->done);
	task = kthread_run(run_action, race, "xdma_fixture");
	return PTR_ERR_OR_ZERO(task);
}

static void rearm_locked(struct xdma_engine *engine)
{
	unsigned long flags;

	spin_lock_irqsave(&engine->lock, flags);
	engine_interrupts_rearm(engine);
	spin_unlock_irqrestore(&engine->lock, flags);
}

static int check_races(struct xdma_dev *xdev)
{
	struct xdma_engine *first = &xdev->engine_c2h[0];
	struct xdma_engine *second = &xdev->engine_h2c[0];
	struct xdma_kthread thread = { };
	struct race left, right;
	int i, result;

	spin_lock_init(&xdev->lock);
	spin_lock_init(&first->lock);
	spin_lock_init(&second->lock);
	first->xdev = xdev;
	second->xdev = xdev;
	first->irq_bitmask = BIT(0);
	second->irq_bitmask = BIT(1);
	mutex_init(&thread.work_lock);
	init_waitqueue_head(&thread.waitq);
	INIT_LIST_HEAD(&thread.work_list);

	for (i = 0; i < 64; ++i) {
		atomic_set(&thread.scheduled, 0);
		list_add(&first->cmplthp_list, &thread.work_list);
		first->cmplthp = &thread;
		thread.work_cnt = 1;

		result = start_action(&left, first, WAKE);
		if (result)
			return result;
		result = start_action(&right, first, DETACH);
		if (result) {
			complete(&left.go);
			wait_for_completion(&left.done);
			return result;
		}

		if (i % 3 == 0) {
			complete(&left.go);
			wait_for_completion(&left.done);
			complete(&right.go);
			wait_for_completion(&right.done);
		} else if (i % 3 == 1) {
			complete(&right.go);
			wait_for_completion(&right.done);
			complete(&left.go);
			wait_for_completion(&left.done);
			if (atomic_read(&thread.scheduled))
				return -EINVAL;
		} else {
			/* Model an active callback owning the worker list. */
			mutex_lock(&thread.work_lock);
			complete(&left.go);
			complete(&right.go);
			wait_for_completion(&left.done);
			if (completion_done(&right.done)) {
				mutex_unlock(&thread.work_lock);
				return -EINVAL;
			}
			mutex_unlock(&thread.work_lock);
			wait_for_completion(&right.done);
		}

		atomic_set(&thread.scheduled, 0);
		xdma_thread_wake_engine(first);
		if (first->cmplthp || !list_empty(&thread.work_list) ||
		    thread.work_cnt || atomic_read(&thread.scheduled))
			return -EINVAL;

		xdma_device_flag_clear(xdev, XDEV_FLAG_OFFLINE);
		rearmed = 0;
		result = start_action(&left, first, REARM);
		if (result)
			return result;
		result = start_action(&right, first, OFFLINE);
		if (result) {
			complete(&left.go);
			wait_for_completion(&left.done);
			return result;
		}

		/* Force both orders. Also exercise simultaneous release. */
		if (i % 3 == 0) {
			complete(&left.go);
			wait_for_completion(&left.done);
			complete(&right.go);
			wait_for_completion(&right.done);
			if (rearmed != BIT(0))
				return -EINVAL;
		} else if (i % 3 == 1) {
			complete(&right.go);
			wait_for_completion(&right.done);
			complete(&left.go);
			wait_for_completion(&left.done);
			if (rearmed)
				return -EINVAL;
		} else {
			complete(&left.go);
			complete(&right.go);
			wait_for_completion(&left.done);
			wait_for_completion(&right.done);
		}
		rearm_locked(second);
		if (rearmed & BIT(1))
			return -EINVAL;
		xdma_device_flag_clear(xdev, XDEV_FLAG_OFFLINE);
		first->shutdown = ENGINE_SHUTDOWN_REQUEST;
		rearmed = 0;
		rearm_locked(first);
		rearm_locked(second);
		if (rearmed != BIT(1))
			return -EINVAL;
		first->shutdown = 0;
	}
	return 0;
}

static int check_ring(struct xdma_engine *engine)
{
	struct xdma_transfer first = { }, second = { };
	unsigned long flags;
	int result = -EINVAL;

	spin_lock_irqsave(&engine->lock, flags);
	if (transfer_desc_reserve(engine, &first, XDMA_TRANSFER_MAX_DESC) !=
	    XDMA_TRANSFER_MAX_DESC ||
	    transfer_desc_reserve(engine, &second, 1) != -EBUSY)
		goto out;
	transfer_desc_release_locked(engine, &first, false);
	engine->desc_idx = XDMA_TRANSFER_MAX_DESC - 1;
	if (transfer_desc_reserve(engine, &first, XDMA_TRANSFER_MAX_DESC) != 1 ||
	    engine->desc_idx != 0)
		goto out;
	transfer_desc_release_locked(engine, &first, true);
	transfer_desc_release_locked(engine, &first, true);
	if (engine->desc_used || engine->desc_idx != XDMA_TRANSFER_MAX_DESC - 1)
		goto out;
	result = 0;
out:
	spin_unlock_irqrestore(&engine->lock, flags);
	return result;
}

static int __init hardening_fixture_init(void)
{
	struct xdma_dev *xdev;
	int result;

	xdev = kzalloc(sizeof(*xdev), GFP_KERNEL);
	if (!xdev)
		return -ENOMEM;

	result = check_pages();
	if (!result)
		result = check_races(xdev);
	if (!result)
		result = check_ring(&xdev->engine_c2h[0]);
	kfree(xdev);
	if (result)
		pr_err("XDMA_HARDENING_FIXTURE_FAIL result=%d\n", result);
	else
		pr_info("XDMA_HARDENING_FIXTURE_PASS page_cases=6 rearm_cases=64 worker_cases=64 ring=pass\n");

	return result;
}

static void __exit hardening_fixture_exit(void)
{
}
module_init(hardening_fixture_init);
module_exit(hardening_fixture_exit);
MODULE_LICENSE("GPL");
