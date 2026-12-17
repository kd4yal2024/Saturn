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

#include <linux/ioctl.h>
#include <linux/types.h>
#include <linux/errno.h>
#include <linux/aer.h>
/* include early, to verify it depends only on the headers above */
#include "libxdma_api.h"
#include "libxdma.h"
#include "xdma_mod.h"
#include "xdma_cdev.h"
#include "version.h"

#define DRV_MODULE_NAME		"xdma"
#define DRV_MODULE_DESC		"Xilinx XDMA Reference Driver"

static char version[] =
	DRV_MODULE_DESC " " DRV_MODULE_NAME " v" DRV_MODULE_VERSION "\n";

MODULE_AUTHOR("Xilinx, Inc.");
MODULE_DESCRIPTION(DRV_MODULE_DESC);
MODULE_VERSION(DRV_MODULE_VERSION);
MODULE_LICENSE("Dual BSD/GPL");
#ifdef XDMA_HARDENING_OFFLINE
MODULE_INFO(saturn_xdma, "offline");
#else
MODULE_INFO(saturn_xdma, "state-v1");
#endif

/* SECTION: Module global variables */

static const struct pci_device_id pci_ids[] = {
	{ PCI_DEVICE(0x10ee, 0x9048), },
	{ PCI_DEVICE(0x10ee, 0x9044), },
	{ PCI_DEVICE(0x10ee, 0x9042), },
	{ PCI_DEVICE(0x10ee, 0x9041), },
	{ PCI_DEVICE(0x10ee, 0x903f), },
	{ PCI_DEVICE(0x10ee, 0x9038), },
	{ PCI_DEVICE(0x10ee, 0x9028), },
	{ PCI_DEVICE(0x10ee, 0x9018), },
	{ PCI_DEVICE(0x10ee, 0x9034), },
	{ PCI_DEVICE(0x10ee, 0x9024), },
	{ PCI_DEVICE(0x10ee, 0x9014), },
	{ PCI_DEVICE(0x10ee, 0x9032), },
	{ PCI_DEVICE(0x10ee, 0x9022), },
	{ PCI_DEVICE(0x10ee, 0x9012), },
	{ PCI_DEVICE(0x10ee, 0x9031), },
	{ PCI_DEVICE(0x10ee, 0x9021), },
	{ PCI_DEVICE(0x10ee, 0x9011), },

	{ PCI_DEVICE(0x10ee, 0x8011), },
	{ PCI_DEVICE(0x10ee, 0x8012), },
	{ PCI_DEVICE(0x10ee, 0x8014), },
	{ PCI_DEVICE(0x10ee, 0x8018), },
	{ PCI_DEVICE(0x10ee, 0x8021), },
	{ PCI_DEVICE(0x10ee, 0x8022), },
	{ PCI_DEVICE(0x10ee, 0x8024), },
	{ PCI_DEVICE(0x10ee, 0x8028), },
	{ PCI_DEVICE(0x10ee, 0x8031), },
	{ PCI_DEVICE(0x10ee, 0x8032), },
	{ PCI_DEVICE(0x10ee, 0x8034), },
	{ PCI_DEVICE(0x10ee, 0x8038), },

	{ PCI_DEVICE(0x10ee, 0x7011), },
	{ PCI_DEVICE(0x10ee, 0x7012), },
	{ PCI_DEVICE(0x10ee, 0x7014), },
	{ PCI_DEVICE(0x10ee, 0x7018), },
	{ PCI_DEVICE(0x10ee, 0x7021), },
	{ PCI_DEVICE(0x10ee, 0x7022), },
	{ PCI_DEVICE(0x10ee, 0x7024), },
	{ PCI_DEVICE(0x10ee, 0x7028), },
	{ PCI_DEVICE(0x10ee, 0x7031), },
	{ PCI_DEVICE(0x10ee, 0x7032), },
	{ PCI_DEVICE(0x10ee, 0x7034), },
	{ PCI_DEVICE(0x10ee, 0x7038), },

	{ PCI_DEVICE(0x10ee, 0x6828), },
	{ PCI_DEVICE(0x10ee, 0x6830), },
	{ PCI_DEVICE(0x10ee, 0x6928), },
	{ PCI_DEVICE(0x10ee, 0x6930), },
	{ PCI_DEVICE(0x10ee, 0x6A28), },
	{ PCI_DEVICE(0x10ee, 0x6A30), },
	{ PCI_DEVICE(0x10ee, 0x6D30), },

	{ PCI_DEVICE(0x10ee, 0x4808), },
	{ PCI_DEVICE(0x10ee, 0x4828), },
	{ PCI_DEVICE(0x10ee, 0x4908), },
	{ PCI_DEVICE(0x10ee, 0x4A28), },
	{ PCI_DEVICE(0x10ee, 0x4B28), },

	{ PCI_DEVICE(0x10ee, 0x2808), },

#ifdef INTERNAL_TESTING
	{ PCI_DEVICE(0x1d0f, 0x1042), 0},
#endif
	/* aws */
	{ PCI_DEVICE(0x1d0f, 0xf000), },
	{ PCI_DEVICE(0x1d0f, 0xf001), },

	{0,}
};
MODULE_DEVICE_TABLE(pci, pci_ids);

