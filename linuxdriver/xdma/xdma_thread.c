/*
 * This file is part of the Xilinx DMA IP Core driver for Linux
 *
 * Copyright (c) 2017-present,  Xilinx, Inc.
 * All rights reserved.
 *
 * This source code is free software; you can redistribute it and/or modify it
 * under the terms and conditions of the GNU General Public License,
 * version 2, as published by the Free Software Foundation.
 *
 * This program is distributed in the hope that it will be useful, but WITHOUT
 * ANY WARRANTY; without even the implied warranty of MERCHANTABILITY or
 * FITNESS FOR A PARTICULAR PURPOSE.  See the GNU General Public License for
 * more details.
 *
 * The full GNU General Public License is included in this distribution in
 * the file called "COPYING".
 */

#define pr_fmt(fmt)	KBUILD_MODNAME ":%s: " fmt, __func__

#include "xdma_thread.h"

#include <linux/kernel.h>
#include <linux/slab.h>


/* ********************* global variables *********************************** */
static struct xdma_kthread *cs_threads;
static unsigned int thread_cnt;


/* ********************* static function definitions ************************ */
static int xdma_thread_cmpl_status_pend(struct list_head *work_item)
{
	struct xdma_engine *engine = list_entry(work_item, struct xdma_engine,
						cmplthp_list);
	int pend = 0;
	unsigned long flags;

	spin_lock_irqsave(&engine->lock, flags);
	pend = !(READ_ONCE(engine->xdev->flags) & XDEV_FLAG_OFFLINE) &&
	       !list_empty(&engine->transfer_list);
	spin_unlock_irqrestore(&engine->lock, flags);

	return pend;
}

static int xdma_thread_cmpl_status_proc(struct list_head *work_item)
{
	struct xdma_engine *engine;
	struct xdma_transfer *transfer;
	unsigned long flags;
	u32 expected_desc_count = 0;
	bool have_transfer = false;

	engine = list_entry(work_item, struct xdma_engine, cmplthp_list);

	/*
	 * The pending predicate and this callback are intentionally separate.
	 * A timeout or abort can empty the transfer list between them, so never
	 * turn the list head itself into a transfer.  Copy only the completion
	 * threshold while holding the engine lock; engine_service_poll() takes
	 * that lock again when it services the completion.
	 */
	spin_lock_irqsave(&engine->lock, flags);
	if (!list_empty(&engine->transfer_list)) {
		transfer = list_first_entry(&engine->transfer_list,
					    struct xdma_transfer, entry);
		expected_desc_count = transfer->desc_cmpl_th;
		have_transfer = true;
	}
	spin_unlock_irqrestore(&engine->lock, flags);

	if (have_transfer)
		engine_service_poll(engine, expected_desc_count);
	return 0;
}

static inline int xthread_work_pending(struct xdma_kthread *thp)
{
	struct list_head *work_item, *next;

	/* any work items assigned to this thread? */
	if (list_empty(&thp->work_list))
		return 0;

	/* any work item has pending work to do? */
	list_for_each_safe(work_item, next, &thp->work_list) {
		if (thp->fpending && thp->fpending(work_item))
			return 1;

	}
	return 0;
}

static inline void xthread_reschedule(struct xdma_kthread *thp)
{
	if (thp->timeout)
		wait_event_interruptible_timeout(thp->waitq,
			atomic_read(&thp->scheduled) || kthread_should_stop(),
			msecs_to_jiffies(thp->timeout));
	else
		wait_event_interruptible(thp->waitq,
			atomic_read(&thp->scheduled) || kthread_should_stop());
}

static int xthread_main(void *data)
{
	struct xdma_kthread *thp = data;

	disallow_signal(SIGPIPE);
	if (thp->finit)
		thp->finit(thp);

	while (!kthread_should_stop()) {
		struct list_head *work_item;

		mutex_lock(&thp->work_lock);
		if (!atomic_xchg(&thp->scheduled, 0) &&
		    !xthread_work_pending(thp)) {
			mutex_unlock(&thp->work_lock);
			xthread_reschedule(thp);
			continue;
		}

		list_for_each(work_item, &thp->work_list)
			thp->fproc(work_item);
		mutex_unlock(&thp->work_lock);
		schedule();
	}

	if (thp->fdone)
		thp->fdone(thp);
	return 0;
}

int xdma_kthread_start(struct xdma_kthread *thp, char *name, int id)
{
	int len;
	int node;

	if (thp->task) {
		pr_warn("kthread %s task already running?\n", thp->name);
		return -EINVAL;
	}

	len = snprintf(thp->name, sizeof(thp->name), "%s%d", name, id);
	if (len < 0) {
		pr_err("thread %d, error in snprintf name %s.\n", id, name);
		return -EINVAL;
	}

	thp->id = id;

	mutex_init(&thp->work_lock);
	atomic_set(&thp->scheduled, 0);
	INIT_LIST_HEAD(&thp->work_list);
	init_waitqueue_head(&thp->waitq);

	node = cpu_to_node(thp->cpu);
	pr_debug("node : %d\n", node);

	thp->task = kthread_create_on_node(xthread_main, (void *)thp,
					node, "%s", thp->name);
	if (IS_ERR(thp->task)) {
		pr_err("kthread %s, create task failed: 0x%lx\n",
			thp->name, (unsigned long)IS_ERR(thp->task));
		thp->task = NULL;
		return -EFAULT;
	}

	kthread_bind(thp->task, thp->cpu);

	pr_debug_thread("kthread 0x%p, %s, cpu %u, task 0x%p.\n",
		thp, thp->name, thp->cpu, thp->task);

	wake_up_process(thp->task);
	return 0;
}

