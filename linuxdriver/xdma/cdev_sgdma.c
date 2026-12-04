/*
 * This file is part of the Xilinx DMA IP Core driver for Linux
 *
 * Copyright (c) 2016-present,  Xilinx, Inc.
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

#define pr_fmt(fmt)     KBUILD_MODNAME ":%s: " fmt, __func__

#include <linux/types.h>
#include <asm/cacheflush.h>
#include <linux/ktime.h>
#include <linux/slab.h>
#include <linux/aio.h>
#include <linux/sched.h>
#include <linux/wait.h>
#include <linux/kthread.h>
#include <linux/version.h>
#if LINUX_VERSION_CODE >= KERNEL_VERSION(3, 16, 0)
#include <linux/uio.h>
#endif
#include <linux/overflow.h>
#include <linux/highmem.h>
#include "libxdma_api.h"
#include "xdma_cdev.h"
#include "cdev_sgdma.h"
#include "xdma_thread.h"

/* Module Parameters */
unsigned int h2c_timeout = 10;
module_param(h2c_timeout, uint, 0644);
MODULE_PARM_DESC(h2c_timeout, "H2C sgdma timeout in seconds, default is 10 sec.");

unsigned int c2h_timeout = 10;
module_param(c2h_timeout, uint, 0644);
MODULE_PARM_DESC(c2h_timeout, "C2H sgdma timeout in seconds, default is 10 sec.");

extern struct kmem_cache *cdev_cache;
static void char_sgdma_free_dma_buf(struct xdma_io_cb *cb);

static void cdev_async_io_release(struct cdev_async_io *caio)
{
	if (!caio)
		return;

	kfree(caio->cb);
	kmem_cache_free(cdev_cache, caio);
}

static void async_io_handler(unsigned long  cb_hndl, int err)
{
	struct xdma_cdev *xcdev;
	struct xdma_engine *engine;
	struct xdma_dev *xdev;
	struct xdma_io_cb *cb = (struct xdma_io_cb *)cb_hndl;
	struct cdev_async_io *caio = (struct cdev_async_io *)cb->private;
	ssize_t numbytes = 0;
	ssize_t res;
#if LINUX_VERSION_CODE < KERNEL_VERSION(5, 16, 0)
	ssize_t res2;
#endif
	int rv;
	bool complete = false;

	if (caio == NULL) {
		pr_err("Invalid work struct\n");
		return;
	}

	xcdev = (struct xdma_cdev *)caio->iocb->ki_filp->private_data;
	rv = xcdev_check(__func__, xcdev, 1);
	if (rv < 0)
		return;

	engine = xcdev->engine;
	xdev = xcdev->xdev;

	if (!err)
		numbytes = xdma_xfer_completion((void *)cb, xdev,
				engine->channel, cb->write, cb->ep_addr,
				&cb->sgt, 0, 
				cb->write ? h2c_timeout * 1000 :
					    c2h_timeout * 1000);

	char_sgdma_free_dma_buf(cb);

	spin_lock(&caio->lock);
	if (false != caio->cancel)
		pr_err("skipping aio\n");

	caio->res2 |= (err < 0) ? err : 0;
	if (caio->res2)
		caio->err_cnt++;

	caio->cmpl_cnt++;
	caio->res += numbytes;

	if (caio->cmpl_cnt == caio->req_cnt) {
		res = caio->res;
#if LINUX_VERSION_CODE < KERNEL_VERSION(5, 16, 0)
		res2 = caio->res2;
#endif
		complete = true;
	}
	spin_unlock(&caio->lock);

	if (!complete)
		return;

#if LINUX_VERSION_CODE >= KERNEL_VERSION(5, 16, 0)
	caio->iocb->ki_complete(caio->iocb, res);
#elif LINUX_VERSION_CODE >= KERNEL_VERSION(4, 1, 0)
	caio->iocb->ki_complete(caio->iocb, res, res2);
#else
	aio_complete(caio->iocb, res, res2);
#endif
	cdev_async_io_release(caio);
}


/*
 * character device file operations for SG DMA engine
 */
