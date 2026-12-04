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

#include <linux/err.h>
#include <linux/refcount.h>

#include "xdma_cdev.h"

static struct class *g_xdma_class;

struct kmem_cache *cdev_cache;

enum cdev_type {
	CHAR_USER,
	CHAR_CTRL,
	CHAR_XVC,
	CHAR_EVENTS,
	CHAR_XDMA_H2C,
	CHAR_XDMA_C2H,
	CHAR_BYPASS_H2C,
	CHAR_BYPASS_C2H,
	CHAR_BYPASS,
};

static const char * const devnode_names[] = {
	XDMA_NODE_NAME "%d_user",
	XDMA_NODE_NAME "%d_control",
	XDMA_NODE_NAME "%d_xvc",
	XDMA_NODE_NAME "%d_events_%d",
	XDMA_NODE_NAME "%d_h2c_%d",
	XDMA_NODE_NAME "%d_c2h_%d",
	XDMA_NODE_NAME "%d_bypass_h2c_%d",
	XDMA_NODE_NAME "%d_bypass_c2h_%d",
	XDMA_NODE_NAME "%d_bypass",
};

/* fops_put() may run after the VFS drops the final cdev reference.  Keep
 * these tables in module storage, not in the cdev's dynamically freed parent.
 */
static struct file_operations guarded_fops[ARRAY_SIZE(devnode_names)];
static bool guarded_fops_ready[ARRAY_SIZE(devnode_names)];
static DEFINE_MUTEX(guarded_fops_lock);

/* The PCI remove callback may run while a process retains a character file
 * or BAR VMA.  The cdev parent pins the wrapper; a separate xdev reference
 * pins CPU state.  The access gate drains callbacks before register teardown.
 */
static int xcdev_enter(struct xdma_cdev *xcdev)
{
	struct xdma_pci_dev *xpdev = xcdev->xpdev;

	down_read(&xpdev->access_lock);
	if (!smp_load_acquire(&xpdev->interfaces_ready) ||
	    (xpdev->xdev && (READ_ONCE(xpdev->xdev->flags) & XDEV_FLAG_QUARANTINED))) {
		up_read(&xpdev->access_lock);
		return -ENODEV;
	}
	return 0;
}

/* copy_user in an admitted file operation may fault this same BAR VMA.
 * A blocking recursive read can wait behind remove's writer, which is itself
 * waiting for that outer operation.  Fault admission must never wait.
 */
static int xcdev_enter_fault(struct xdma_cdev *xcdev)
{
	struct xdma_pci_dev *xpdev = xcdev->xpdev;

	if (!down_read_trylock(&xpdev->access_lock))
		return -ENODEV;
	if (!smp_load_acquire(&xpdev->interfaces_ready) ||
	    (xpdev->xdev && (READ_ONCE(xpdev->xdev->flags) & XDEV_FLAG_QUARANTINED))) {
		up_read(&xpdev->access_lock);
		return -ENODEV;
	}
	return 0;
}

static void xcdev_leave(struct xdma_cdev *xcdev)
{
	up_read(&xcdev->xpdev->access_lock);
}

struct xdma_bar_mapping {
	struct list_head entry;
	struct xdma_pci_dev *xpdev;
	struct xdma_cdev *xcdev;
	struct address_space *mapping;
	struct inode *inode;
	unsigned long first_pfn;
	pgoff_t first_pgoff;
	unsigned long page_count;
	refcount_t refs;
	bool revoked;
};

static void xdma_bar_vma_open(struct vm_area_struct *vma)
{
	struct xdma_bar_mapping *mapping = vma->vm_private_data;

	refcount_inc(&mapping->refs);
}

static void xdma_bar_vma_close(struct vm_area_struct *vma)
{
	struct xdma_bar_mapping *mapping = vma->vm_private_data;
	struct xdma_pci_dev *xpdev = mapping->xpdev;
	bool release;

	mutex_lock(&xpdev->mappings_lock);
	release = refcount_dec_and_test(&mapping->refs);
	if (release)
		list_del(&mapping->entry);
	mutex_unlock(&xpdev->mappings_lock);
	if (release) {
		iput(mapping->inode);
		kfree(mapping);
	}
}