static void xpdev_release(struct kobject *kobj)
{
	struct xdma_pci_dev *xpdev =
		container_of(kobj, struct xdma_pci_dev, cdev_lifetime);

	/* The cdev parent reference outlives open files and their VMAs. */
	xdma_device_put(xpdev->xdev);
	kfree(xpdev);
}

static const struct kobj_type xpdev_ktype = {
	.release = xpdev_release,
};

static void xpdev_fault_work(struct work_struct *work)
{
	struct xdma_pci_dev *xpdev =
		container_of(work, struct xdma_pci_dev, fault_work);

	xpdev_stop_access(xpdev);
	up_write(&xpdev->access_lock);
}

static void xpdev_fault_notify(void *context)
{
	struct xdma_pci_dev *xpdev = context;
	unsigned long flags;
	int i;

	/* The PCI binding owns this work until remove cancels it.  Serialize
	 * scheduling against removal before it starts draining operations.
	 */
	spin_lock_irqsave(&xpdev->fault_lock, flags);
	smp_store_release(&xpdev->interfaces_ready, false);
	if (!xpdev->removing)
		schedule_work(&xpdev->fault_work);
	spin_unlock_irqrestore(&xpdev->fault_lock, flags);
	for (i = 0; i < MAX_USER_IRQ; i++)
		wake_up_interruptible_all(&xpdev->xdev->user_irq[i].events_wq);
}

static void xpdev_free(struct xdma_pci_dev *xpdev)
{
	struct xdma_dev *xdev = xpdev->xdev;
	unsigned long flags;

	spin_lock_irqsave(&xpdev->fault_lock, flags);
	xpdev->removing = true;
	smp_store_release(&xpdev->interfaces_ready, false);
	spin_unlock_irqrestore(&xpdev->fault_lock, flags);
	xdma_device_begin_remove(xdev);
	cancel_work_sync(&xpdev->fault_work);

	pr_info("xpdev 0x%p, destroy_interfaces, xdev 0x%p.\n", xpdev, xdev);
	xpdev_stop_access(xpdev);
	xpdev_destroy_interfaces(xpdev);
	pr_info("xpdev 0x%p, xdev 0x%p xdma_device_close.\n", xpdev, xdev);
	xdma_device_close(xpdev->pdev, xdev);
	if (xdev) {
		xdev->fault_notify = NULL;
		xdev->fault_context = NULL;
	}
	up_write(&xpdev->access_lock);
	kobject_put(&xpdev->cdev_lifetime);
}

static struct xdma_pci_dev *xpdev_alloc(struct pci_dev *pdev)
{
	struct xdma_pci_dev *xpdev = kmalloc(sizeof(*xpdev), GFP_KERNEL);

	if (!xpdev)
		return NULL;
	memset(xpdev, 0, sizeof(*xpdev));

	xpdev->magic = MAGIC_DEVICE;
	init_rwsem(&xpdev->access_lock);
	spin_lock_init(&xpdev->fault_lock);
	INIT_WORK(&xpdev->fault_work, xpdev_fault_work);
	mutex_init(&xpdev->mappings_lock);
	INIT_LIST_HEAD(&xpdev->mappings);
	xpdev->pdev = pdev;
	xpdev->user_max = MAX_USER_IRQ;
	xpdev->h2c_channel_max = XDMA_CHANNEL_NUM_MAX;
	xpdev->c2h_channel_max = XDMA_CHANNEL_NUM_MAX;