static loff_t char_sgdma_llseek(struct file *file, loff_t off, int whence)
{
	loff_t newpos = 0;

	switch (whence) {
	case 0: /* SEEK_SET */
		newpos = off;
		break;
	case 1: /* SEEK_CUR */
		newpos = file->f_pos + off;
		break;
	case 2: /* SEEK_END, @TODO should work from end of address space */
		newpos = UINT_MAX + off;
		break;
	default: /* can't happen */
		return -EINVAL;
	}
	if (newpos < 0)
		return -EINVAL;
	file->f_pos = newpos;
	dbg_fops("%s: pos=%lld\n", __func__, (signed long long)newpos);

#if 0
	pr_err("0x%p, off %lld, whence %d -> pos %lld.\n",
		file, (signed long long)off, whence, (signed long long)off);
#endif

	return newpos;
}

/* char_sgdma_read_write() -- Read from or write to the device
 *
 * @buf userspace buffer
 * @count number of bytes in the userspace buffer
 * @pos byte-address in device
 * @dir_to_device If !0, a write to the device is performed
 *
 * Iterate over the userspace buffer, taking at most 255 * PAGE_SIZE bytes for
 * each DMA transfer.
 *
 * For each transfer, get the user pages, build a sglist, map, build a
 * descriptor table. submit the transfer. wait for the interrupt handler
 * to wake us on completion.
 */

static int check_transfer_align(struct xdma_engine *engine,
	const char __user *buf, size_t count, loff_t pos, int sync)
{
	if (!engine) {
		pr_err("Invalid DMA engine\n");
		return -EINVAL;
	}

	/* AXI ST or AXI MM non-incremental addressing mode? */
	if (engine->non_incr_addr) {
		int buf_lsb = (int)((uintptr_t)buf) & (engine->addr_align - 1);
		size_t len_lsb = count & ((size_t)engine->len_granularity - 1);
		int pos_lsb = (int)pos & (engine->addr_align - 1);

		dbg_tfr("AXI ST or MM non-incremental\n");
		dbg_tfr("buf_lsb = %d, pos_lsb = %d, len_lsb = %ld\n", buf_lsb,
			pos_lsb, len_lsb);

		if (buf_lsb != 0) {
			dbg_tfr("FAIL: non-aligned buffer address %p\n", buf);
			return -EINVAL;
		}

		if ((pos_lsb != 0) && (sync)) {
			dbg_tfr("FAIL: non-aligned AXI MM FPGA addr 0x%llx\n",
				(unsigned long long)pos);
			return -EINVAL;
		}

		if (len_lsb != 0) {
			dbg_tfr("FAIL: len %d is not a multiple of %d\n",
				(int)count,
				(int)engine->len_granularity);
			return -EINVAL;
		}
		/* AXI MM incremental addressing mode */
	} else {
		int buf_lsb = (int)((uintptr_t)buf) & (engine->addr_align - 1);
		int pos_lsb = (int)pos & (engine->addr_align - 1);

		if (buf_lsb != pos_lsb) {
			dbg_tfr("FAIL: Misalignment error\n");
			dbg_tfr("host addr %p, FPGA addr 0x%llx\n", buf, pos);
			return -EINVAL;
		}
	}

	return 0;
}

/*
 * Map a user memory range into a scatterlist
 * inspired by vhost_scsi_map_to_sgl()
 * Returns the number of scatterlist entries used or -errno on error.
 */
static void char_sgdma_free_dma_buf(struct xdma_io_cb *cb)
{
	unsigned int i;

	sg_free_table(&cb->sgt);
	memset(&cb->sgt, 0, sizeof(cb->sgt));
	for (i = 0; i < cb->pages_nr; i++)
		__free_page(cb->pages[i]);
	kfree(cb->pages);
	cb->pages = NULL;
	cb->pages_nr = 0;
}