static vm_fault_t xdma_bar_vma_fault(struct vm_fault *vmf)
{
	struct vm_area_struct *vma = vmf->vma;
	struct xdma_bar_mapping *mapping = vma->vm_private_data;
	pgoff_t offset;
	vm_fault_t rv;

	if (vmf->pgoff < mapping->first_pgoff)
		return VM_FAULT_SIGBUS;
	offset = vmf->pgoff - mapping->first_pgoff;
	if (offset >= mapping->page_count || xcdev_enter_fault(mapping->xcdev))
		return VM_FAULT_SIGBUS;
	/* Faults run after VFS has published the VMA in the file mapping.
	 * Therefore every installed PFN is covered by removal's revocation.
	 * Eager insertion in mmap can escape a concurrent unmap_mapping_range
	 * before that publication, even when the mmap callback is gated.
	 */
	rv = vmf_insert_pfn(vma, vmf->address, mapping->first_pfn + offset);
	xcdev_leave(mapping->xcdev);
	return rv;
}

static const struct vm_operations_struct xdma_bar_vm_ops = {
	.open = xdma_bar_vma_open,
	.close = xdma_bar_vma_close,
	.fault = xdma_bar_vma_fault,
};

int xdma_cdev_track_bar_mapping(struct file *file, struct vm_area_struct *vma,
				u64 phys)
{
	struct xdma_cdev *xcdev = file->private_data;
	struct xdma_bar_mapping *mapping;
	unsigned long pages = (vma->vm_end - vma->vm_start) >> PAGE_SHIFT;
	u64 first_pfn = phys >> PAGE_SHIFT;

	/* vmf_insert_pfn requires a non-COW PFNMAP.  Shared BAR mappings used
	 * by the device ABI remain supported; private writable aliases do not.
	 */
	if ((vma->vm_flags & (VM_SHARED | VM_MAYWRITE)) == VM_MAYWRITE ||
	    !pages || first_pfn > ULONG_MAX || pages - 1 > ULONG_MAX - first_pfn)
		return -EINVAL;
	if (WARN_ON(vma->vm_ops || vma->vm_private_data))
		return -EINVAL;
	mapping = kzalloc(sizeof(*mapping), GFP_KERNEL);
	if (!mapping)
		return -ENOMEM;
	mapping->inode = igrab(file->f_mapping->host);
	if (!mapping->inode) {
		kfree(mapping);
		return -ENODEV;
	}
	mapping->xpdev = xcdev->xpdev;
	mapping->xcdev = xcdev;
	mapping->mapping = file->f_mapping;
	mapping->first_pfn = first_pfn;
	mapping->first_pgoff = vma->vm_pgoff;
	mapping->page_count = pages;
	refcount_set(&mapping->refs, 1);
	mutex_lock(&xcdev->xpdev->mappings_lock);
	list_add_tail(&mapping->entry, &xcdev->xpdev->mappings);
	mutex_unlock(&xcdev->xpdev->mappings_lock);
	vma->vm_private_data = mapping;
	vma->vm_ops = &xdma_bar_vm_ops;
	return 0;
}

static int guarded_open(struct inode *inode, struct file *file)
{
	struct xdma_cdev *xcdev = container_of(inode->i_cdev,
					      struct xdma_cdev, cdev);
	int rv = xcdev_enter(xcdev);

	if (rv)
		return rv;
	rv = xcdev->backend_fops->open(inode, file);
	xcdev_leave(xcdev);
	return rv;
}

static int guarded_release(struct inode *inode, struct file *file)
{
	struct xdma_cdev *xcdev = file->private_data;
	int rv = 0;

	down_read(&xcdev->xpdev->access_lock);
	/* These backends only clear per-engine open state.  Teardown already
	 * owns that state once admission closes; do not touch destroyed engines.
	 */
	if (smp_load_acquire(&xcdev->xpdev->interfaces_ready) &&
	    xcdev->backend_fops->release)
		rv = xcdev->backend_fops->release(inode, file);
	file->private_data = NULL;
	xcdev_leave(xcdev);
	return rv;
}

static ssize_t guarded_read(struct file *file, char __user *buf,
			    size_t count, loff_t *pos)
{
	struct xdma_cdev *xcdev = file->private_data;
	ssize_t rv = xcdev_enter(xcdev);

	if (rv)
		return rv;
	rv = xcdev->backend_fops->read(file, buf, count, pos);
	xcdev_leave(xcdev);
	return rv;
}