	kobject_init(&xpdev->cdev_lifetime, &xpdev_ktype);
	return xpdev;
}

static u32 xdma_user_irq_mask(int count)
{
	if (count <= 0 || count > 32)
		return 0;
	return U32_MAX >> (32 - count);
}

static int probe_one(struct pci_dev *pdev, const struct pci_device_id *id)
{
	int rv = 0;
	struct xdma_pci_dev *xpdev = NULL;
	struct xdma_dev *xdev;
	void *hndl;

#ifdef XDMA_HARDENING_OFFLINE
	/* Permit fixture loads without claiming any PCI device. */
	return -EOPNOTSUPP;
#endif

	xpdev = xpdev_alloc(pdev);
	if (!xpdev)
		return -ENOMEM;

	hndl = xdma_device_open(DRV_MODULE_NAME, pdev, &xpdev->user_max,
			&xpdev->h2c_channel_max, &xpdev->c2h_channel_max);
	if (!hndl) {
		rv = -EINVAL;
		goto err_out;
	}
	xpdev->xdev = hndl;
	/* Separate the PCI binding's reference from the cdev lifetime. */
	xdma_device_get(xpdev->xdev);
	xpdev->xdev->fault_context = xpdev;
	xpdev->xdev->fault_notify = xpdev_fault_notify;

	if (xpdev->user_max < 0 || xpdev->user_max > MAX_USER_IRQ) {
		pr_err("Maximum users limit reached\n");
		rv = -EINVAL;
		goto err_out;
	}

	if (xpdev->h2c_channel_max > XDMA_CHANNEL_NUM_MAX) {
		pr_err("Maximun H2C channel limit reached\n");
		rv = -EINVAL;
		goto err_out;
	}

	if (xpdev->c2h_channel_max > XDMA_CHANNEL_NUM_MAX) {
		pr_err("Maximun C2H channel limit reached\n");
		rv = -EINVAL;
		goto err_out;
	}

	if (!xpdev->h2c_channel_max && !xpdev->c2h_channel_max)
		pr_warn("NO engine found!\n");

	if (xpdev->user_max) {
		u32 mask = xdma_user_irq_mask(xpdev->user_max);

		rv = xdma_user_isr_enable(hndl, mask);
		if (rv)
			goto err_out;
	}

	/* make sure no duplicate */
	xdev = xdev_find_by_pdev(pdev);
	if (!xdev) {
		pr_warn("NO xdev found!\n");
		rv =  -EINVAL;
		goto err_out;
	}

	if (hndl != xdev) {
		pr_err("xdev handle mismatch\n");
		rv =  -EINVAL;
		goto err_out;
	}

	pr_info("%s xdma%d, pdev 0x%p, xdev 0x%p, 0x%p, usr %d, ch %d,%d.\n",
		dev_name(&pdev->dev), xdev->idx, pdev, xpdev, xdev,
		xpdev->user_max, xpdev->h2c_channel_max,
		xpdev->c2h_channel_max);

	rv = xpdev_create_interfaces(xpdev);
	if (rv)
		goto err_out;

	dev_set_drvdata(&pdev->dev, xpdev);
	smp_store_release(&xpdev->interfaces_ready, true);

	return 0;

err_out:
	pr_err("pdev 0x%p, err %d.\n", pdev, rv);
	xpdev_free(xpdev);
	return rv;
}

static void remove_one(struct pci_dev *pdev)
{
	struct xdma_pci_dev *xpdev;

	if (!pdev)
		return;

	xpdev = dev_get_drvdata(&pdev->dev);
	if (!xpdev)
		return;

	pr_info("pdev 0x%p, xdev 0x%p, 0x%p.\n",
		pdev, xpdev, xpdev->xdev);
	xpdev_free(xpdev);

	dev_set_drvdata(&pdev->dev, NULL);
}

static pci_ers_result_t xdma_error_detected(struct pci_dev *pdev,
						pci_channel_state_t state)
{
	struct xdma_pci_dev *xpdev = dev_get_drvdata(&pdev->dev);

	dev_err(&pdev->dev, "PCI error state %d; fencing DMA until full power cycle\n",
		state);
	if (xpdev && xpdev->xdev)
		xdma_device_pci_fault(xpdev->xdev);
	return PCI_ERS_RESULT_DISCONNECT;
}

