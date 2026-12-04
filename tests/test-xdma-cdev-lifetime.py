#!/usr/bin/env python3
"""Execute source-coupled cdev lifetime and removal contracts on the host.

These tests exercise CPU lifetimes with pthread synchronization and VMA models;
they do not claim kernel ABI, MMIO ordering or DMA retirement qualification.
"""
import os
from pathlib import Path
import runpy
import unittest

BASE = runpy.run_path(str(Path(__file__).with_name("test-xdma-hardening-offline.py")))
function = BASE["function"]
native = BASE["native"]

PREAMBLE = r"""
/* Shared harness helpers and extracted callbacks are used by different cases. */
#pragma GCC diagnostic ignored "-Wunused-function"
#pragma GCC diagnostic ignored "-Wunused-variable"
#include <assert.h>
#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>
#include <stdlib.h>
#include <string.h>
#include <stdatomic.h>
#include <pthread.h>
#include <errno.h>
#include <sys/types.h>
#include <unistd.h>
#include <limits.h>
#define __user
#define GFP_KERNEL 0
#define MAX_USER_IRQ 16
#define EPOLLERR 8u
#define EPOLLHUP 16u
#define POLLERR EPOLLERR
#define POLLHUP EPOLLHUP
#define POLLIN 1u
#define POLLRDNORM 64u
#define DEFAULT_POLLMASK 0x145u
#define ERESTARTSYS 512
#define VM_FAULT_SIGBUS 2u
#define PAGE_SHIFT 12u
#define VM_SHARED 1u
#define VM_MAYWRITE 2u
#define VM_FAULT_NOPAGE 0u
#define KERNEL_VERSION(a,b,c) (((a)<<16)|((b)<<8)|(c))
#define LINUX_VERSION_CODE KERNEL_VERSION(6,18,0)
#define container_of(p,t,m) ((t *)((char *)(p)-offsetof(t,m)))
#define READ_ONCE(v) (v)
#define smp_load_acquire(p) atomic_load_explicit((p), memory_order_acquire)
#define smp_store_release(p,v) atomic_store_explicit((p),(v),memory_order_release)
#define WARN_ON(c) (c)
#define pr_info(...) ((void)0)
#define dbg_sg(...) ((void)0)
#define ARRAY_SIZE(a) (sizeof(a)/sizeof((a)[0]))
#define DEFINE_MUTEX(name) pthread_mutex_t name = PTHREAD_MUTEX_INITIALIZER
#define mutex_lock(p) assert(pthread_mutex_lock(p)==0)
#define mutex_unlock(p) assert(pthread_mutex_unlock(p)==0)
#define down_read(p) assert(pthread_rwlock_rdlock(p)==0)
#define up_read(p) assert(pthread_rwlock_unlock(p)==0)
static bool refuse_fault_trylock;
static unsigned int fault_trylock_calls;
static int down_read_trylock(pthread_rwlock_t *p)
{ ++fault_trylock_calls;if(refuse_fault_trylock)return 0;
 int rv=pthread_rwlock_tryrdlock(p);assert(!rv || rv==EBUSY);return !rv; }
#define up_write(p) assert(pthread_rwlock_unlock(p)==0)
typedef unsigned int __poll_t;
typedef unsigned int vm_fault_t;
typedef unsigned long pgoff_t;
typedef uint64_t u64;
typedef unsigned int u32;
typedef int poll_table;
struct list_head { struct list_head *next, *prev; };
static void list_init(struct list_head *h) { h->next=h->prev=h; }
static void list_add_tail(struct list_head *n, struct list_head *h)
{ n->prev=h->prev; n->next=h; h->prev->next=n; h->prev=n; }
static void list_del(struct list_head *n)
{ n->prev->next=n->next; n->next->prev=n->prev; }
static bool list_empty(struct list_head *h) { return h->next==h; }
static void list_move_tail(struct list_head *n,struct list_head *h)
{ list_del(n); list_add_tail(n,h); }
#define list_first_entry(h,t,m) container_of((h)->next,t,m)
#define list_for_each_entry(pos,head,member) \
 for (struct list_head *it=(head)->next; it!=(head) && \
      ((pos)=container_of(it,__typeof__(*(pos)),member),1); it=it->next)
typedef atomic_uint refcount_t;
static void refcount_set(refcount_t *r, unsigned int n) { atomic_init(r,n); }
static void refcount_inc(refcount_t *r) { assert(atomic_fetch_add(r,1)>0); }
static bool refcount_dec_and_test(refcount_t *r)
{ unsigned int n=atomic_fetch_sub(r,1); assert(n); return n==1; }
static bool alloc_failure;
static unsigned int allocations, frees;
static void *kzalloc(size_t n, int flags)
{ (void)flags; if(alloc_failure) return NULL; ++allocations; return calloc(1,n); }
static void kfree(void *p) { if(p) { ++frees; free(p); } }
struct inode;
struct address_space { unsigned int revocations; struct inode *host; };
struct vm_area_struct;
struct vm_fault { struct vm_area_struct *vma; unsigned long address; pgoff_t pgoff; };
struct vm_operations_struct {
 void (*open)(struct vm_area_struct *);
 void (*close)(struct vm_area_struct *);
 vm_fault_t (*fault)(struct vm_fault *);
};
struct vm_area_struct {
 void *vm_private_data; const struct vm_operations_struct *vm_ops;
 unsigned long vm_start,vm_end,vm_flags; pgoff_t vm_pgoff;
};
static unsigned int pfn_insertions;
static unsigned long inserted_pfn;
static vm_fault_t vmf_insert_pfn(struct vm_area_struct *v,unsigned long address,unsigned long pfn)
{ assert(address>=v->vm_start && address<v->vm_end); ++pfn_insertions; inserted_pfn=pfn; return VM_FAULT_NOPAGE; }
struct cdev { const struct file_operations *ops; };
struct inode { struct cdev *i_cdev; unsigned int refs; };
static void ihold(struct inode *i) { assert(i && i->refs); ++i->refs; }
static struct inode *igrab(struct inode *i)
{ if(!i || !i->refs) return NULL; ihold(i); return i; }
static void iput(struct inode *i) { assert(i && i->refs); --i->refs; }
struct file { void *private_data; struct address_space *f_mapping; };
struct kiocb { struct file *ki_filp; };
struct iov_iter { int unused; };
struct file_operations {
 int (*open)(struct inode *,struct file *);
 int (*release)(struct inode *,struct file *);
 ssize_t (*read)(struct file *,char *,size_t,loff_t *);
 ssize_t (*write)(struct file *,const char *,size_t,loff_t *);
 ssize_t (*read_iter)(struct kiocb *,struct iov_iter *);
 ssize_t (*write_iter)(struct kiocb *,struct iov_iter *);
 long (*unlocked_ioctl)(struct file *,unsigned int,unsigned long);
 loff_t (*llseek)(struct file *,loff_t,int);
 __poll_t (*poll)(struct file *,poll_table *);
 int (*mmap)(struct file *,struct vm_area_struct *);
};
struct xdma_user_irq { unsigned int events_wq, events_irq; int events_lock; };
struct xdma_dev { struct xdma_user_irq user_irq[MAX_USER_IRQ]; unsigned int flags; };
#define XDEV_FLAG_QUARANTINED 2U
struct xdma_pci_dev {
 atomic_bool interfaces_ready;
 pthread_rwlock_t access_lock;
 pthread_mutex_t mappings_lock;
 struct list_head mappings;
 struct xdma_dev *xdev;
};
struct xdma_cdev {
 struct xdma_pci_dev *xpdev;
 struct cdev cdev;
 const struct file_operations *backend_fops;
 struct xdma_user_irq *user_irq;
};
struct xdma_bar_mapping {
 struct list_head entry;
 struct xdma_pci_dev *xpdev;
 struct xdma_cdev *xcdev;
 struct address_space *mapping;
 struct inode *inode;
 unsigned long first_pfn; pgoff_t first_pgoff; unsigned long page_count;
 refcount_t refs;
 bool revoked;
};
static pthread_mutex_t state_lock=PTHREAD_MUTEX_INITIALIZER;
static pthread_cond_t state_changed=PTHREAD_COND_INITIALIZER;
static bool writer_waiting, backend_waiting, allow_backend;
static unsigned int active_backend, backend_calls, release_calls;
static void down_write(pthread_rwlock_t *lock)
{
 mutex_lock(&state_lock); writer_waiting=true;
 pthread_cond_broadcast(&state_changed); mutex_unlock(&state_lock);
 assert(pthread_rwlock_wrlock(lock)==0);
}
static void wake_up_interruptible_all(unsigned int *q) { ++*q; }
static void (*unmap_hook)(void);
static void unmap_mapping_range(struct address_space *m, unsigned long first,
                               unsigned long length, int even_cows)
{
 assert(!first && !length && even_cows==1);
 assert(!active_backend);
 if(unmap_hook) unmap_hook();
 ++m->revocations;
}
static void setup(struct xdma_pci_dev *p,struct xdma_dev *d)
{
 memset(p,0,sizeof(*p)); memset(d,0,sizeof(*d));
 atomic_init(&p->interfaces_ready,true);
 assert(pthread_rwlock_init(&p->access_lock,NULL)==0);
 assert(pthread_mutex_init(&p->mappings_lock,NULL)==0);
 list_init(&p->mappings); p->xdev=d;
}
"""