static ssize_t guarded_write(struct file *file, const char __user *buf,
			     size_t count, loff_t *pos)
{
	struct xdma_cdev *xcdev = file->private_data;
	ssize_t rv = xcdev_enter(xcdev);

	if (rv)
		return rv;
	rv = xcdev->backend_fops->write(file, buf, count, pos);
	xcdev_leave(xcdev);
	return rv;
}

#if LINUX_VERSION_CODE >= KERNEL_VERSION(3, 16, 0)
static ssize_t guarded_read_iter(struct kiocb *iocb, struct iov_iter *iter)
{
	struct xdma_cdev *xcdev = iocb->ki_filp->private_data;
	ssize_t rv = xcdev_enter(xcdev);

	if (rv)
		return rv;
	rv = xcdev->backend_fops->read_iter(iocb, iter);
	xcdev_leave(xcdev);
	return rv;
}

static ssize_t guarded_write_iter(struct kiocb *iocb, struct iov_iter *iter)
{
	struct xdma_cdev *xcdev = iocb->ki_filp->private_data;
	ssize_t rv = xcdev_enter(xcdev);

	if (rv)
		return rv;
	rv = xcdev->backend_fops->write_iter(iocb, iter);
	xcdev_leave(xcdev);
	return rv;
}
#endif

static long guarded_ioctl(struct file *file, unsigned int cmd,
			  unsigned long arg)
{
	struct xdma_cdev *xcdev = file->private_data;
	long rv = xcdev_enter(xcdev);

	if (rv)
		return rv;
	rv = xcdev->backend_fops->unlocked_ioctl(file, cmd, arg);
	xcdev_leave(xcdev);
	return rv;
}

static loff_t guarded_llseek(struct file *file, loff_t off, int whence)
{
	struct xdma_cdev *xcdev = file->private_data;
	loff_t rv = xcdev_enter(xcdev);

	if (rv)
		return rv;
	rv = xcdev->backend_fops->llseek(file, off, whence);
	xcdev_leave(xcdev);
	return rv;
}

static __poll_t guarded_poll(struct file *file, poll_table *wait)
{
	struct xdma_cdev *xcdev = file->private_data;
	__poll_t mask;

	if (xcdev_enter(xcdev))
		return EPOLLERR | EPOLLHUP;
	mask = xcdev->backend_fops->poll ?
		xcdev->backend_fops->poll(file, wait) : DEFAULT_POLLMASK;
	xcdev_leave(xcdev);
	return mask;
}

static int guarded_mmap(struct file *file, struct vm_area_struct *vma)
{
	struct xdma_cdev *xcdev = file->private_data;
	int rv = xcdev_enter(xcdev);

	if (rv)
		return rv;
	rv = xcdev->backend_fops->mmap(file, vma);
	xcdev_leave(xcdev);
	return rv;
}

static void xcdev_guard_operations(struct xdma_cdev *xcdev, enum cdev_type type)
{
	const struct file_operations *ops = xcdev->cdev.ops;
	struct file_operations *guard = &guarded_fops[type];

	xcdev->backend_fops = ops;
	mutex_lock(&guarded_fops_lock);
	if (guarded_fops_ready[type])
		goto ready;
	*guard = *ops;
	guard->open = guarded_open;
	guard->release = guarded_release;
	if (ops->read)
		guard->read = guarded_read;
	if (ops->write)
		guard->write = guarded_write;
#if LINUX_VERSION_CODE >= KERNEL_VERSION(3, 16, 0)
	if (ops->read_iter)
		guard->read_iter = guarded_read_iter;
	if (ops->write_iter)
		guard->write_iter = guarded_write_iter;
#endif
	if (ops->unlocked_ioctl)
		guard->unlocked_ioctl = guarded_ioctl;
	if (ops->llseek)
		guard->llseek = guarded_llseek;
	guard->poll = guarded_poll;
	if (ops->mmap)
		guard->mmap = guarded_mmap;
	guarded_fops_ready[type] = true;
ready:
	xcdev->cdev.ops = guard;
	mutex_unlock(&guarded_fops_lock);
}