static int char_sgdma_alloc_dma_buf(struct xdma_io_cb *cb, bool write)
{
	struct sg_table *sgt = &cb->sgt;
	unsigned long len = cb->len;
	char __user *buf = cb->buf;
	struct scatterlist *sg;
	unsigned long span;
	int pages_nr;
	int i, rv;

	if (len > XDMA_SYNC_MAX_BYTES)
		return -EMSGSIZE;
	if (!len || check_add_overflow(len, offset_in_page(buf), &span) ||
	    ((span - 1) >> PAGE_SHIFT) >= INT_MAX)
		return -EINVAL;
	pages_nr = ((span - 1) >> PAGE_SHIFT) + 1;
	if (sg_alloc_table(sgt, pages_nr, GFP_KERNEL)) {
		memset(sgt, 0, sizeof(*sgt));
		return -ENOMEM;
	}
	cb->pages = kcalloc(pages_nr, sizeof(*cb->pages), GFP_KERNEL);
	if (!cb->pages) {
		rv = -ENOMEM;
		goto err_out;
	}

	sg = sgt->sgl;
	for (i = 0; i < pages_nr; i++, sg = sg_next(sg)) {
		unsigned int offset = offset_in_page(buf);
		unsigned int nbytes = min_t(unsigned int, PAGE_SIZE - offset, len);
		struct page *page = alloc_page(GFP_KERNEL | __GFP_ZERO);

		if (!page) {
			rv = -ENOMEM;
			goto err_out;
		}
		cb->pages[cb->pages_nr++] = page;
		/* Match the already-validated user's within-page alignment.  The
		 * hardware sees private pages, never a live userspace allocation.
		 */
		sg_set_page(sg, page, nbytes, offset);
		if (write) {
			void *addr = kmap_local_page(page);
			unsigned long missing = copy_from_user(addr + offset, buf, nbytes);

			kunmap_local(addr);
			if (missing) {
				rv = -EFAULT;
				goto err_out;
			}
		}
		buf += nbytes;
		len -= nbytes;
	}
	return 0;
err_out:
	char_sgdma_free_dma_buf(cb);
	return rv;
}

/* Called only after a normal completed count and dma_unmap_sg.  A faulted
 * request never copies from its quarantined private DMA storage to userspace.
 */
static int char_sgdma_copy_dma_buf(struct xdma_io_cb *cb, size_t count)
{
	char __user *buf = cb->buf;
	unsigned int i;

	if (count > cb->len)
		return -EIO;
	for (i = 0; count && i < cb->pages_nr; i++) {
		unsigned int offset = offset_in_page(buf);
		size_t bytes = min_t(size_t, PAGE_SIZE - offset, count);
		void *addr = kmap_local_page(cb->pages[i]);
		unsigned long missing = copy_to_user(buf, addr + offset, bytes);

		kunmap_local(addr);
		if (missing)
			return -EFAULT;
		buf += bytes;
		count -= bytes;
	}
	return count ? -EIO : 0;
}

