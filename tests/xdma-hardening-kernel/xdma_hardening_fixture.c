// SPDX-License-Identifier: GPL-2.0-only
/* Source-coupled tests. This module registers no devices and owns no MMIO. */
#include <linux/completion.h>
#include <linux/kernel.h>
#include <linux/highmem.h>
#include <linux/kthread.h>
#include <linux/module.h>
#include <linux/overflow.h>
#include <linux/slab.h>

#include "xdma_mod.h"
#include "cdev_sgdma.h"

#include "ring.inc"
#include "poll.inc"
#include "state.inc"

static int check_state(struct xdma_dev *xdev)
{
	struct xdma_pci_dev *xpdev = kzalloc(sizeof(*xpdev), GFP_KERNEL);
	struct device *dev = kzalloc(sizeof(*dev), GFP_KERNEL);
	char *buf = (char *)get_zeroed_page(GFP_KERNEL);
	static const struct {
		unsigned int flags;
		bool ready;
		const char *state;
	} cases[] = {
		{ 0, false, "offline" },
		{ 0, true, "online" },
		{ XDEV_FLAG_OFFLINE, true, "offline" },
		{ XDEV_FLAG_REMOVING, true, "offline" },
		{ XDEV_FLAG_PCI_FAULT, true, "quarantined" },
		{ XDEV_FLAG_QUARANTINED | XDEV_FLAG_OFFLINE, false, "quarantined" },
	};
	int i, ret = -ENOMEM;

	if (!xpdev || !dev || !buf)
		goto out;
	ret = -EINVAL;
	if (xdma_state_show(dev, NULL, buf) != -ENODEV)
		goto out;
	dev_set_drvdata(dev, xpdev);
	if (xdma_state_show(dev, NULL, buf) != -ENODEV)
		goto out;
	xpdev->xdev = xdev;
	for (i = 0; i < ARRAY_SIZE(cases); i++) {
		xdev->flags = cases[i].flags;
		smp_store_release(&xpdev->interfaces_ready, cases[i].ready);
		if (xdma_state_show(dev, NULL, buf) <= 0 ||
		    !sysfs_streq(buf, cases[i].state))
			goto out;
	}
	ret = 0;
out:
	xdev->flags = 0;
	free_page((unsigned long)buf);
	kfree(dev);
	kfree(xpdev);
	return ret;
}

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
	FAIL_PAGE_ZERO,
	FAIL_PAGE_ONE,
	ALLOCATE_TWO,
};

static enum page_fault inject;
static unsigned int page_attempt;
static unsigned int pages_live;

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

static struct page *fixture_alloc_page(gfp_t gfp)
{
	struct page *page;
	unsigned int attempt = page_attempt++;

	if ((inject == FAIL_PAGE_ZERO && !attempt) ||
	    (inject == FAIL_PAGE_ONE && attempt == 1))
		return NULL;
	page = alloc_page(gfp);
	if (page)
		pages_live++;
	return page;
}

static void fixture_free_page(struct page *page)
{
	pages_live--;
	__free_page(page);
}

#define sg_alloc_table fixture_sg_alloc
#undef kcalloc
#define kcalloc fixture_calloc
#undef alloc_page
#define alloc_page fixture_alloc_page
#undef __free_page
#define __free_page fixture_free_page
#include "pages.inc"
#undef __free_page
#undef alloc_page
#undef kcalloc
#undef sg_alloc_table