#if KERNEL_VERSION(4, 13, 0) <= LINUX_VERSION_CODE
static void xdma_reset_prepare(struct pci_dev *pdev)
{
	struct xdma_pci_dev *xpdev = dev_get_drvdata(&pdev->dev);

	pr_info("dev 0x%p,0x%p.\n", pdev, xpdev);
	xdma_device_offline(pdev, xpdev->xdev);
}

static void xdma_reset_done(struct pci_dev *pdev)
{
	struct xdma_pci_dev *xpdev = dev_get_drvdata(&pdev->dev);

	pr_info("dev 0x%p,0x%p.\n", pdev, xpdev);
	if (xdma_device_online(pdev, xpdev->xdev))
		dev_warn(&pdev->dev, "reset left the XDMA binding offline\n");
}

#elif KERNEL_VERSION(3, 16, 0) <= LINUX_VERSION_CODE
static void xdma_reset_notify(struct pci_dev *pdev, bool prepare)
{
	struct xdma_pci_dev *xpdev = dev_get_drvdata(&pdev->dev);

	pr_info("dev 0x%p,0x%p, prepare %d.\n", pdev, xpdev, prepare);

	if (prepare)
		xdma_device_offline(pdev, xpdev->xdev);
	else
		xdma_device_online(pdev, xpdev->xdev);
}
#endif

static const struct pci_error_handlers xdma_err_handler = {
	.error_detected	= xdma_error_detected,
#if KERNEL_VERSION(4, 13, 0) <= LINUX_VERSION_CODE
	.reset_prepare	= xdma_reset_prepare,
	.reset_done	= xdma_reset_done,
#elif KERNEL_VERSION(3, 16, 0) <= LINUX_VERSION_CODE
	.reset_notify	= xdma_reset_notify,
#endif
};

/* The PCI core publishes dev_groups after probe and removes them before
 * remove_one. Report software admission only. Never consume an IRQ status
 * register or wait on an in-flight operation from a diagnostic read.
 */
static ssize_t xdma_state_show(struct device *dev,
			       struct device_attribute *attr, char *buf)
{
	struct xdma_pci_dev *xpdev = dev_get_drvdata(dev);
	unsigned int flags;

	if (!xpdev || !xpdev->xdev)
		return -ENODEV;
	flags = READ_ONCE(xpdev->xdev->flags);
	if (flags & (XDEV_FLAG_QUARANTINED | XDEV_FLAG_PCI_FAULT))
		return sysfs_emit(buf, "quarantined\n");
	if ((flags & (XDEV_FLAG_OFFLINE | XDEV_FLAG_REMOVING)) ||
	    !smp_load_acquire(&xpdev->interfaces_ready))
		return sysfs_emit(buf, "offline\n");
	return sysfs_emit(buf, "online\n");
}
static DEVICE_ATTR_RO(xdma_state);

static struct attribute *xdma_attrs[] = {
	&dev_attr_xdma_state.attr,
	NULL,
};
ATTRIBUTE_GROUPS(xdma);

static struct pci_driver pci_driver = {
	.name = DRV_MODULE_NAME,
	.id_table = pci_ids,
	.probe = probe_one,
	.remove = remove_one,
	.err_handler = &xdma_err_handler,
	.dev_groups = xdma_groups,
};

static int xdma_mod_init(void)
{
	int rv;

#ifdef XDMA_HARDENING_OFFLINE
	pr_info("XDMA_HARDENING_OFFLINE PCI probe disabled\n");
#endif

	pr_info("%s", version);

	pr_info("desc_blen_max: 0x%x/%u, timeout: h2c %u c2h %u sec.\n",
		desc_blen_max, desc_blen_max, h2c_timeout, c2h_timeout);

	rv = xdma_cdev_init();
	if (rv < 0)
		return rv;

	rv = pci_register_driver(&pci_driver);
	if (rv)
		xdma_cdev_cleanup();

	return rv;
}

static void xdma_mod_exit(void)
{
	/* unregister this driver from the PCI bus driver */
	dbg_init("pci_unregister_driver.\n");
	pci_unregister_driver(&pci_driver);
	xdma_cdev_cleanup();
}

module_init(xdma_mod_init);
module_exit(xdma_mod_exit);