static ssize_t char_sgdma_read_write(struct file *file, const char __user *buf,
		size_t count, loff_t *pos, bool write)
{
	int rv;
	ssize_t res = 0;
	struct xdma_cdev *xcdev = (struct xdma_cdev *)file->private_data;
	struct xdma_dev *xdev;
	struct xdma_engine *engine;
	struct xdma_io_cb *cb;
	u64 started_ns = 0;
	u64 mapped_ns = 0;
	u64 submitted_ns = 0;
	u64 completed_ns;
	u64 warn_ns = (u64)READ_ONCE(transfer_latency_warn_us) * 1000;

	rv = xcdev_check(__func__, xcdev, 1);
	if (rv < 0)
		return rv;
	xdev = xcdev->xdev;
	engine = xcdev->engine;

	dbg_tfr("file 0x%p, priv 0x%p, buf 0x%p,%llu, pos %llu, W %d, %s.\n",
		file, file->private_data, buf, (u64)count, (u64)*pos, write,
		engine->name);

	if ((write && engine->dir != DMA_TO_DEVICE) ||
	    (!write && engine->dir != DMA_FROM_DEVICE)) {
		pr_err("r/w mismatch. W %d, dir %d.\n",
			write, engine->dir);
		return -EINVAL;
	}

	if (!count)
		return 0;

	if (count > XDMA_SYNC_MAX_BYTES)
		return -EMSGSIZE;
	rv = mutex_lock_interruptible(&engine->user_io_lock);
	if (rv)
		return rv;
	if ((READ_ONCE(xdev->flags) & XDEV_FLAG_OFFLINE) ||
	    READ_ONCE(engine->xdma_perf)) {
		res = -EBUSY;
		goto unlock;
	}
	rv = check_transfer_align(engine, buf, count, *pos, 1);
	if (rv) {
		pr_info("Invalid transfer alignment detected\n");
		res = rv;
		goto unlock;
	}

	cb = kzalloc(sizeof(*cb), GFP_KERNEL);
	if (!cb) {
		res = -ENOMEM;
		goto unlock;
	}
	cb->buf = (char __user *)buf;
	cb->len = count;
	cb->ep_addr = (u64)*pos;
	cb->write = write;
	if (warn_ns)
		started_ns = ktime_get_ns();
	rv = char_sgdma_alloc_dma_buf(cb, write);
	if (rv < 0) {
		kfree(cb);
		res = rv;
		goto unlock;
	}
	if (warn_ns)
		mapped_ns = ktime_get_ns();

	res = xdma_xfer_submit(xdev, engine->channel, write, *pos, cb, write ? h2c_timeout * 1000 :
					   c2h_timeout * 1000);
	if (warn_ns)
		submitted_ns = ktime_get_ns();

	/* A quarantined owner remains reachable from engine->quarantined_req.
	 * Do not unmap, free, copy out, or report a successful partial request.
	 */
	if (!cb->quarantined) {
		if (!write && res > 0) {
			rv = char_sgdma_copy_dma_buf(cb, res);
			if (rv)
				res = rv;
		}
		char_sgdma_free_dma_buf(cb);
		kfree(cb);
	}
	if (warn_ns) {
		completed_ns = ktime_get_ns();
		if (completed_ns - started_ns >= warn_ns)
			pr_warn_ratelimited(
				"%s channel %d %zu-byte transfer latency %llu us (private_pages=%llu us submit_wait=%llu us cleanup=%llu us) result=%zd\n",
				engine->name, engine->channel, count,
				(unsigned long long)((completed_ns - started_ns) / 1000),
				(unsigned long long)((mapped_ns - started_ns) / 1000),
				(unsigned long long)((submitted_ns - mapped_ns) / 1000),
				(unsigned long long)((completed_ns - submitted_ns) / 1000),
				res);
	}

unlock:
	mutex_unlock(&engine->user_io_lock);
	return res;
}


static ssize_t char_sgdma_write(struct file *file, const char __user *buf,
		size_t count, loff_t *pos)
{
	return char_sgdma_read_write(file, buf, count, pos, 1);
}

static ssize_t char_sgdma_read(struct file *file, char __user *buf,
				size_t count, loff_t *pos)
{
	return char_sgdma_read_write(file, buf, count, pos, 0);
}