int xdma_kthread_stop(struct xdma_kthread *thp)
{
	int rv;

	if (!thp->task) {
		pr_debug_thread("kthread %s, already stopped.\n", thp->name);
		return 0;
	}

	rv = kthread_stop(thp->task);
	if (rv < 0) {
		pr_warn("kthread %s, stop err %d.\n", thp->name, rv);
		return rv;
	}

	pr_debug_thread("kthread %s, 0x%p, stopped.\n", thp->name, thp->task);
	thp->task = NULL;

	return 0;
}



void xdma_thread_wake_engine(struct xdma_engine *engine)
{
	struct xdma_kthread *thread;
	unsigned long flags;

	if (!READ_ONCE(engine->cmplthp))
		return;

	spin_lock_irqsave(&engine->lock, flags);
	thread = engine->cmplthp;
	if (thread) {
		atomic_set(&thread->scheduled, 1);
		wake_up_interruptible(&thread->waitq);
	}
	spin_unlock_irqrestore(&engine->lock, flags);
}

/* The caller serializes against engine removal and keeps it offline. */
void xdma_thread_flush_work(struct xdma_engine *engine)
{
	struct xdma_kthread *thread = READ_ONCE(engine->cmplthp);

	if (thread) {
		mutex_lock(&thread->work_lock);
		mutex_unlock(&thread->work_lock);
	}
}

void xdma_thread_remove_work(struct xdma_engine *engine)
{
	struct xdma_kthread *thread;
	unsigned long flags;

	spin_lock_irqsave(&engine->lock, flags);
	thread = engine->cmplthp;
	WRITE_ONCE(engine->cmplthp, NULL);
	spin_unlock_irqrestore(&engine->lock, flags);

	if (thread) {
		mutex_lock(&thread->work_lock);
		list_del_init(&engine->cmplthp_list);
		thread->work_cnt--;
		mutex_unlock(&thread->work_lock);
	}
}

int xdma_thread_add_work(struct xdma_engine *engine)
{
	struct xdma_kthread *thread;
	unsigned int best = UINT_MAX;
	unsigned int index = 0;
	unsigned int i;
	unsigned long flags;

	if (!thread_cnt)
		return -ENODEV;

	for (i = 0; i < thread_cnt; i++) {
		unsigned int work_count;

		thread = &cs_threads[i];
		mutex_lock(&thread->work_lock);
		work_count = thread->work_cnt;
		mutex_unlock(&thread->work_lock);
		if (work_count < best) {
			best = work_count;
			index = i;
		}
		if (!best)
			break;
	}

	thread = &cs_threads[index];
	mutex_lock(&thread->work_lock);
	list_add_tail(&engine->cmplthp_list, &thread->work_list);
	engine->intr_work_cpu = index;
	thread->work_cnt++;
	spin_lock_irqsave(&engine->lock, flags);
	WRITE_ONCE(engine->cmplthp, thread);
	spin_unlock_irqrestore(&engine->lock, flags);
	mutex_unlock(&thread->work_lock);

	pr_info("%s assigned to completion status thread %s.\n",
		engine->name, thread->name);
	return 0;
}

int xdma_threads_create(unsigned int num_threads)
{
	struct xdma_kthread *thp;
	int rv;
	int cpu;

	if (thread_cnt) {
		pr_warn("threads already created!");
		return 0;
	}

	cs_threads = kzalloc(num_threads * sizeof(struct xdma_kthread),
					GFP_KERNEL);
	if (!cs_threads) {
		pr_err("OOM, # threads %u.\n", num_threads);
		return -ENOMEM;
	}

	/* N dma writeback monitoring threads */
	thp = cs_threads;
	for_each_online_cpu(cpu) {
		pr_debug("index %d cpu %d online\n", thread_cnt, cpu);
		thp->cpu = cpu;
		thp->timeout = 0;
		thp->fproc = xdma_thread_cmpl_status_proc;
		thp->fpending = xdma_thread_cmpl_status_pend;
		rv = xdma_kthread_start(thp, "cmpl_status_th", thread_cnt);
		if (rv < 0)
			goto cleanup_threads;

		thread_cnt++;
		if (thread_cnt == num_threads)
			break;
		thp++;
	}

	return 0;

cleanup_threads:
	while (thread_cnt) {
		thread_cnt--;
		xdma_kthread_stop(&cs_threads[thread_cnt]);
	}
	kfree(cs_threads);
	cs_threads = NULL;

	return rv;
}

void xdma_threads_destroy(void)
{
	int i;
	struct xdma_kthread *thp;

	if (!thread_cnt)
		return;

	/* N dma writeback monitoring threads */
	thp = cs_threads;
	for (i = 0; i < thread_cnt; i++, thp++)
		if (thp->fproc)
			xdma_kthread_stop(thp);

	kfree(cs_threads);
	cs_threads = NULL;
	thread_cnt = 0;
}