/* Return with the writer held until the caller has torn down the device. */
void xpdev_stop_access(struct xdma_pci_dev *xpdev)
{
	struct xdma_bar_mapping *mapping;
	struct address_space *space;
	struct inode *inode;
	int i;

	smp_store_release(&xpdev->interfaces_ready, false);
	if (xpdev->xdev)
		for (i = 0; i < MAX_USER_IRQ; i++)
			wake_up_interruptible_all(&xpdev->xdev->user_irq[i].events_wq);

	/* Existing synchronous DMA operations keep their own completion path.
	 * This wait must not be replaced by a stop-bit sample or CPU work drain.
	 */
	down_write(&xpdev->access_lock);
	for (;;) {
		mutex_lock(&xpdev->mappings_lock);
		if (list_empty(&xpdev->mappings)) {
			mutex_unlock(&xpdev->mappings_lock);
			break;
		}
		mapping = list_first_entry(&xpdev->mappings,
					   struct xdma_bar_mapping, entry);
		if (mapping->revoked) {
			mutex_unlock(&xpdev->mappings_lock);
			break;
		}
		mapping->revoked = true;
		list_move_tail(&mapping->entry, &xpdev->mappings);
		inode = mapping->inode;
		space = mapping->mapping;
		ihold(inode);
		mutex_unlock(&xpdev->mappings_lock);

		/* Never hold mappings_lock across MM's i_mmap locking or inode
		 * release: VMA close may need the same lock.  The extra inode
		 * reference keeps the address_space alive if the last VMA closes.
		 */
		unmap_mapping_range(space, 0, 0, 1);
		iput(inode);
	}
}

#ifdef __XDMA_SYSFS__
ssize_t xdma_dev_instance_show(struct device *dev,
		struct device_attribute *attr,
		char *buf)
{
	struct xdma_pci_dev *xpdev =
		(struct xdma_pci_dev *)dev_get_drvdata(dev);

	return snprintf(buf, PAGE_SIZE, "%d\t%d\n",
			xpdev->major, xpdev->xdev->idx);
}

static DEVICE_ATTR_RO(xdma_dev_instance);
#endif

static int config_kobject(struct xdma_cdev *xcdev, enum cdev_type type)
{
	int rv = -EINVAL;
	struct xdma_dev *xdev = xcdev->xdev;
	struct xdma_engine *engine = xcdev->engine;

	switch (type) {
	case CHAR_XDMA_H2C:
	case CHAR_XDMA_C2H:
	case CHAR_BYPASS_H2C:
	case CHAR_BYPASS_C2H:
		if (!engine) {
			pr_err("Invalid DMA engine\n");
			return rv;
		}
		rv = kobject_set_name(&xcdev->cdev.kobj, devnode_names[type],
			xdev->idx, engine->channel);
		break;
	case CHAR_BYPASS:
	case CHAR_USER:
	case CHAR_CTRL:
	case CHAR_XVC:
		rv = kobject_set_name(&xcdev->cdev.kobj, devnode_names[type],
			xdev->idx);
		break;
	case CHAR_EVENTS:
		rv = kobject_set_name(&xcdev->cdev.kobj, devnode_names[type],
			xdev->idx, xcdev->bar);
		break;
	default:
		pr_warn("%s: UNKNOWN type 0x%x.\n", __func__, type);
		break;
	}

	if (rv)
		pr_err("%s: type 0x%x, failed %d.\n", __func__, type, rv);
	return rv;
}

int xcdev_check(const char *fname, struct xdma_cdev *xcdev, bool check_engine)
{
	struct xdma_dev *xdev;

	if (!xcdev || xcdev->magic != MAGIC_CHAR) {
		pr_info("%s, xcdev 0x%p, magic 0x%lx.\n",
			fname, xcdev, xcdev ? xcdev->magic : 0xFFFFFFFF);
		return -EINVAL;
	}

	xdev = xcdev->xdev;
	if (!xdev || xdev->magic != MAGIC_DEVICE) {
		pr_info("%s, xdev 0x%p, magic 0x%lx.\n",
			fname, xdev, xdev ? xdev->magic : 0xFFFFFFFF);
		return -EINVAL;
	}

	if (check_engine) {
		struct xdma_engine *engine = xcdev->engine;

		if (!engine || engine->magic != MAGIC_ENGINE) {
			pr_info("%s, engine 0x%p, magic 0x%lx.\n", fname,
				engine, engine ? engine->magic : 0xFFFFFFFF);
			return -EINVAL;
		}
	}

	return 0;
}