static ssize_t __maybe_unused cdev_aio_write(struct kiocb *iocb, const struct iovec *io,
					unsigned long count, loff_t pos)
{
	struct xdma_cdev *xcdev = (struct xdma_cdev *)
					iocb->ki_filp->private_data;
	struct cdev_async_io *caio;
	struct xdma_engine *engine;
	struct xdma_dev *xdev;
	int rv;
	unsigned long i, submitted = 0;
	loff_t cur_pos = pos;

	if (!xcdev) {
		pr_info("file 0x%p, xcdev NULL, %llu, pos %llu, W %d.\n",
			iocb->ki_filp, (u64)count, (u64)pos, 1);
		return -EINVAL;
	}

	engine = xcdev->engine;
	xdev = xcdev->xdev;

	if (engine->dir != DMA_TO_DEVICE) {
		pr_err("r/w mismatch. WRITE, dir %d.\n",
			engine->dir);
		return -EINVAL;
	}

	if (!count)
		return 0;

	caio = kmem_cache_alloc(cdev_cache, GFP_KERNEL);
	if (!caio)
		return -ENOMEM;

	memset(caio, 0, sizeof(struct cdev_async_io));

	caio->cb = kcalloc(count, sizeof(struct xdma_io_cb), GFP_KERNEL);
	if (!caio->cb) {
		kmem_cache_free(cdev_cache, caio);
		return -ENOMEM;
	}

	spin_lock_init(&caio->lock);
	iocb->private = caio;
	caio->iocb = iocb;
	caio->write = true;
	caio->cancel = false;

	for (i = 0; i < count; i++) {

		memset(&(caio->cb[i]), 0, sizeof(struct xdma_io_cb));

		caio->cb[i].buf = io[i].iov_base;
		caio->cb[i].len = io[i].iov_len;
		caio->cb[i].ep_addr = (u64)cur_pos;
		caio->cb[i].write = true;
		caio->cb[i].private = caio;
		caio->cb[i].io_done = async_io_handler;
		rv = check_transfer_align(engine, caio->cb[i].buf,
					caio->cb[i].len, cur_pos, 1);
		if (rv) {
			pr_info("Invalid transfer alignment detected\n");
			goto submit_error;
		}

		rv = char_sgdma_alloc_dma_buf(&caio->cb[i], true);
		if (rv < 0)
			goto submit_error;

		rv = xdma_xfer_submit_nowait((void *)&caio->cb[i], xdev,
					engine->channel, caio->cb[i].write,
					caio->cb[i].ep_addr, &caio->cb[i].sgt,
					0, h2c_timeout * 1000);
		if (rv != -EIOCBQUEUED) {
			char_sgdma_free_dma_buf(&caio->cb[i]);
			goto submit_error;
		}

		submitted++;
		cur_pos += caio->cb[i].len;
	}

	caio->req_cnt = submitted;
	xdma_thread_wake_engine(engine);

	return -EIOCBQUEUED;

submit_error:
	if (!submitted) {
		cdev_async_io_release(caio);
		return rv;
	}

	caio->req_cnt = submitted;
	xdma_thread_wake_engine(engine);

	return -EIOCBQUEUED;
}

static ssize_t __maybe_unused cdev_aio_read(struct kiocb *iocb, const struct iovec *io,
					unsigned long count, loff_t pos)
{

	struct xdma_cdev *xcdev = (struct xdma_cdev *)
					iocb->ki_filp->private_data;
	struct cdev_async_io *caio;
	struct xdma_engine *engine;
	struct xdma_dev *xdev;
	int rv;
	unsigned long i, submitted = 0;
	loff_t cur_pos = pos;

	if (!xcdev) {
		pr_info("file 0x%p, xcdev NULL, %llu, pos %llu, W %d.\n",
			iocb->ki_filp, (u64)count, (u64)pos, 1);
		return -EINVAL;
	}

	engine = xcdev->engine;
	xdev = xcdev->xdev;

	if (engine->dir != DMA_FROM_DEVICE) {
		pr_err("r/w mismatch. READ, dir %d.\n",
			engine->dir);
		return -EINVAL;
	}

	if (!count)
		return 0;

	caio = kmem_cache_alloc(cdev_cache, GFP_KERNEL);
	if (!caio)
		return -ENOMEM;

	memset(caio, 0, sizeof(struct cdev_async_io));

	caio->cb = kcalloc(count, sizeof(struct xdma_io_cb), GFP_KERNEL);
	if (!caio->cb) {
		kmem_cache_free(cdev_cache, caio);
		return -ENOMEM;
	}

	spin_lock_init(&caio->lock);
	iocb->private = caio;
	caio->iocb = iocb;
	caio->write = false;
	caio->cancel = false;

	for (i = 0; i < count; i++) {

		memset(&(caio->cb[i]), 0, sizeof(struct xdma_io_cb));

		caio->cb[i].buf = io[i].iov_base;
		caio->cb[i].len = io[i].iov_len;
		caio->cb[i].ep_addr = (u64)cur_pos;
		caio->cb[i].write = false;
		caio->cb[i].private = caio;
		caio->cb[i].io_done = async_io_handler;

		rv = check_transfer_align(engine, caio->cb[i].buf,
					caio->cb[i].len, cur_pos, 1);
		if (rv) {
			pr_info("Invalid transfer alignment detected\n");
			goto submit_error;
		}

		rv = char_sgdma_alloc_dma_buf(&caio->cb[i], false);
		if (rv < 0)
			goto submit_error;

		rv = xdma_xfer_submit_nowait((void *)&caio->cb[i], xdev,
					engine->channel, caio->cb[i].write,
					caio->cb[i].ep_addr, &caio->cb[i].sgt,
					0, c2h_timeout * 1000);
		if (rv != -EIOCBQUEUED) {
			char_sgdma_free_dma_buf(&caio->cb[i]);
			goto submit_error;
		}

		submitted++;
		cur_pos += caio->cb[i].len;
	}

	caio->req_cnt = submitted;
	xdma_thread_wake_engine(engine);

	return -EIOCBQUEUED;

submit_error:
	if (!submitted) {
		cdev_async_io_release(caio);
		return rv;
	}

	caio->req_cnt = submitted;
	xdma_thread_wake_engine(engine);

	return -EIOCBQUEUED;
}