static int check_pages(void)
{
	static const int expected[] = { -ENOMEM, -ENOMEM, -ENOMEM, -ENOMEM, 0 };
	struct xdma_io_cb cb = { .buf = (void __user *)PAGE_SIZE, .len = 2 * PAGE_SIZE };

	for (inject = FAIL_TABLE; inject <= ALLOCATE_TWO; inject++) {
		page_attempt = 0;
		if (char_sgdma_alloc_dma_buf(&cb, false) != expected[inject])
			goto fail;
		if (inject == ALLOCATE_TWO) {
			if (cb.pages_nr != 2 || pages_live != 2)
				goto fail;
			char_sgdma_free_dma_buf(&cb);
		}
		if (cb.pages || cb.pages_nr || cb.sgt.sgl || pages_live)
			goto fail;
		char_sgdma_free_dma_buf(&cb);
	}
	return 0;
fail:
	char_sgdma_free_dma_buf(&cb);
	return -EINVAL;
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

static unsigned int eop_stops, eop_wakes;

/* Model notifications using the real kernel types without any MMIO. */
static int engine_service_shutdown(struct xdma_engine *engine)
{
	lockdep_assert_held(&engine->lock);
	eop_stops++;
	return 0;
}

static struct xdma_transfer *engine_transfer_completion(
	struct xdma_engine *engine, struct xdma_transfer *transfer)
{
	lockdep_assert_held(&engine->lock);
	eop_wakes++;
	return transfer;
}

static void engine_status_dump(struct xdma_engine *engine)
{
	lockdep_assert_held(&engine->lock);
}

static int engine_err_handle(struct xdma_engine *engine,
			     struct xdma_transfer *transfer, u32 desc_completed)
{
	lockdep_assert_held(&engine->lock);
	WRITE_ONCE(transfer->state, TRANSFER_STATE_FAILED);
	return -EIO;
}

#include "eop.inc"

static int check_streaming_eop(struct xdma_engine *engine)
{
	struct xdma_result results[4] = { };
	struct xdma_transfer transfer = {
		.desc_num = ARRAY_SIZE(results),
		.res_virt = results,
		.state = TRANSFER_STATE_SUBMITTED,
	};
	u32 counts[] = {1, 1, 2, 2};
	unsigned long flags;
	int i, result = -EINVAL;

	spin_lock_irqsave(&engine->lock, flags);
	INIT_LIST_HEAD(&engine->transfer_list);
	list_add_tail(&transfer.entry, &engine->transfer_list);
	engine->dir = DMA_FROM_DEVICE;
	engine->streaming = 1;
	engine->eop_flush = 1;
	engine->desc_dequeued = 7;
	for (i = 0; i < ARRAY_SIZE(counts) - 1; ++i) {
		if (engine_service_final_transfer(engine, &transfer, &counts[i]) ||
		    transfer.desc_cmpl != counts[i] ||
		    transfer.state != TRANSFER_STATE_SUBMITTED ||
		    engine->desc_dequeued != 7 || eop_stops || eop_wakes ||
		    list_empty(&engine->transfer_list))
			goto out;
	}

	results[1].status = RX_STATUS_EOP;
	if (engine_service_final_transfer(engine, &transfer, &counts[i]) == &transfer &&
	    transfer.desc_cmpl == 2 && engine->desc_dequeued == 9 &&
	    transfer.state == TRANSFER_STATE_COMPLETED &&
	    eop_stops == 1 && eop_wakes == 1 && list_empty(&engine->transfer_list))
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

	result = check_state(xdev);
	if (!result)
		result = check_pages();
	if (!result)
		result = check_races(xdev);
	if (!result)
		result = check_ring(&xdev->engine_c2h[0]);
	if (!result)
		result = check_streaming_eop(&xdev->engine_c2h[0]);
	kfree(xdev);
	if (result)
		pr_err("XDMA_HARDENING_FIXTURE_FAIL result=%d\n", result);
	else
		pr_info("XDMA_HARDENING_FIXTURE_PASS state_cases=8 page_cases=6 rearm_cases=64 worker_cases=64 ring=pass streaming_eop=pass\n");

	return result;
}

static void __exit hardening_fixture_exit(void)
{
}
module_init(hardening_fixture_init);
module_exit(hardening_fixture_exit);
MODULE_LICENSE("GPL");
MODULE_DESCRIPTION("Isolated Saturn XDMA lifecycle tests");