int char_open(struct inode *inode, struct file *file)
{
	struct xdma_cdev *xcdev;

	/* pointer to containing structure of the character device inode */
	xcdev = container_of(inode->i_cdev, struct xdma_cdev, cdev);
	if (xcdev->magic != MAGIC_CHAR) {
		pr_err("xcdev 0x%p inode 0x%lx magic mismatch 0x%lx\n",
			xcdev, inode->i_ino, xcdev->magic);
		return -EINVAL;
	}
	if (!smp_load_acquire(&xcdev->xpdev->interfaces_ready))
		return -ENODEV;

	/* create a reference to our char device in the opened file */
	file->private_data = xcdev;

	return 0;
}

/*
 * Called when the device goes from used to unused.
 */
int char_close(struct inode *inode, struct file *file)
{
	struct xdma_dev *xdev;
	struct xdma_cdev *xcdev = (struct xdma_cdev *)file->private_data;

	if (!xcdev) {
		pr_err("char device with inode 0x%lx xcdev NULL\n",
			inode->i_ino);
		return -EINVAL;
	}

	if (xcdev->magic != MAGIC_CHAR) {
		pr_err("xcdev 0x%p magic mismatch 0x%lx\n",
				xcdev, xcdev->magic);
		return -EINVAL;
	}

	/* fetch device specific data stored earlier during open */
	xdev = xcdev->xdev;
	if (!xdev) {
		pr_err("char device with inode 0x%lx xdev NULL\n",
			inode->i_ino);
		return -EINVAL;
	}

	if (xdev->magic != MAGIC_DEVICE) {
		pr_err("xdev 0x%p magic mismatch 0x%lx\n", xdev, xdev->magic);
		return -EINVAL;
	}

	return 0;
}

/* create_xcdev() -- create a character device interface to data or control bus
 *
 * If at least one SG DMA engine is specified, the character device interface
 * is coupled to the SG DMA file operations which operate on the data bus. If
 * no engines are specified, the interface is coupled with the control bus.
 */

static int create_sys_device(struct xdma_cdev *xcdev, enum cdev_type type)
{
	struct xdma_dev *xdev = xcdev->xdev;
	struct xdma_engine *engine = xcdev->engine;
	int last_param;

	if (type == CHAR_EVENTS)
		last_param = xcdev->bar;
	else
		last_param = engine ? engine->channel : 0;

	xcdev->sys_device = device_create(g_xdma_class, &xdev->pdev->dev,
		xcdev->cdevno, NULL, devnode_names[type], xdev->idx,
		last_param);

	if (IS_ERR_OR_NULL(xcdev->sys_device)) {
		int rv = xcdev->sys_device ? PTR_ERR(xcdev->sys_device) : -ENODEV;

		pr_err("device_create(%s) failed\n", devnode_names[type]);
		xcdev->sys_device = NULL;
		return rv;
	}

	return 0;
}

static void destroy_xcdev(struct xdma_cdev *xcdev)
{
	if (!xcdev->registered)
		return;

	if (xcdev->sys_device) {
		device_destroy(g_xdma_class, xcdev->cdevno);
		xcdev->sys_device = NULL;
	}

	cdev_del(&xcdev->cdev);
	xcdev->registered = false;
}

static int create_xcdev(struct xdma_pci_dev *xpdev, struct xdma_cdev *xcdev,
			int bar, struct xdma_engine *engine,
			enum cdev_type type)
{
	int rv;
	int minor;
	struct xdma_dev *xdev = xpdev->xdev;
	dev_t dev;

	spin_lock_init(&xcdev->lock);
	/* new instance? */
	if (!xpdev->major) {
		/* allocate a dynamically allocated char device node */
		int rv = alloc_chrdev_region(&dev, XDMA_MINOR_BASE,
					XDMA_MINOR_COUNT, XDMA_NODE_NAME);

		if (rv) {
			pr_err("unable to allocate cdev region %d.\n", rv);
			return rv;
		}
		xpdev->major = MAJOR(dev);
	}

	/*
	 * do not register yet, create kobjects and name them,
	 */
	xcdev->magic = MAGIC_CHAR;
	xcdev->xpdev = xpdev;
	xcdev->xdev = xdev;
	xcdev->engine = engine;
	xcdev->bar = bar;