#if LINUX_VERSION_CODE >= KERNEL_VERSION(3, 16, 0)
static ssize_t cdev_write_iter(struct kiocb *iocb, struct iov_iter *io)
{
	(void)iocb;
	(void)io;
	return -EOPNOTSUPP;
}

static ssize_t cdev_read_iter(struct kiocb *iocb, struct iov_iter *io)
{
	(void)iocb;
	(void)io;
	return -EOPNOTSUPP;
}
#endif

static int ioctl_do_perf_start(struct xdma_engine *engine, unsigned long arg)
{
	int rv;
	struct xdma_dev *xdev;
	struct xdma_performance_ioctl requested;
	struct xdma_performance_ioctl *perf;
	unsigned long flags;

	if (!engine) {
		pr_err("Invalid DMA engine\n");
		return -EINVAL;
	}

	xdev = engine->xdev;
	if (!xdev) {
		pr_err("Invalid xdev\n");
		return -EINVAL;
	}

	rv = copy_from_user(&requested,
		(struct xdma_performance_ioctl __user *)arg,
		sizeof(struct xdma_performance_ioctl));
	if (rv) {
		dbg_perf("Failed to copy from user space 0x%lx\n", arg);
		return -EFAULT;
	}
	if (requested.version != IOCTL_XDMA_PERF_V1) {
		dbg_perf("Unsupported IOCTL version %d\n",
			requested.version);
		return -EINVAL;
	}
	if (!requested.transfer_size) {
		dbg_perf("Performance transfer size must be nonzero\n");
		return -EINVAL;
	}

	perf = kmemdup(&requested, sizeof(requested), GFP_KERNEL);
	if (!perf)
		return -ENOMEM;

	mutex_lock(&engine->perf_lock);
	mutex_lock(&engine->user_io_lock);
	mutex_lock(&engine->desc_lock);
	spin_lock_irqsave(&engine->lock, flags);
	if (engine->xdma_perf || engine->dma_refs_held ||
	    (READ_ONCE(xdev->flags) & XDEV_FLAG_OFFLINE)) {
		spin_unlock_irqrestore(&engine->lock, flags);
		mutex_unlock(&engine->desc_lock);
		mutex_unlock(&engine->user_io_lock);
		mutex_unlock(&engine->perf_lock);
		kfree(perf);
		dbg_perf("Performance measurement is already running\n");
		return -EBUSY;
	}
	engine->xdma_perf = perf;
	spin_unlock_irqrestore(&engine->lock, flags);

	rv = xdma_dma_owner_get(engine);
	if (rv)
		goto err_free_perf;
	enable_perf(engine);
	dbg_perf("transfer_size = %d\n", perf->transfer_size);
	/* initialize wait queue */
#if HAS_SWAKE_UP
	init_swait_queue_head(&engine->xdma_perf_wq);
#else
	init_waitqueue_head(&engine->xdma_perf_wq);
#endif
	rv = xdma_performance_submit(xdev, engine);
	if (rv < 0)
		goto err_free_perf;
	mutex_unlock(&engine->desc_lock);
	mutex_unlock(&engine->user_io_lock);
	mutex_unlock(&engine->perf_lock);
	return rv;

err_free_perf:
	if (READ_ONCE(xdev->flags) & XDEV_FLAG_QUARANTINED) {
		/* The binding owns any published cyclic resources indefinitely. */
		mutex_unlock(&engine->desc_lock);
		mutex_unlock(&engine->user_io_lock);
		mutex_unlock(&engine->perf_lock);
		return rv;
	}
	xdma_dma_owner_put(engine);
	pr_err("Failed to start dma performance, err %d\n", rv);
	spin_lock_irqsave(&engine->lock, flags);
	if (engine->xdma_perf == perf)
		engine->xdma_perf = NULL;
	spin_unlock_irqrestore(&engine->lock, flags);
	mutex_unlock(&engine->desc_lock);
	mutex_unlock(&engine->user_io_lock);
	mutex_unlock(&engine->perf_lock);
	kfree(perf);
	return rv;
}