NAMES = ["xcdev_enter", "xcdev_leave", "xdma_bar_vma_open",
         "xdma_bar_vma_close", "xdma_bar_vma_fault", "xdma_cdev_track_bar_mapping",
         "guarded_open", "guarded_release", "guarded_read", "guarded_write",
         "guarded_read_iter", "guarded_write_iter", "guarded_ioctl",
         "guarded_llseek", "guarded_poll", "guarded_mmap", "xpdev_stop_access"]


def implementation():
    prefix = [function("xdma_cdev.c", "xcdev_enter_fault")]
    prefix.extend(function("xdma_cdev.c", n) for n in NAMES[:5])
    prefix.append(r"""
static const struct vm_operations_struct xdma_bar_vm_ops = {
 .open=xdma_bar_vma_open, .close=xdma_bar_vma_close, .fault=xdma_bar_vma_fault,
};
""")
    prefix.extend(function("xdma_cdev.c",n) for n in NAMES[5:])
    return "\n".join(prefix)


class CdevLifetime(unittest.TestCase):
    def test_bar_fault_never_waits_recursively_behind_a_writer(self):
        native(PREAMBLE + implementation() + r"""
static void *writer(void *arg) {
 struct xdma_pci_dev *dev=arg;down_write(&dev->access_lock);up_write(&dev->access_lock);return NULL;
}
int main(void) {
 alarm(5);struct xdma_pci_dev dev;struct xdma_dev xdev;
 struct xdma_cdev c={.xpdev=&dev};struct inode inode={.refs=1};
 struct address_space space={.host=&inode};struct file f={.private_data=&c,.f_mapping=&space};
 struct vm_area_struct vma={.vm_start=0x10000,.vm_end=0x11000,.vm_flags=VM_SHARED};
 struct vm_fault fault={.vma=&vma,.address=0x10000,.pgoff=0};pthread_t thread;
 setup(&dev,&xdev);assert(!xdma_cdev_track_bar_mapping(&f,&vma,0x20000));
 assert(!xcdev_enter(&c)); /* outer file operation remains admitted */
 assert(!pthread_create(&thread,NULL,writer,&dev));
 mutex_lock(&state_lock);while(!writer_waiting)pthread_cond_wait(&state_changed,&state_lock);mutex_unlock(&state_lock);
 /* Force the kernel trylock refusal permitted when a writer is queued. */
 refuse_fault_trylock=true;
 assert(vma.vm_ops->fault(&fault)==VM_FAULT_SIGBUS && !pfn_insertions && fault_trylock_calls==1);
 xcdev_leave(&c);assert(!pthread_join(thread,NULL));
 refuse_fault_trylock=false;
 assert(vma.vm_ops->fault(&fault)==VM_FAULT_NOPAGE && pfn_insertions==1);
 vma.vm_ops->close(&vma);assert(inode.refs==1);return 0;
}
""")

    def test_lazy_bar_faults_cover_publication_split_and_removal(self):
        native(PREAMBLE + implementation() + r"""
int main(void)
{
 struct xdma_pci_dev dev; struct xdma_dev xdev;
 struct xdma_cdev c={.xpdev=&dev};
 struct inode inode={.refs=1};
 struct address_space space={.host=&inode};
 struct file f={.private_data=&c,.f_mapping=&space};
 struct vm_area_struct vma={.vm_start=0x10000,.vm_end=0x12000,
 .vm_flags=VM_SHARED,.vm_pgoff=3},split={0},cow=vma,empty=vma;
 struct vm_fault fault={.vma=&vma,.address=0x10000,.pgoff=3};
 setup(&dev,&xdev);
 cow.vm_flags=VM_MAYWRITE;
 assert(xdma_cdev_track_bar_mapping(&f,&cow,0x20000)==-EINVAL);
 empty.vm_end=empty.vm_start;
 assert(xdma_cdev_track_bar_mapping(&f,&empty,0x20000)==-EINVAL);
 assert(xdma_cdev_track_bar_mapping(&f,&vma,0x20000)==0);
 /* mmap returns with no inserted PFNs, so not-yet-published VMAs cannot
  * escape removal's address_space walk with live device mappings. */
 assert(pfn_insertions==0);
 assert(vma.vm_ops->fault(&fault)==VM_FAULT_NOPAGE);
 assert(pfn_insertions==1 && inserted_pfn==0x20);
 split=vma; split.vm_start+=0x1000; split.vm_pgoff++;
 split.vm_ops->open(&split);
 fault.vma=&split; fault.address=split.vm_start; fault.pgoff=split.vm_pgoff;
 assert(split.vm_ops->fault(&fault)==VM_FAULT_NOPAGE);
 assert(pfn_insertions==2 && inserted_pfn==0x21);
 fault.pgoff=2;
 assert(split.vm_ops->fault(&fault)==VM_FAULT_SIGBUS && pfn_insertions==2);
 fault.pgoff=5;
 assert(split.vm_ops->fault(&fault)==VM_FAULT_SIGBUS && pfn_insertions==2);
 xpdev_stop_access(&dev); up_write(&dev.access_lock);
 fault.pgoff=4;
 assert(split.vm_ops->fault(&fault)==VM_FAULT_SIGBUS && pfn_insertions==2);
 split.vm_ops->close(&split); vma.vm_ops->close(&vma);
 assert(inode.refs==1 && frees==1);
 /* Removal before the first page fault also leaves no inserted PFN. */
 setup(&dev,&xdev); memset(&vma,0,sizeof(vma));
 vma.vm_start=0x10000;vma.vm_end=0x11000;vma.vm_flags=VM_SHARED;
 assert(xdma_cdev_track_bar_mapping(&f,&vma,0x20000)==0);
 xpdev_stop_access(&dev); up_write(&dev.access_lock);
 fault.vma=&vma; fault.address=vma.vm_start; fault.pgoff=0;
 assert(vma.vm_ops->fault(&fault)==VM_FAULT_SIGBUS && pfn_insertions==2);
 vma.vm_ops->close(&vma);
 return 0;
}
""")

    def test_vma_close_during_revocation_keeps_inode_and_avoids_lock_cycle(self):
        native(PREAMBLE + implementation() + r"""
static struct vm_area_struct *closing_vma;
static void close_mapping(void)
{
 closing_vma->vm_ops->close(closing_vma);
}
int main(void)
{
 struct xdma_pci_dev dev; struct xdma_dev xdev;
 struct xdma_cdev c={.xpdev=&dev};
 struct inode inode={.refs=1};
 struct address_space space={.host=&inode};
 struct file f={.private_data=&c,.f_mapping=&space};
 struct vm_area_struct vma={.vm_start=0x10000,.vm_end=0x12000,.vm_flags=VM_SHARED,.vm_pgoff=3};
 setup(&dev,&xdev);
 assert(xdma_cdev_track_bar_mapping(&f,&vma,0x20000)==0 && inode.refs==2);
 closing_vma=&vma; unmap_hook=close_mapping;
 alarm(5);
 xpdev_stop_access(&dev);
 alarm(0);
 up_write(&dev.access_lock);
 assert(space.revocations==1 && inode.refs==1 && frees==1);
 assert(list_empty(&dev.mappings));
 /* A partial probe with no xdev has no waitqueue or mapping to touch. */
 setup(&dev,&xdev); dev.xdev=NULL;
 xpdev_stop_access(&dev); up_write(&dev.access_lock);
 assert(!atomic_load(&dev.interfaces_ready));
 return 0;
}
""")

    def test_operation_gate_drains_and_denies_late_callbacks(self):
        native(PREAMBLE + implementation() + r"""
static ssize_t blocking_read(struct file *f,char *b,size_t n,loff_t *o)
{
 (void)f; (void)b; (void)n; (void)o;
 mutex_lock(&state_lock);
 ++backend_calls; ++active_backend; backend_waiting=true;
 pthread_cond_broadcast(&state_changed);
 while(!allow_backend) pthread_cond_wait(&state_changed,&state_lock);
 --active_backend;
 mutex_unlock(&state_lock); return 17;
}
static int backend_release(struct inode *i,struct file *f)
{ (void)i; (void)f; ++release_calls; return 0; }
static void *reader(void *f)
{ loff_t off=0; assert(guarded_read(f,NULL,0,&off)==17); return NULL; }
static void *remover(void *p)
{
 struct xdma_pci_dev *dev=p;
 xpdev_stop_access(dev);
 assert(!active_backend);
 up_write(&dev->access_lock);
 return NULL;
}
int main(void)
{
 struct xdma_pci_dev dev; struct xdma_dev xdev;
 struct file_operations ops={.read=blocking_read,.release=backend_release};
 struct xdma_cdev c={.xpdev=&dev,.backend_fops=&ops};
 struct file f={.private_data=&c};
 pthread_t read_thread,remove_thread;
 loff_t off=0;
 setup(&dev,&xdev);
 assert(pthread_create(&read_thread,NULL,reader,&f)==0);
 mutex_lock(&state_lock);
 while(!backend_waiting) pthread_cond_wait(&state_changed,&state_lock);
 mutex_unlock(&state_lock);
 assert(pthread_create(&remove_thread,NULL,remover,&dev)==0);
 mutex_lock(&state_lock);
 while(!writer_waiting) pthread_cond_wait(&state_changed,&state_lock);
 assert(active_backend==1 && !atomic_load(&dev.interfaces_ready));
 allow_backend=true; pthread_cond_broadcast(&state_changed);
 mutex_unlock(&state_lock);
 pthread_join(read_thread,NULL); pthread_join(remove_thread,NULL);
 assert(guarded_read(&f,NULL,0,&off)==-ENODEV && backend_calls==1);
 assert(guarded_poll(&f,NULL)==(EPOLLERR|EPOLLHUP));
 for(unsigned int i=0;i<MAX_USER_IRQ;i++) assert(xdev.user_irq[i].events_wq==1);
 assert(guarded_release(NULL,&f)==0 && release_calls==0 && !f.private_data);
 return 0;
}
""")

    def test_forked_bar_mappings_revoked_and_freed_once(self):
        native(PREAMBLE + implementation() + r"""
int main(void)
{
 struct xdma_pci_dev dev; struct xdma_dev xdev;
 struct xdma_cdev c={.xpdev=&dev};
 struct inode inode={.refs=1};
 struct address_space space={.host=&inode};
 struct file f={.private_data=&c,.f_mapping=&space};
 struct vm_area_struct parent={.vm_start=0x10000,.vm_end=0x12000,.vm_flags=VM_SHARED,.vm_pgoff=3},child={0},failed=parent;
 struct vm_fault fault={0};
 setup(&dev,&xdev);
 alloc_failure=true;
 assert(xdma_cdev_track_bar_mapping(&f,&failed,0x20000)==-ENOMEM);
 assert(!failed.vm_private_data && dev.mappings.next==&dev.mappings);
 alloc_failure=false;
 assert(xdma_cdev_track_bar_mapping(&f,&parent,0x20000)==0);
 child=parent;
 child.vm_ops->open(&child);
 parent.vm_ops->close(&parent);
 assert(frees==0 && dev.mappings.next!=&dev.mappings);
 xpdev_stop_access(&dev);
 assert(space.revocations==1);
 up_write(&dev.access_lock);
 fault.vma=&child; fault.address=child.vm_start; fault.pgoff=child.vm_pgoff;
 assert(child.vm_ops->fault(&fault)==VM_FAULT_SIGBUS);
 child.vm_ops->close(&child);
 assert(frees==1 && allocations==1 && dev.mappings.next==&dev.mappings);
 assert(inode.refs==1);
 return 0;
}
""")

    def test_callback_capabilities_and_static_fops_lifetime(self):
        native(PREAMBLE + implementation() + r"""
enum cdev_type { CHAR_CTRL, CHAR_EVENTS };
static struct file_operations guarded_fops[2];
static bool guarded_fops_ready[2];
static DEFINE_MUTEX(guarded_fops_lock);
""" + function("xdma_cdev.c", "xcdev_guard_operations") + r"""
static int backend_open(struct inode *i,struct file *f)
{ f->private_data=container_of(i->i_cdev,struct xdma_cdev,cdev); ++backend_calls; return 0; }
static int backend_release(struct inode *i,struct file *f)
{ (void)i; (void)f; ++release_calls; return 0; }
static ssize_t backend_read(struct file *f,char *b,size_t n,loff_t *o)
{ (void)f;(void)b;(void)n;(void)o;++backend_calls;return 4; }
static ssize_t backend_write(struct file *f,const char *b,size_t n,loff_t *o)
{ (void)f;(void)b;(void)n;(void)o;++backend_calls;return 8; }
static ssize_t backend_iter(struct kiocb *i,struct iov_iter *v)
{ (void)i;(void)v;++backend_calls;return -EOPNOTSUPP; }
static long backend_ioctl(struct file *f,unsigned int c,unsigned long a)
{ (void)f;(void)c;(void)a;++backend_calls;return 23; }
static loff_t backend_llseek(struct file *f,loff_t o,int w)
{ (void)f;(void)w;++backend_calls;return o; }
static __poll_t backend_poll(struct file *f,poll_table *w)
{ (void)f;(void)w;++backend_calls;return POLLIN; }
static int backend_mmap(struct file *f,struct vm_area_struct *v)
{ ++backend_calls;return xdma_cdev_track_bar_mapping(f,v,0x20000); }
int main(void)
{
 struct xdma_pci_dev dev; struct xdma_dev xdev;
 struct file_operations full={.open=backend_open,.release=backend_release,
 .read=backend_read,.write=backend_write,.read_iter=backend_iter,.write_iter=backend_iter,
 .unlocked_ioctl=backend_ioctl,.llseek=backend_llseek,.poll=backend_poll,.mmap=backend_mmap};
 struct file_operations sparse={.open=backend_open,.release=backend_release,.read=backend_read};
 struct xdma_cdev c={.xpdev=&dev,.cdev={.ops=&full}};
 struct xdma_cdev c2={.xpdev=&dev,.cdev={.ops=&sparse}};
 struct inode inode={.i_cdev=&c.cdev,.refs=1};
 struct address_space space={.host=&inode};
 struct file f={.f_mapping=&space};
 struct kiocb io={.ki_filp=&f}; struct iov_iter iter={0};
 struct vm_area_struct vma={.vm_start=0x10000,.vm_end=0x12000,.vm_flags=VM_SHARED,.vm_pgoff=3}; loff_t off=0;
 setup(&dev,&xdev);
 xcdev_guard_operations(&c,CHAR_CTRL); xcdev_guard_operations(&c2,CHAR_EVENTS);
 assert(c.cdev.ops==&guarded_fops[CHAR_CTRL]);
 assert(c.backend_fops==&full && c2.backend_fops==&sparse);
 assert(!c2.cdev.ops->write && !c2.cdev.ops->read_iter && !c2.cdev.ops->mmap);
 assert(c.cdev.ops->open(&inode,&f)==0);
 assert(c.cdev.ops->read(&f,NULL,0,&off)==4);
 assert(c.cdev.ops->write(&f,NULL,0,&off)==8);
 assert(c.cdev.ops->read_iter(&io,&iter)==-EOPNOTSUPP);
 assert(c.cdev.ops->write_iter(&io,&iter)==-EOPNOTSUPP);
 assert(c.cdev.ops->unlocked_ioctl(&f,0,0)==23);
 assert(c.cdev.ops->llseek(&f,91,0)==91);
 assert(c.cdev.ops->poll(&f,NULL)==POLLIN);
 assert(c.cdev.ops->mmap(&f,&vma)==0);
 assert(backend_calls==9);
 xpdev_stop_access(&dev); up_write(&dev.access_lock);
 assert(c.cdev.ops->read(&f,NULL,0,&off)==-ENODEV);
 assert(c.cdev.ops->write(&f,NULL,0,&off)==-ENODEV);
 assert(c.cdev.ops->read_iter(&io,&iter)==-ENODEV);
 assert(c.cdev.ops->write_iter(&io,&iter)==-ENODEV);
 assert(c.cdev.ops->unlocked_ioctl(&f,0,0)==-ENODEV);
 assert(c.cdev.ops->llseek(&f,0,0)==-ENODEV);
 assert(c.cdev.ops->mmap(&f,&vma)==-ENODEV);
 assert(c.cdev.ops->poll(&f,NULL)==(EPOLLERR|EPOLLHUP));
 assert(backend_calls==9 && space.revocations==1);
 vma.vm_ops->close(&vma);
 assert(c.cdev.ops->release(&inode,&f)==0 && !release_calls);
 return 0;
}
""")

    def test_device_refcount_retains_cpu_state_until_final_owner(self):
        native(r"""
#include <assert.h>
#include <stddef.h>
#include <stdlib.h>
struct kref { unsigned int refs; };
struct xdma_dev { struct kref refs; unsigned long magic; void (*fault_notify)(void *); void *fault_context; };
#define container_of(p,t,m) ((t *)((char *)(p)-offsetof(t,m)))
static unsigned int frees;
static void kfree(void *p) { ++frees; free(p); }
static void kref_get(struct kref *r) { assert(r->refs); ++r->refs; }
static void kref_put(struct kref *r,void (*release)(struct kref *))
{ assert(r->refs); if(!--r->refs) release(r); }
""" + "\n".join(function("libxdma.c",n) for n in
                    ("xdma_device_release","xdma_device_get","xdma_device_put")) + r"""
int main(void)
{
 struct xdma_dev *dev=calloc(1,sizeof(*dev));
 dev->refs.refs=1; dev->magic=0xdddddddd;
 xdma_device_get(dev);
 xdma_device_put(dev);
 assert(!frees && dev->refs.refs==1 && dev->magic==0xdddddddd);
 xdma_device_put(dev);
 assert(frees==1);
 xdma_device_put(NULL);
 assert(frees==1);
 return 0;
}
""")

    def test_probe_and_file_references_release_in_the_correct_order(self):
        native(r"""
#include <assert.h>
#include <stdbool.h>
#include <stddef.h>
#include <stdlib.h>
struct kref { unsigned int refs; };
struct kobject { unsigned int refs; };
struct xdma_dev { struct kref refs; unsigned long magic; void (*fault_notify)(void *); void *fault_context; };
struct xdma_pci_dev {
 struct kobject cdev_lifetime;
 struct xdma_dev *xdev;
 void *pdev;
 bool access_lock, interfaces_ready, removing;
 int fault_lock, fault_work;
};
#define ENODEV 19
#define spin_lock_irqsave(p,f) ((void)(p), (f)=0)
#define spin_unlock_irqrestore(p,f) ((void)(p), (void)(f))
#define smp_store_release(p,v) (*(p)=(v))
static void xdma_device_begin_remove(struct xdma_dev *d) { (void)d; }
static void cancel_work_sync(int *w) { (void)w; }
#define container_of(p,t,m) ((t *)((char *)(p)-offsetof(t,m)))
#define pr_info(...) ((void)0)
static unsigned int frees, teardowns;
static void xpdev_release(struct kobject *);
static void kfree(void *p) { ++frees; free(p); }
static void kref_get(struct kref *r) { assert(r->refs); ++r->refs; }
static void kref_put(struct kref *r,void (*release)(struct kref *))
{ assert(r->refs); if(!--r->refs) release(r); }
static void kobject_put(struct kobject *k)
{ assert(k->refs); if(!--k->refs) xpdev_release(k); }
static void xpdev_stop_access(struct xdma_pci_dev *p)
{ assert(!p->access_lock); p->access_lock=true; }
static void xpdev_destroy_interfaces(struct xdma_pci_dev *p)
{ assert(p->access_lock); }
static void up_write(bool *p) { assert(*p); *p=false; }
""" + "\n".join(function("libxdma.c",n) for n in
                    ("xdma_device_release","xdma_device_get","xdma_device_put")) + r"""
static void xdma_device_close(void *pci,struct xdma_dev *dev)
{ (void)pci; if(dev) { ++teardowns; xdma_device_put(dev); } }
""" + function("xdma_mod.c","xpdev_release") + "\n" +
            function("xdma_mod.c","xpdev_free") + r"""
int main(void)
{
 struct xdma_pci_dev *p=calloc(1,sizeof(*p));
 struct xdma_dev *d=calloc(1,sizeof(*d));
 d->refs.refs=1; d->magic=0xdddddddd;
 p->xdev=d; xdma_device_get(d);
 p->cdev_lifetime.refs=2; /* binding and live cdev/file */
 xpdev_free(p);
 assert(teardowns==1 && frees==0);
 assert(p->xdev==d && d->refs.refs==1 && d->magic==0xdddddddd);
 kobject_put(&p->cdev_lifetime);
 assert(frees==2);
 p=calloc(1,sizeof(*p)); p->cdev_lifetime.refs=1;
 xpdev_free(p); /* failed probe, xdev never allocated */
 assert(frees==3 && teardowns==1);
 return 0;
}
""")

    def test_event_read_shutdown_signal_and_user_copy_failure(self):
        native(PREAMBLE + r"""
static int check_error, wait_error;
static bool remove_during_wait, copy_error;
static unsigned int copies;
static int xcdev_check(const char *f,struct xdma_cdev *d,int e)
{ (void)f;(void)d;(void)e;return check_error; }
#define wait_event_interruptible(q,c) \
 ((void)(q),remove_during_wait ? \
 (atomic_store(&xcdev->xpdev->interfaces_ready,false),0) : ((void)(c),wait_error))
#define spin_lock_irqsave(lock,flags) ((void)(lock),(flags)=0)
#define spin_unlock_irqrestore(lock,flags) ((void)(lock),(void)(flags))
static int copy_to_user(void *to,const void *from,size_t n)
{ (void)to;(void)from;assert(n==4);++copies;return copy_error ? 4 : 0; }
""" + function("cdev_events.c","char_events_read") + r"""
int main(void)
{
 struct xdma_pci_dev dev; struct xdma_dev xdev;
 struct xdma_cdev c={.xpdev=&dev,.user_irq=&xdev.user_irq[0]};
 struct file f={.private_data=&c}; loff_t pos=0;
 setup(&dev,&xdev);
 xdev.user_irq[0].events_irq=7;
 remove_during_wait=true;
 assert(char_events_read(&f,NULL,4,&pos)==-ENODEV && copies==0);
 assert(xdev.user_irq[0].events_irq==7);
 remove_during_wait=false; atomic_store(&dev.interfaces_ready,true);
 wait_error=-ERESTARTSYS;
 assert(char_events_read(&f,NULL,4,&pos)==-ERESTARTSYS && copies==0);
 wait_error=0; copy_error=true;
 assert(char_events_read(&f,NULL,4,&pos)==-EFAULT && copies==1);
 copy_error=false; xdev.user_irq[0].events_irq=9;
 assert(char_events_read(&f,NULL,4,&pos)==4 && copies==2);
 assert(!xdev.user_irq[0].events_irq);
 return 0;
}
""")


if __name__ == "__main__":
    unittest.main()