	switch (type) {
	case CHAR_USER:
	case CHAR_CTRL:
		/* minor number is type index for non-SGDMA interfaces */
		minor = type;
		cdev_ctrl_init(xcdev);
		break;
	case CHAR_XVC:
		/* minor number is type index for non-SGDMA interfaces */
		minor = type;
		cdev_xvc_init(xcdev);
		break;
	case CHAR_XDMA_H2C:
		minor = 32 + engine->channel;
		cdev_sgdma_init(xcdev);
		break;
	case CHAR_XDMA_C2H:
		minor = 36 + engine->channel;
		cdev_sgdma_init(xcdev);
		break;
	case CHAR_EVENTS:
		minor = 10 + bar;
		cdev_event_init(xcdev);
		break;
	case CHAR_BYPASS_H2C:
		minor = 64 + engine->channel;
		cdev_bypass_init(xcdev);
		break;
	case CHAR_BYPASS_C2H:
		minor = 68 + engine->channel;
		cdev_bypass_init(xcdev);
		break;
	case CHAR_BYPASS:
		minor = 100;
		cdev_bypass_init(xcdev);
		break;
	default:
		pr_info("type 0x%x NOT supported.\n", type);
		return -EINVAL;
	}
	xcdev->cdevno = MKDEV(xpdev->major, minor);
	xcdev_guard_operations(xcdev, type);
	xcdev->cdev.owner = THIS_MODULE;
	rv = config_kobject(xcdev, type);
	if (rv < 0)
		goto put_cdev;

	/* Keep the embedded cdev alive until the VFS drops its references. */
	cdev_set_parent(&xcdev->cdev, &xpdev->cdev_lifetime);
	/* bring character device live */
	rv = cdev_add(&xcdev->cdev, xcdev->cdevno, 1);
	if (rv < 0) {
		pr_err("cdev_add failed %d, type 0x%x.\n", rv, type);
		/* cdev_add() only takes the parent's reference on success. */
		xcdev->cdev.kobj.parent = NULL;
		goto put_cdev;
	}
	xcdev->registered = true;

	dbg_init("xcdev 0x%p, %u:%u, %s, type 0x%x.\n",
		xcdev, xpdev->major, minor, xcdev->cdev.kobj.name, type);

	/* create device on our class */
	if (g_xdma_class) {
		rv = create_sys_device(xcdev, type);
		if (rv < 0) {
			destroy_xcdev(xcdev);
			return rv;
		}
	}

	return 0;

put_cdev:
	kobject_put(&xcdev->cdev.kobj);
	return rv;
}

void xpdev_destroy_interfaces(struct xdma_pci_dev *xpdev)
{
	int i;

	smp_store_release(&xpdev->interfaces_ready, false);
#ifdef __XDMA_SYSFS__
	device_remove_file(&xpdev->pdev->dev, &dev_attr_xdma_dev_instance);
#endif
	for (i = 0; i < xpdev->h2c_channel_max; i++) {
		destroy_xcdev(&xpdev->sgdma_h2c_cdev[i]);
		destroy_xcdev(&xpdev->bypass_h2c_cdev[i]);
	}
	for (i = 0; i < xpdev->c2h_channel_max; i++) {
		destroy_xcdev(&xpdev->sgdma_c2h_cdev[i]);
		destroy_xcdev(&xpdev->bypass_c2h_cdev[i]);
	}
	for (i = 0; i < xpdev->user_max; i++)
		destroy_xcdev(&xpdev->events_cdev[i]);

	destroy_xcdev(&xpdev->ctrl_cdev);
	destroy_xcdev(&xpdev->user_cdev);
	destroy_xcdev(&xpdev->xvc_cdev);
	destroy_xcdev(&xpdev->bypass_cdev_base);

	if (xpdev->major) {
		unregister_chrdev_region(MKDEV(xpdev->major, XDMA_MINOR_BASE),
					 XDMA_MINOR_COUNT);
		xpdev->major = 0;
	}
}