static int ioctl_do_perf_stop(struct xdma_engine *engine, unsigned long arg)
{
	struct xdma_transfer *transfer;
	struct xdma_performance_ioctl result;
	unsigned long flags;
	int rv;

	if (!engine)
		return -EINVAL;
	mutex_lock(&engine->perf_lock);
	spin_lock_irqsave(&engine->lock, flags);
	if (!engine->xdma_perf) {
		spin_unlock_irqrestore(&engine->lock, flags);
		mutex_unlock(&engine->perf_lock);
		return -EINVAL;
	}
	get_perf_stats(engine);
	result = *engine->xdma_perf;
	transfer = engine_cyclic_stop(engine);
	spin_unlock_irqrestore(&engine->lock, flags);

	/* STOP is a request, not proof that prefetched DMA has retired.  Keep
	 * the cyclic transfer, buffer, control object and ownership references.
	 */
	xdma_device_quarantine(engine->xdev, -EIO);
	rv = copy_to_user((void __user *)arg, &result, sizeof(result));
	mutex_unlock(&engine->perf_lock);
	return rv ? -EFAULT : (transfer ? -EIO : -EINVAL);
}

static int ioctl_do_perf_get(struct xdma_engine *engine, unsigned long arg)
{
	int rc;
	struct xdma_performance_ioctl result;
	unsigned long flags;

	if (!engine) {
		pr_err("Invalid DMA engine\n");
		return -EINVAL;
	}

	dbg_perf("IOCTL_XDMA_PERF_GET\n");

	mutex_lock(&engine->perf_lock);
	spin_lock_irqsave(&engine->lock, flags);
	if (engine->xdma_perf) {
		get_perf_stats(engine);
		result = *engine->xdma_perf;
		spin_unlock_irqrestore(&engine->lock, flags);
		rc = copy_to_user((void __user *)arg, &result, sizeof(result));
	} else {
		spin_unlock_irqrestore(&engine->lock, flags);
		dbg_perf("engine->xdma_perf == NULL?\n");
		rc = -EPROTO;
	}
	mutex_unlock(&engine->perf_lock);

	if (rc) {
		dbg_perf("Error copying performance result to user\n");
		return rc < 0 ? rc : -EFAULT;
	}

	return 0;
}

static int ioctl_do_addrmode_set(struct xdma_engine *engine, unsigned long arg)
{
	return engine_addrmode_set(engine, arg);
}

static int ioctl_do_addrmode_get(struct xdma_engine *engine, unsigned long arg)
{
	int rv;
	unsigned long src;

	if (!engine) {
		pr_err("Invalid DMA engine\n");
		return -EINVAL;
	}
	src = !!engine->non_incr_addr;

	dbg_perf("IOCTL_XDMA_ADDRMODE_GET\n");
	rv = put_user(src, (int __user *)arg);

	return rv;
}

static int ioctl_do_align_get(struct xdma_engine *engine, unsigned long arg)
{
	if (!engine) {
		pr_err("Invalid DMA engine\n");
		return -EINVAL;
	}

	dbg_perf("IOCTL_XDMA_ALIGN_GET\n");
	return put_user(engine->addr_align, (int __user *)arg);
}

static long char_sgdma_ioctl(struct file *file, unsigned int cmd,
		unsigned long arg)
{
	struct xdma_cdev *xcdev = (struct xdma_cdev *)file->private_data;
	struct xdma_engine *engine;

	int rv = 0;

	rv = xcdev_check(__func__, xcdev, 1);
	if (rv < 0)
		return rv;

	engine = xcdev->engine;

	switch (cmd) {
	case IOCTL_XDMA_PERF_START:
		rv = ioctl_do_perf_start(engine, arg);
		break;
	case IOCTL_XDMA_PERF_STOP:
		rv = ioctl_do_perf_stop(engine, arg);
		break;
	case IOCTL_XDMA_PERF_GET:
		rv = ioctl_do_perf_get(engine, arg);
		break;
	case IOCTL_XDMA_ADDRMODE_SET:
		rv = ioctl_do_addrmode_set(engine, arg);
		break;
	case IOCTL_XDMA_ADDRMODE_GET:
		rv = ioctl_do_addrmode_get(engine, arg);
		break;
	case IOCTL_XDMA_ALIGN_GET:
		rv = ioctl_do_align_get(engine, arg);
		break;
	default:
		dbg_perf("Unsupported operation\n");
		rv = -EINVAL;
		break;
	}

	return rv;
}

static int char_sgdma_open(struct inode *inode, struct file *file)
{
	struct xdma_cdev *xcdev;
	struct xdma_engine *engine;
	int rv;

	rv = char_open(inode, file);
	if (rv < 0)
		return rv;

	xcdev = (struct xdma_cdev *)file->private_data;
	if (!xcdev)
		return -EINVAL;

	engine = xcdev->engine;

	if (engine->streaming && engine->dir == DMA_FROM_DEVICE) {
		mutex_lock(&engine->open_lock);
		if (engine->device_open == 1) {
			mutex_unlock(&engine->open_lock);
			return -EBUSY;
		}
		engine->device_open = 1;
		engine->eop_flush = (file->f_flags & O_TRUNC) ? 1 : 0;
		mutex_unlock(&engine->open_lock);
	}

	return 0;
}

static int char_sgdma_close(struct inode *inode, struct file *file)
{
	struct xdma_cdev *xcdev = (struct xdma_cdev *)file->private_data;
	struct xdma_engine *engine;
	int rv;

	rv = xcdev_check(__func__, xcdev, 1);
	if (rv < 0)
		return rv;

	engine = xcdev->engine;

	if (engine->streaming && engine->dir == DMA_FROM_DEVICE) {
		mutex_lock(&engine->open_lock);
		engine->device_open = 0;
		engine->eop_flush = 0;
		mutex_unlock(&engine->open_lock);
	}

	return 0;
}
static const struct file_operations sgdma_fops = {
	.owner = THIS_MODULE,
	.open = char_sgdma_open,
	.release = char_sgdma_close,
	.write = char_sgdma_write,
#if LINUX_VERSION_CODE >= KERNEL_VERSION(3, 16, 0)
	.write_iter = cdev_write_iter,
#else
	.aio_write = cdev_aio_write,
#endif
	.read = char_sgdma_read,
#if LINUX_VERSION_CODE >= KERNEL_VERSION(3, 16, 0)
	.read_iter = cdev_read_iter,
#else
	.aio_read = cdev_aio_read,
#endif
	.unlocked_ioctl = char_sgdma_ioctl,
	.llseek = char_sgdma_llseek,
};

void cdev_sgdma_init(struct xdma_cdev *xcdev)
{
	cdev_init(&xcdev->cdev, &sgdma_fops);
}