int xpdev_create_interfaces(struct xdma_pci_dev *xpdev)
{
	struct xdma_dev *xdev = xpdev->xdev;
	struct xdma_engine *engine;
	int i;
	int rv = 0;

	/* initialize control character device */
	rv = create_xcdev(xpdev, &xpdev->ctrl_cdev, xdev->config_bar_idx,
			NULL, CHAR_CTRL);
	if (rv < 0) {
		pr_err("create_char(ctrl_cdev) failed\n");
		return rv;
	}


	/* initialize events character device */
	for (i = 0; i < xpdev->user_max; i++) {
		rv = create_xcdev(xpdev, &xpdev->events_cdev[i], i, NULL,
			CHAR_EVENTS);
		if (rv < 0) {
			pr_err("create char event %d failed, %d.\n", i, rv);
			return rv;
		}
	}


	/* iterate over channels */
	for (i = 0; i < xpdev->h2c_channel_max; i++) {
		engine = &xdev->engine_h2c[i];

		if (engine->magic != MAGIC_ENGINE)
			continue;

		rv = create_xcdev(xpdev, &xpdev->sgdma_h2c_cdev[i], i, engine,
				 CHAR_XDMA_H2C);
		if (rv < 0) {
			pr_err("create char h2c %d failed, %d.\n", i, rv);
			return rv;
		}
	}

	for (i = 0; i < xpdev->c2h_channel_max; i++) {
		engine = &xdev->engine_c2h[i];

		if (engine->magic != MAGIC_ENGINE)
			continue;

		rv = create_xcdev(xpdev, &xpdev->sgdma_c2h_cdev[i], i, engine,
				 CHAR_XDMA_C2H);
		if (rv < 0) {
			pr_err("create char c2h %d failed, %d.\n", i, rv);
			return rv;
		}
	}


	/* Initialize Bypass Character Device */
	if (xdev->bypass_bar_idx > 0) {
		for (i = 0; i < xpdev->h2c_channel_max; i++) {
			engine = &xdev->engine_h2c[i];

			if (engine->magic != MAGIC_ENGINE)
				continue;

			rv = create_xcdev(xpdev, &xpdev->bypass_h2c_cdev[i], i,
					engine, CHAR_BYPASS_H2C);
			if (rv < 0) {
				pr_err("create h2c %d bypass I/F failed, %d.\n",
					i, rv);
				return rv;
			}
		}

		for (i = 0; i < xpdev->c2h_channel_max; i++) {
			engine = &xdev->engine_c2h[i];

			if (engine->magic != MAGIC_ENGINE)
				continue;

			rv = create_xcdev(xpdev, &xpdev->bypass_c2h_cdev[i], i,
					engine, CHAR_BYPASS_C2H);
			if (rv < 0) {
				pr_err("create c2h %d bypass I/F failed, %d.\n",
					i, rv);
				return rv;
			}
		}

		rv = create_xcdev(xpdev, &xpdev->bypass_cdev_base,
				xdev->bypass_bar_idx, NULL, CHAR_BYPASS);
		if (rv < 0) {
			pr_err("create bypass failed %d.\n", rv);
			return rv;
		}

	}

	/* initialize user character device */
	if (xdev->user_bar_idx >= 0) {
		rv = create_xcdev(xpdev, &xpdev->user_cdev, xdev->user_bar_idx,
			NULL, CHAR_USER);
		if (rv < 0) {
			pr_err("create_char(user_cdev) failed\n");
			return rv;
		}


		/* xvc */
		rv = create_xcdev(xpdev, &xpdev->xvc_cdev, xdev->user_bar_idx,
				 NULL, CHAR_XVC);
		if (rv < 0) {
			pr_err("create xvc failed, %d.\n", rv);
			return rv;
		}

	}

#ifdef __XDMA_SYSFS__
	/* sys file */
	rv = device_create_file(&xpdev->pdev->dev,
				&dev_attr_xdma_dev_instance);
	if (rv) {
		pr_err("Failed to create device file\n");
		return rv;
	}
#endif

	return 0;
}

int xdma_cdev_init(void)
{
#if LINUX_VERSION_CODE < KERNEL_VERSION(6, 4, 0)
	g_xdma_class = class_create(THIS_MODULE, XDMA_NODE_NAME);
#else
	g_xdma_class = class_create(XDMA_NODE_NAME);
#endif
	if (IS_ERR(g_xdma_class)) {
		dbg_init(XDMA_NODE_NAME ": failed to create class");
		return -EINVAL;
	}

	/* using kmem_cache_create to enable sequential cleanup */
	cdev_cache = kmem_cache_create("cdev_cache",
					sizeof(struct cdev_async_io), 0,
					SLAB_HWCACHE_ALIGN, NULL);

	if (!cdev_cache) {
		pr_info("memory allocation for cdev_cache failed. OOM\n");
		return -ENOMEM;
	}

	return 0;
}

void xdma_cdev_cleanup(void)
{
	if (cdev_cache)
		kmem_cache_destroy(cdev_cache);

	if (g_xdma_class)
		class_destroy(g_xdma_class);
}
