#!/usr/bin/env python3
"""Source-coupled host fault/lifetime tests; no hardware retirement assertion."""
from pathlib import Path
import runpy
import unittest

BASE = runpy.run_path(str(Path(__file__).with_name('test-xdma-hardening-offline.py')))
function, native = BASE['function'], BASE['native']

PREAMBLE = r'''
#pragma GCC diagnostic ignored "-Wunused-function"
#pragma GCC diagnostic ignored "-Wunused-variable"
#include <assert.h>
#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>
#include <stdlib.h>
#include <string.h>
#include <pthread.h>
#include <errno.h>
#include <unistd.h>
#include <stdatomic.h>
typedef uint64_t u64;
typedef unsigned int u32;
typedef unsigned long dma_addr_t;
#define GFP_KERNEL 0
#define __user
#define MAGIC_ENGINE 0xe1
#define XDMA_CHANNEL_NUM_MAX 4
#define XDMA_SYNC_MAX_BYTES (4U*1024U*1024U)
#define XDEV_FLAG_OFFLINE 1
#define XDEV_FLAG_QUARANTINED 2
#define XDEV_FLAG_REMOVING 4
#define XDEV_FLAG_PCI_FAULT 8
#define ENGINE_SHUTDOWN_REQUEST 1
#define ERESTARTSYS 512
#define READ_ONCE(x) (x)
#define WRITE_ONCE(x,v) ((x)=(v))
#define WARN_ON(c) assert(!(c))
#define THIS_MODULE NULL
#define pr_info(...) ((void)0)
#define pr_err(...) ((void)0)
#define dbg_tfr(...) ((void)0)
#define pr_warn_ratelimited(...) quiet_log(__VA_ARGS__)
static void quiet_log(const char *f,...) { (void)f; }
#define container_of(p,t,m) ((t*)((char*)(p)-offsetof(t,m)))
#define spin_lock_irqsave(p,f) ((f)=0, assert(pthread_mutex_lock(p)==0))
#define spin_unlock_irqrestore(p,f) ((void)(f), assert(pthread_mutex_unlock(p)==0))
#define spin_lock(p) assert(pthread_mutex_lock(p)==0)
#define spin_unlock(p) assert(pthread_mutex_unlock(p)==0)
#define mutex_lock(p) assert(pthread_mutex_lock(p)==0)
#define mutex_unlock(p) assert(pthread_mutex_unlock(p)==0)
static atomic_uint user_io_attempts;
static void note_user_io_attempt(void);
static int mutex_lock_interruptible(pthread_mutex_t *p)
{ ++user_io_attempts;note_user_io_attempt();return pthread_mutex_lock(p); }
struct list_head { struct list_head *next,*prev; };
static void INIT_LIST_HEAD(struct list_head *h) { h->next=h->prev=h; }
static bool list_empty(struct list_head *h) { return h->next==h; }
static void list_add_tail(struct list_head *e,struct list_head *h)
{ e->next=h;e->prev=h->prev;h->prev->next=e;h->prev=e; }
static void list_del_init(struct list_head *e)
{ e->prev->next=e->next;e->next->prev=e->prev;INIT_LIST_HEAD(e); }
#define list_first_entry(h,t,m) container_of((h)->next,t,m)
#define list_for_each_entry(pos,head,member) \
 for (struct list_head *it=(head)->next; it!=(head) && \
      ((pos)=container_of(it,__typeof__(*(pos)),member),1); it=it->next)
struct pci_bus { int domain; unsigned int number; };
struct pci_dev { struct pci_bus *bus; unsigned int devfn,dev; atomic_uint refs; };
static atomic_uint module_refs=1;
static bool module_denied;
static bool try_module_get(void *p) { (void)p;if(module_denied)return false;++module_refs;return true; }
static void __module_get(void *p) { (void)p;assert(module_refs);++module_refs; }
static void module_put(void *p) { (void)p;assert(module_refs);--module_refs; }
static void pci_dev_get(struct pci_dev *p) { assert(p->refs);++p->refs; }
static void pci_dev_put(struct pci_dev *p) { assert(p->refs);--p->refs; }
static int pci_domain_nr(struct pci_bus *b) { return b->domain; }
static u64 ktime_get_ns(void) { return 123456789; }
enum dma_data_direction { DMA_TO_DEVICE, DMA_FROM_DEVICE };
enum transfer_state { TRANSFER_STATE_NEW, TRANSFER_STATE_SUBMITTED,
 TRANSFER_STATE_COMPLETED, TRANSFER_STATE_FAILED, TRANSFER_STATE_ABORTED };
struct scatterlist { unsigned char *data; };
struct sg_table { struct scatterlist *sgl; unsigned int orig_nents,nents; };
struct xdma_result { u32 status,length; };
struct xdma_desc { u32 bytes,rest[7]; };
#define le32_to_cpu(x) (x)
struct xdma_dev;
struct xdma_request_cb;
struct xdma_io_cb {
 void *buf; size_t len; u64 ep_addr; bool write,quarantined;
 struct sg_table sgt; unsigned int private_pages;
};
struct xdma_transfer {
 struct list_head entry;
 struct xdma_result *res_virt;
 struct xdma_desc *desc_virt;
 _Atomic enum transfer_state state;
 enum dma_data_direction dir;
 bool published,desc_reserved;
 int desc_num,desc_cmpl; unsigned int len;
 u64 submitted_ns,irq_ns,service_started_ns,completed_ns;
 unsigned int wq;
 int cyclic;
};
struct xdma_request_cb {
 struct sg_table *sgt; unsigned int total_len,sw_desc_cnt,sw_desc_idx;
 u64 ep_addr; struct xdma_transfer tfer[2]; struct xdma_io_cb *owner_cb;
};
struct xdma_performance_ioctl { unsigned int transfer_size; };
struct xdma_engine {
 pthread_mutex_t lock,desc_lock,perf_lock,user_io_lock;
 struct xdma_dev *xdev; unsigned long magic;
 bool dma_refs_held; struct xdma_request_cb *quarantined_req;
 int channel,shutdown,running,streaming,eop_flush,desc_used;
 enum dma_data_direction dir;
 const char *name;
 struct list_head transfer_list;
 struct xdma_performance_ioctl *xdma_perf;
 void *perf_buf_virt,*desc,*poll_mode_addr_virt,*cyclic_result;
 dma_addr_t perf_buf_bus,desc_bus,poll_mode_bus,cyclic_result_bus;
};
struct xdma_dev {
 pthread_mutex_t lock; struct pci_dev *pdev; atomic_uint refs; unsigned int flags;
 struct list_head quarantine_entry; u64 generation,fault_ns;
 int fault_error,pci_domain; unsigned int pci_bus,pci_devfn;
 void (*fault_notify)(void *); void *fault_context;
 int h2c_channel_max,c2h_channel_max;
 struct xdma_engine engine_h2c[XDMA_CHANNEL_NUM_MAX],engine_c2h[XDMA_CHANNEL_NUM_MAX];
};
static pthread_mutex_t xdma_quarantine_lock=PTHREAD_MUTEX_INITIALIZER;
static struct list_head xdma_quarantine_list;
static void xdma_device_get(struct xdma_dev *d) { assert(d->refs);++d->refs; }
static void xdma_device_put(struct xdma_dev *d) { assert(d->refs);--d->refs; }
static unsigned int stops,wakes,notifications;
static pthread_mutex_t wait_lock=PTHREAD_MUTEX_INITIALIZER;
static pthread_cond_t wait_cond=PTHREAD_COND_INITIALIZER;
static unsigned int waiting_count;
static void note_user_io_attempt(void)
{ pthread_mutex_lock(&wait_lock);pthread_cond_broadcast(&wait_cond);pthread_mutex_unlock(&wait_lock); }
static bool pause_allocation, allocation_paused, allow_allocation_return;
static int xdma_engine_stop(struct xdma_engine *e) { ++stops;e->running=0;return 0; }
static void xlx_wake_up(unsigned int *w) { ++*w;++wakes;
 pthread_mutex_lock(&wait_lock);pthread_cond_broadcast(&wait_cond);pthread_mutex_unlock(&wait_lock); }
static void notify_fault(void *p) { assert(p);++notifications; }
static bool xdma_device_flag_check(struct xdma_dev *d,unsigned int f) { return d->flags&f; }
static void xdma_device_flag_set(struct xdma_dev *d,unsigned int f)
{ spin_lock(&d->lock);d->flags|=f;spin_unlock(&d->lock); }
static unsigned int transfer_latency_warn_us,h2c_timeout=1,c2h_timeout=1;
static int debug_check_dev_hndl(const char *a,struct pci_dev *b,void *c)
{ (void)a;(void)b;(void)c;return 0; }
static atomic_uint maps,unmaps,req_frees,desc_releases,mutations,queues,buffers_allocated,buffers_freed;
static int map_failure,allocation_failure,init_failure,queue_failure,wait_mode,fail_chunk;
static unsigned int chunks=1,result_bytes=128;
static _Thread_local struct xdma_io_cb *current_owner;
static bool copyin_failure;
static _Thread_local struct xdma_transfer *waiting;
static _Thread_local struct xdma_engine *waiting_engine;
static int dma_map_sg(unsigned int *d,struct scatterlist *s,unsigned int n,enum dma_data_direction dir)
{ (void)d;(void)s;(void)dir;++maps;return map_failure?0:(int)n; }
static void dma_unmap_sg(unsigned int *d,struct scatterlist *s,unsigned int n,enum dma_data_direction dir)
{ (void)d;(void)s;(void)n;(void)dir;++unmaps; }
static struct xdma_request_cb *xdma_init_request(struct sg_table *s,u64 ep)
{
 if(allocation_failure)return NULL;
 struct xdma_request_cb *r=calloc(1,sizeof(*r));assert(r);
 r->sgt=s;r->ep_addr=ep;r->sw_desc_cnt=chunks;r->total_len=chunks*128;return r;
}
static void xdma_request_free(struct xdma_request_cb *r) { ++req_frees;free(r); }
static int transfer_init(struct xdma_engine *e,struct xdma_request_cb *r,struct xdma_transfer *t)
{
 assert(e->dma_refs_held);
 if(init_failure || (e->xdev->flags&XDEV_FLAG_OFFLINE) || e->xdma_perf)return -EBUSY;
 assert(!e->desc_used);++mutations;
 memset(t,0,sizeof(*t));INIT_LIST_HEAD(&t->entry);t->desc_reserved=true;
 t->desc_num=1;t->len=128;t->desc_cmpl=1;e->desc_used=1;
 static _Thread_local struct xdma_desc descriptor;
 static _Thread_local struct xdma_result result;
 descriptor.bytes=128;result.length=result_bytes;t->desc_virt=&descriptor;t->res_virt=&result;
 ++r->sw_desc_idx;return 0;
}
static int transfer_queue(struct xdma_engine *e,struct xdma_transfer *t)
{
 ++queues;assert(e->dma_refs_held && module_refs>1 && e->xdev->refs>1 && e->xdev->pdev->refs>1);
 if(queue_failure==1)return -EIO;
 t->published=true;t->state=TRANSFER_STATE_SUBMITTED;
 list_add_tail(&t->entry,&e->transfer_list);waiting=t;waiting_engine=e;return queue_failure==2?-EIO:0;
}
static void transfer_desc_release(struct xdma_engine *e,struct xdma_transfer *t,bool rollback)
{
 assert(t->desc_reserved);assert(rollback || t->state==TRANSFER_STATE_COMPLETED);
 ++desc_releases;e->desc_used=0;t->desc_reserved=false;
}
static void xdma_thread_wake_engine(struct xdma_engine *e) { (void)e; }
static long wait_transfer(void)
{
 int mode=(!fail_chunk || (int)queues==fail_chunk)?wait_mode:0;
 if(mode==4) {
  pthread_mutex_lock(&wait_lock);++waiting_count;pthread_cond_broadcast(&wait_cond);
  while(waiting->state==TRANSFER_STATE_SUBMITTED) pthread_cond_wait(&wait_cond,&wait_lock);
  pthread_mutex_unlock(&wait_lock);return 1;
 }
 if(mode==1)return 0;
 if(mode==2)return -ERESTARTSYS;
 if(mode==3) { waiting->state=TRANSFER_STATE_FAILED;list_del_init(&waiting->entry);return 1; }
 memset(current_owner->sgt.sgl->data,0x3c,current_owner->len);
 waiting->state=TRANSFER_STATE_COMPLETED;list_del_init(&waiting->entry);return 1;
}
#define msecs_to_jiffies(t) (t)
#define xlx_wait_event_interruptible_timeout(w,c,t) ((void)(w),(void)(c),(void)(t),wait_transfer())
#define xlx_wait_event_interruptible(w,c) ((void)(w),(void)(c),wait_transfer())
struct xdma_cdev { struct xdma_dev *xdev; struct xdma_engine *engine; };
struct file { void *private_data; };
static int xcdev_check(const char *n,struct xdma_cdev *d,int e) { (void)n;(void)d;(void)e;return 0; }
static int check_transfer_align(struct xdma_engine *e,const void *b,size_t c,loff_t p,int f)
{ (void)e;(void)b;(void)c;(void)p;(void)f;return 0; }
static void *kzalloc(size_t n,int f) { (void)f;return calloc(1,n); }
static void kfree(void *p) { free(p); }
static int char_sgdma_alloc_dma_buf(struct xdma_io_cb *c,bool w)
{ if(w && copyin_failure)return -EFAULT;current_owner=c;
 c->private_pages=1;++buffers_allocated;c->sgt.sgl=calloc(1,sizeof(struct scatterlist));c->sgt.orig_nents=1;
 c->sgt.sgl->data=calloc(1,c->len);if(w)memcpy(c->sgt.sgl->data,c->buf,c->len);
 if(pause_allocation) { pthread_mutex_lock(&wait_lock);allocation_paused=true;pthread_cond_broadcast(&wait_cond);
 while(!allow_allocation_return) { pthread_cond_wait(&wait_cond,&wait_lock); }
 pthread_mutex_unlock(&wait_lock); }
 return 0; }
static void char_sgdma_free_dma_buf(struct xdma_io_cb *c)
{ assert(c->private_pages && !c->quarantined);++buffers_freed;c->private_pages=0;free(c->sgt.sgl->data);free(c->sgt.sgl); }
static bool copyout_failure;
static unsigned int copyouts;
static int char_sgdma_copy_dma_buf(struct xdma_io_cb *c,size_t n)
{ assert(unmaps==maps && !c->quarantined && n<=c->len);++copyouts;
 if(copyout_failure)return -EFAULT;
 memcpy(c->buf,c->sgt.sgl->data,n);return 0; }
static void setup(struct xdma_dev *d,struct pci_dev *p,struct pci_bus *b)
{
 memset(d,0,sizeof(*d));memset(p,0,sizeof(*p));memset(b,0,sizeof(*b));
 p->refs=1;p->bus=b;b->number=5;p->devfn=1;
 d->refs=1;d->pdev=p;d->generation=42;d->pci_bus=5;d->pci_devfn=1;
 d->h2c_channel_max=d->c2h_channel_max=1;
 d->fault_notify=notify_fault;d->fault_context=d;
 pthread_mutex_init(&d->lock,NULL);INIT_LIST_HEAD(&d->quarantine_entry);
 INIT_LIST_HEAD(&xdma_quarantine_list);
 struct xdma_engine *e[]={&d->engine_h2c[0],&d->engine_c2h[0]};
 for(unsigned int i=0;i<2;i++) {
  pthread_mutex_init(&e[i]->lock,NULL);pthread_mutex_init(&e[i]->desc_lock,NULL);
  pthread_mutex_init(&e[i]->user_io_lock,NULL);pthread_mutex_init(&e[i]->perf_lock,NULL);INIT_LIST_HEAD(&e[i]->transfer_list);
  e[i]->xdev=d;e[i]->magic=MAGIC_ENGINE;e[i]->dir=i?DMA_FROM_DEVICE:DMA_TO_DEVICE;
 }
}
'''

def implementation():
    names=('xdma_dma_owner_get','xdma_dma_owner_put','xdma_binding_is_quarantined',
           'engine_quarantine_wake','xdma_device_quarantine','engine_has_dma_owner',
           'xdma_device_cancel_active','xdma_device_begin_remove','xdma_device_clear_offline',
           'request_quarantine_locked','transfer_result_bytes','xdma_xfer_submit')
    return '\n'.join(function('libxdma.c',n) for n in names)+'\n'+function('cdev_sgdma.c','char_sgdma_read_write')

class FaultOwnership(unittest.TestCase):
    def run_case(self,body):
        native(PREAMBLE+implementation()+r'''
int main(void) {
 struct xdma_dev d;struct pci_dev p;struct pci_bus b;setup(&d,&p,&b);
 struct xdma_cdev c={.xdev=&d,.engine=&d.engine_c2h[0]};struct file f={.private_data=&c};
 loff_t pos=0;char payload[512];
'''+body+'\nreturn 0;\n}\n')

    def test_normal_single_and_multiple_chunks_release_owners(self):
        self.run_case(r'''
 for(chunks=1;chunks<=3;chunks++) {
  ssize_t result=char_sgdma_read_write(&f,payload,128*chunks,&pos,false);
  assert(result==(ssize_t)(128*chunks));
  assert(!d.flags && !d.engine_c2h[0].dma_refs_held);
  assert(module_refs==1 && d.refs==1 && p.refs==1);
 }
 assert(maps==3 && unmaps==3 && req_frees==3 && desc_releases==6);
 assert(buffers_allocated==3 && buffers_freed==3 && !notifications);
''')

    def test_unpublished_failures_release_mapping_and_private_storage(self):
        self.run_case(r'''
 for(int stage=0;stage<5;stage++) {
  map_failure=stage==0;allocation_failure=stage==1;init_failure=stage==2;
  queue_failure=stage==3;module_denied=stage==4;
  assert(char_sgdma_read_write(&f,payload,128,&pos,false)<0);
  assert(!d.flags && !d.engine_c2h[0].dma_refs_held);
  assert(module_refs==1 && d.refs==1 && p.refs==1);
 }
 assert(buffers_allocated==5 && buffers_freed==5 && maps==4 && unmaps==3 && desc_releases==1);
 assert(!notifications);
''')

    def test_pci_fault_quarantine_wakes_without_register_stop(self):
        self.run_case(r"""
 struct xdma_engine *e=&d.engine_c2h[0];
 struct xdma_transfer pending={.state=TRANSFER_STATE_SUBMITTED};
 INIT_LIST_HEAD(&pending.entry);
 list_add_tail(&pending.entry,&e->transfer_list);
 d.flags=XDEV_FLAG_PCI_FAULT|XDEV_FLAG_OFFLINE;
 xdma_device_quarantine(&d,-EIO);
 assert(pending.state==TRANSFER_STATE_FAILED);
 assert(d.flags==(XDEV_FLAG_PCI_FAULT|XDEV_FLAG_OFFLINE|XDEV_FLAG_QUARANTINED));
 assert(xdma_binding_is_quarantined(&p));
 assert(stops==0 && wakes==1 && notifications==1);
 (void)f; (void)pos; (void)payload;
""")

    def test_timeout_signal_and_error_retain_complete_request(self):
        for mode,error in ((1,'ETIMEDOUT'),(2,'ERESTARTSYS'),(3,'EIO')):
            with self.subTest(mode=mode):
                self.run_case(r'''
 wait_mode='''+str(mode)+r''';
 assert(char_sgdma_read_write(&f,payload,128,&pos,false)==-'''+error+r''');
 struct xdma_engine *e=&d.engine_c2h[0];
 assert((d.flags&(XDEV_FLAG_QUARANTINED|XDEV_FLAG_OFFLINE))==3);
 assert(e->quarantined_req && e->quarantined_req->owner_cb->quarantined);
 assert(e->quarantined_req->owner_cb->private_pages==1 && e->dma_refs_held);
 assert(e->quarantined_req->sgt->sgl && e->quarantined_req->sgt->nents==1);
 assert(e->quarantined_req->tfer[0].desc_reserved && e->desc_used==1);
 assert(!buffers_freed && !unmaps && !req_frees && !desc_releases);
 assert(module_refs==3 && p.refs==3 && d.refs==3 && notifications==1);
 assert(list_empty(&e->transfer_list));
 assert(xdma_binding_is_quarantined(&p));
 ++p.devfn;assert(!xdma_binding_is_quarantined(&p));--p.devfn;
 unsigned int oldmaps=maps,oldmutations=mutations;
 assert(char_sgdma_read_write(&f,payload,128,&pos,false)==-EBUSY);
 assert(maps==oldmaps && mutations==oldmutations && e->quarantined_req->owner_cb->private_pages==1);
 xdma_device_quarantine(&d,-ENODEV);
 assert(notifications==1 && module_refs==3 && d.fault_error==-'''+error+r''');
 /* Late hardware writes target retained objects, never recycled allocations. */
 waiting->completed_ns=999;assert(e->quarantined_req->tfer[0].completed_ns==999);
''')

    def test_fault_after_completed_chunk_does_not_report_partial_success(self):
        self.run_case(r'''
 chunks=3;wait_mode=1;fail_chunk=2;
 assert(char_sgdma_read_write(&f,payload,384,&pos,false)==-ETIMEDOUT);
 assert(desc_releases==1 && queues==2 && !unmaps && !buffers_freed && !req_frees);
 assert(d.engine_c2h[0].quarantined_req->owner_cb->len==384);
''')

    def test_remove_cancels_and_wakes_active_owners_without_free(self):
        self.run_case(r'''
 struct xdma_engine *a=&d.engine_h2c[0],*z=&d.engine_c2h[0];
 assert(!xdma_dma_owner_get(a));assert(!xdma_dma_owner_get(z));
 struct xdma_transfer x={.state=TRANSFER_STATE_SUBMITTED},y=x;
 INIT_LIST_HEAD(&x.entry);INIT_LIST_HEAD(&y.entry);
 list_add_tail(&x.entry,&a->transfer_list);list_add_tail(&y.entry,&z->transfer_list);
 xdma_device_cancel_active(&d,-ENODEV);
 assert(x.state==TRANSFER_STATE_FAILED && y.state==TRANSFER_STATE_FAILED);
 assert(wakes==2 && stops==2 && notifications==1);
 assert(a->dma_refs_held && z->dma_refs_held && module_refs==4);
 assert(!unmaps && !desc_releases && !req_frees);
 assert(xdma_dma_owner_get(a)==-EBUSY && module_refs==4);
''')

    def test_size_cap_rejects_before_private_allocation(self):
        self.run_case(r'''
 assert(char_sgdma_read_write(&f,payload,XDMA_SYNC_MAX_BYTES+1ULL,&pos,false)==-EMSGSIZE);
 assert(!buffers_allocated && !maps && module_refs==1);
 assert(char_sgdma_read_write(&f,payload,0,&pos,false)==0);
''')

    def test_post_publication_queue_error_cannot_unwind_owned_dma(self):
        self.run_case(r'''
 queue_failure=2;
 assert(char_sgdma_read_write(&f,payload,128,&pos,false)==-EIO);
 assert(d.engine_c2h[0].quarantined_req && !buffers_freed && !unmaps && !desc_releases);
 assert(module_refs==3 && d.flags==3);
''')

    def test_removal_fence_is_sticky_across_online_attempts(self):
        self.run_case(r'''
 xdma_device_begin_remove(&d);
 assert(d.flags==(XDEV_FLAG_OFFLINE|XDEV_FLAG_REMOVING));
 assert(xdma_device_clear_offline(&d)==-ENODEV);
 assert(xdma_dma_owner_get(&d.engine_c2h[0])==-EBUSY);
 assert(d.flags==(XDEV_FLAG_OFFLINE|XDEV_FLAG_REMOVING) && module_refs==1);
''')

    def test_remove_fence_covers_file_operation_before_dma_owner(self):
        self.run_case(r'''
 xdma_device_cancel_active(&d,-ENODEV);
 assert(d.flags==XDEV_FLAG_OFFLINE && !notifications && module_refs==1);
 assert(xdma_dma_owner_get(&d.engine_c2h[0])==-EBUSY);
 assert(char_sgdma_read_write(&f,payload,128,&pos,false)==-EBUSY);
 assert(!maps && !mutations && !buffers_allocated && !buffers_freed);
''')

    def test_parallel_owned_waiters_cancel_without_deadlock(self):
        native(PREAMBLE+implementation()+r'''
struct thread_arg { struct file file; ssize_t result; };
static void *read_thread(void *p) {
 struct thread_arg *a=p;char data[128]={0};loff_t pos=0;
 struct xdma_cdev *c=a->file.private_data;
 a->result=char_sgdma_read_write(&a->file,data,sizeof(data),&pos,c->engine->dir==DMA_TO_DEVICE);
 return NULL;
}
int main(void) {
 alarm(5);
 struct xdma_dev d;struct pci_dev p;struct pci_bus b;setup(&d,&p,&b);
 struct xdma_cdev c[2]={{.xdev=&d,.engine=&d.engine_c2h[0]}, {.xdev=&d,.engine=&d.engine_h2c[0]}};
 struct thread_arg a[2]={{{&c[0]},0},{{&c[1]},0}};pthread_t threads[2];
 wait_mode=4;
 for(unsigned int i=0;i<2;i++) assert(!pthread_create(&threads[i],NULL,read_thread,&a[i]));
 pthread_mutex_lock(&wait_lock);
 while(waiting_count!=2) pthread_cond_wait(&wait_cond,&wait_lock);
 pthread_mutex_unlock(&wait_lock);
 xdma_device_cancel_active(&d,-ENODEV);
 for(unsigned int i=0;i<2;i++) assert(!pthread_join(threads[i],NULL));
 assert(a[0].result==-EIO && a[1].result==-EIO);
 assert(d.engine_c2h[0].quarantined_req && d.engine_h2c[0].quarantined_req);
 assert(buffers_allocated==2 && !buffers_freed && maps==2 && !unmaps && !desc_releases);
 assert(module_refs==4 && d.refs==4 && p.refs==4 && notifications==1);
 return 0;
}
''')

    def test_remove_race_paused_after_allocation_before_owner_get(self):
        native(PREAMBLE+implementation()+r'''
struct thread_arg { struct file file; ssize_t result; };
static void *read_thread(void *p) {
 struct thread_arg *a=p;char data[128]={0};loff_t pos=0;
 a->result=char_sgdma_read_write(&a->file,data,sizeof(data),&pos,false);return NULL;
}
int main(void) {
 alarm(5);
 struct xdma_dev d;struct pci_dev p;struct pci_bus b;setup(&d,&p,&b);
 struct xdma_cdev c={.xdev=&d,.engine=&d.engine_c2h[0]};
 struct thread_arg a={{&c},0};pthread_t thread;
 pause_allocation=true;assert(!pthread_create(&thread,NULL,read_thread,&a));
 pthread_mutex_lock(&wait_lock);
 while(!allocation_paused) pthread_cond_wait(&wait_cond,&wait_lock);
 pthread_mutex_unlock(&wait_lock);
 assert(!d.engine_c2h[0].dma_refs_held && buffers_allocated==1 && !maps);
 xdma_device_begin_remove(&d);
 assert(xdma_device_clear_offline(&d)==-ENODEV);
 pthread_mutex_lock(&wait_lock);allow_allocation_return=true;pthread_cond_broadcast(&wait_cond);
 pthread_mutex_unlock(&wait_lock);
 assert(!pthread_join(thread,NULL));
 assert(a.result==-EBUSY && buffers_freed==1 && !maps && !mutations);
 assert(d.flags==(XDEV_FLAG_OFFLINE|XDEV_FLAG_REMOVING) && module_refs==1 && !notifications);
 return 0;
}
''')

    def test_coherent_pools_survive_quarantined_teardown(self):
        cleanup=function('libxdma.c','engine_free_resource')
        native(PREAMBLE+implementation()+r'''
#define dbg_sg(...) ((void)0)
#define dbg_init(...) ((void)0)
#define XDMA_TRANSFER_MAX_DESC 2048
struct xdma_poll_wb { unsigned int status,completed; };

static unsigned int coherent_frees;
static void dma_free_coherent(unsigned int *device,size_t length,void *ptr,dma_addr_t bus)
{ (void)device;(void)length;(void)bus;assert(ptr);++coherent_frees; }
'''+cleanup+r'''
int main(void) {
 struct xdma_dev d;struct pci_dev p;struct pci_bus b;setup(&d,&p,&b);
 struct xdma_engine *e=&d.engine_c2h[0];
 e->desc=(void*)1;e->poll_mode_addr_virt=(void*)2;e->cyclic_result=(void*)3;
 d.flags=XDEV_FLAG_QUARANTINED|XDEV_FLAG_OFFLINE;
 engine_free_resource(e);
 assert(!coherent_frees && e->desc && e->poll_mode_addr_virt && e->cyclic_result);
 /* Separate never-published binding models ordinary probe unwind. */
 struct xdma_dev safe;struct pci_dev p2;struct pci_bus b2;setup(&safe,&p2,&b2);
 e=&safe.engine_c2h[0];e->desc=(void*)1;e->poll_mode_addr_virt=(void*)2;e->cyclic_result=(void*)3;
 engine_free_resource(e);
 assert(coherent_frees==3 && !e->desc && !e->poll_mode_addr_virt && !e->cyclic_result);
 return 0;
}
''')

    def test_cyclic_stop_retains_hardware_resources(self):
        stop=function('libxdma.c','engine_cyclic_stop')
        native(PREAMBLE+implementation()+stop+r'''
int main(void) {
 struct xdma_dev d;struct pci_dev p;struct pci_bus b;setup(&d,&p,&b);
 struct xdma_engine *e=&d.engine_c2h[0];
 struct xdma_transfer t={.cyclic=1,.published=true};INIT_LIST_HEAD(&t.entry);
 struct xdma_performance_ioctl perf={.transfer_size=1024};
 e->xdma_perf=&perf;e->perf_buf_virt=(void*)0x1234;
 assert(!xdma_dma_owner_get(e));list_add_tail(&t.entry,&e->transfer_list);
 spin_lock(&e->lock);assert(engine_cyclic_stop(e)==&t);spin_unlock(&e->lock);
 assert(e->perf_buf_virt==(void*)0x1234 && e->xdma_perf==&perf && !list_empty(&e->transfer_list));
 xdma_device_quarantine(&d,-EIO);
 assert(t.state==TRANSFER_STATE_FAILED && e->dma_refs_held);
 assert(e->perf_buf_virt==(void*)0x1234 && e->xdma_perf==&perf);
 assert(module_refs==3 && p.refs==3 && d.refs==3);
 return 0;
}
''')

    def test_fault_work_and_remove_drain_without_lock_cycle(self):
        native(r'''
#include <assert.h>
#include <stdbool.h>
#include <stddef.h>
#include <pthread.h>
#include <stdatomic.h>
#include <errno.h>
#include <unistd.h>
#define MAX_USER_IRQ 16
#define pr_info(...) ((void)0)
#define container_of(p,t,m) ((t*)((char*)(p)-offsetof(t,m)))
#define spin_lock_irqsave(p,f) ((f)=0,assert(!pthread_mutex_lock(p)))
#define spin_unlock_irqrestore(p,f) ((void)(f),assert(!pthread_mutex_unlock(p)))
#define smp_store_release(p,v) atomic_store_explicit((p),(v),memory_order_release)
struct work_struct { pthread_t thread; void (*fn)(struct work_struct *); bool pending; };
struct xdma_dev { void (*fault_notify)(void *); void *fault_context; struct {unsigned int events_wq;} user_irq[16]; };
struct xdma_pci_dev {
 struct xdma_dev *xdev; void *pdev; int cdev_lifetime;
 pthread_rwlock_t access_lock; pthread_mutex_t fault_lock;
 atomic_bool interfaces_ready; bool removing;struct work_struct fault_work;
};
static pthread_mutex_t state=PTHREAD_MUTEX_INITIALIZER;
static pthread_cond_t changed=PTHREAD_COND_INITIALIZER;
static bool reader_ready,release_reader,worker_started;
static unsigned int schedules,revocations,closes,puts;
static void *work_thread(void *p) {
 struct work_struct *w=p;
 pthread_mutex_lock(&state);worker_started=true;pthread_cond_broadcast(&changed);pthread_mutex_unlock(&state);
 w->fn(w);return NULL;
}
static void schedule_work(struct work_struct *w)
{ assert(!w->pending);w->pending=true;++schedules;assert(!pthread_create(&w->thread,NULL,work_thread,w)); }
static void cancel_work_sync(struct work_struct *w)
{ if(w->pending) { assert(!pthread_join(w->thread,NULL));w->pending=false; } }
static void wake_up_interruptible_all(unsigned int *w) { ++*w; }
static void xpdev_stop_access(struct xdma_pci_dev *p)
{ assert(!pthread_rwlock_wrlock(&p->access_lock));++revocations; }
static void up_write(pthread_rwlock_t *p) { assert(!pthread_rwlock_unlock(p)); }
static void xpdev_destroy_interfaces(struct xdma_pci_dev *p) { (void)p; }
static void xdma_device_close(void *pci,struct xdma_dev *d) { (void)pci;(void)d;++closes; }
static void kobject_put(int *k) { (void)k;++puts; }
static void xdma_device_begin_remove(struct xdma_dev *d) {
 (void)d;pthread_mutex_lock(&state);release_reader=true;pthread_cond_broadcast(&changed);pthread_mutex_unlock(&state);
}
''' + '\n'.join(function('xdma_mod.c',n) for n in ('xpdev_fault_work','xpdev_fault_notify','xpdev_free')) + r'''
static void *reader(void *arg) {
 struct xdma_pci_dev *p=arg;assert(!pthread_rwlock_rdlock(&p->access_lock));
 pthread_mutex_lock(&state);reader_ready=true;pthread_cond_broadcast(&changed);
 while(!release_reader) pthread_cond_wait(&changed,&state);
 pthread_mutex_unlock(&state);assert(!pthread_rwlock_unlock(&p->access_lock));return NULL;
}
int main(void) {
 alarm(5);struct xdma_dev d={0};struct xdma_pci_dev p={.xdev=&d};pthread_t r;
 pthread_rwlock_init(&p.access_lock,NULL);pthread_mutex_init(&p.fault_lock,NULL);
 atomic_init(&p.interfaces_ready,true);p.fault_work.fn=xpdev_fault_work;
 assert(!pthread_create(&r,NULL,reader,&p));
 pthread_mutex_lock(&state);while(!reader_ready)pthread_cond_wait(&changed,&state);pthread_mutex_unlock(&state);
 xpdev_fault_notify(&p);
 pthread_mutex_lock(&state);while(!worker_started)pthread_cond_wait(&changed,&state);pthread_mutex_unlock(&state);
 xpdev_free(&p);assert(!pthread_join(r,NULL));
 assert(p.removing && !p.interfaces_ready && schedules==1 && revocations==2 && closes==1 && puts==1);
 xpdev_fault_notify(&p);assert(schedules==1); /* no work after remove's fence */
 return 0;
}
''')

    def test_tools_chunk_memory_and_fixed_address_transfers(self):
        code='\n'.join(function('../tools/dma_utils.c',n) for n in ('dma_buffer_fixed_address','read_to_buffer','write_from_buffer'))
        native(r'''
#include <assert.h>
#include <stdbool.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <errno.h>
#include <unistd.h>
#define RW_MAX_SIZE (4U*1024U*1024U)
#define XDMA_ADDRMODE_MEMORY 0
#define XDMA_ADDRMODE_FIXED 1
#define IOCTL_XDMA_ADDRMODE_GET 123
static bool fixed;
static unsigned int calls,seeks;
static size_t lengths[4];static off_t offsets[4];
static int fake_ioctl(int fd,int request,int *mode)
{ (void)fd;assert(request==IOCTL_XDMA_ADDRMODE_GET);*mode=fixed;return 0; }
static off_t fake_lseek(int fd,off_t offset,int whence)
{ (void)fd;assert(whence==SEEK_SET);offsets[seeks++]=offset;return offset; }
static ssize_t fake_read(int fd,void *buffer,size_t length)
{ (void)fd;(void)buffer;assert(length<=RW_MAX_SIZE && calls<4);lengths[calls++]=length;return length; }
static ssize_t fake_write(int fd,const void *buffer,size_t length)
{ return fake_read(fd,(void*)buffer,length); }
#define ioctl fake_ioctl
#define lseek fake_lseek
#define read fake_read
#define write fake_write
''' + code + r'''
int main(void) {
 size_t total=2ULL*RW_MAX_SIZE+123;char *data=malloc(total);assert(data);
 for(int direction=0;direction<2;direction++) for(int mode=0;mode<2;mode++) {
  fixed=mode;calls=seeks=0;off_t base=mode?0:128;
  ssize_t count=direction?write_from_buffer("fixture",1,data,total,base):read_to_buffer("fixture",1,data,total,base);
  assert(count==(ssize_t)total && calls==3 && seeks==3);
  assert(lengths[0]==RW_MAX_SIZE && lengths[1]==RW_MAX_SIZE && lengths[2]==123);
  for(unsigned int i=0;i<3;i++) assert(offsets[i]==(fixed?0:(off_t)(128+i*(uint64_t)RW_MAX_SIZE)));
 }
 free(data);return 0;
}
''')

    def test_minimum_kernel_preprocessor_guard(self):
        import re
        import subprocess
        header=(Path(__file__).resolve().parents[1]/'linuxdriver/xdma/libxdma.h').read_text()
        guard=re.search(r'#if LINUX_VERSION_CODE < KERNEL_VERSION\(5, 18, 0\).*?#endif',header,re.S).group()
        for major,minor,accepted in ((5,17,False),(5,18,True),(6,18,True)):
            source=f'#define KERNEL_VERSION(a,b,c) (((a)<<16)|((b)<<8)|(c))\n#define LINUX_VERSION_CODE KERNEL_VERSION({major},{minor},0)\n'+guard+'\n'
            result=subprocess.run(['cc','-E','-x','c','-'],input=source,text=True,capture_output=True)
            self.assertEqual(result.returncode==0,accepted)
            if not accepted:
                self.assertIn('requires Linux 5.18 or newer',result.stderr)

    def test_address_mode_cannot_mutate_an_owned_or_fenced_engine(self):
        preamble=PREAMBLE.replace('struct xdma_dev;','struct mode_regs {u32 control_w1s,control_w1c;};\nstruct xdma_dev;',1)
        preamble=preamble.replace('int channel,shutdown,running,streaming,eop_flush,desc_used;',
            'int channel,shutdown,running,streaming,eop_flush,desc_used;\n bool non_incr_addr;struct mode_regs *regs;')
        native(preamble+implementation()+r'''
#define dbg_perf(...) ((void)0)
#define XDMA_CTRL_NON_INCR_ADDR 1
static bool bad_user;
#define get_user(dst,p) (bad_user?-EFAULT:((dst)=*(p),0))
static unsigned int mode_writes,align_reads;
static void write_register(u32 word,u32 *address,unsigned long offset)
{ (void)word;(void)address;(void)offset;++mode_writes; }
static void engine_alignments(struct xdma_engine *engine)
{ (void)engine;++align_reads; }
''' + function('libxdma.c','engine_addrmode_set')+r'''
int main(void) {
 struct xdma_dev d;struct pci_dev p;struct pci_bus b;setup(&d,&p,&b);
 struct xdma_engine *e=&d.engine_c2h[0];struct mode_regs regs={0};e->regs=&regs;
 int requested=1;
 assert(!engine_addrmode_set(e,(unsigned long)&requested));
 assert(e->non_incr_addr && mode_writes==1 && align_reads==1);
 e->dma_refs_held=true;requested=0;
 assert(engine_addrmode_set(e,(unsigned long)&requested)==-EBUSY);
 e->dma_refs_held=false;d.flags=XDEV_FLAG_OFFLINE;
 assert(engine_addrmode_set(e,(unsigned long)&requested)==-EBUSY);
 d.flags=0;bad_user=true;
 assert(engine_addrmode_set(e,(unsigned long)&requested)==-EFAULT);
 assert(e->non_incr_addr && mode_writes==1 && align_reads==1);
 return 0;
}
''')

    def test_late_dma_cannot_touch_reused_userspace_buffer(self):
        self.run_case(r'''
 memset(payload,0x5a,sizeof(payload));wait_mode=1;
 assert(char_sgdma_read_write(&f,payload,128,&pos,false)==-ETIMEDOUT);
 struct xdma_io_cb *owned=d.engine_c2h[0].quarantined_req->owner_cb;
 assert(owned->sgt.sgl->data!=(unsigned char*)payload && !copyouts);
 memset(payload,0xa5,sizeof(payload));
 memset(owned->sgt.sgl->data,0x33,128); /* late device write to private storage */
 for(size_t i=0;i<sizeof(payload);i++)assert((unsigned char)payload[i]==0xa5);
 assert(!unmaps && !buffers_freed && !copyouts);
''')

    def test_copy_failures_obey_publication_and_retirement_boundaries(self):
        self.run_case(r'''
 copyin_failure=true;c.engine=&d.engine_h2c[0];
 assert(char_sgdma_read_write(&f,payload,128,&pos,true)==-EFAULT);
 assert(!maps && !queues && !buffers_allocated && module_refs==1);
 copyin_failure=false;c.engine=&d.engine_c2h[0];copyout_failure=true;
 assert(char_sgdma_read_write(&f,payload,128,&pos,false)==-EFAULT);
 assert(maps==1 && unmaps==1 && buffers_allocated==1 && buffers_freed==1 && desc_releases==1 && req_frees==1);
 assert(!d.flags && module_refs==1 && !d.engine_c2h[0].dma_refs_held);
''')

    def test_partial_eop_copies_only_validated_completed_bytes(self):
        self.run_case(r'''
 memset(payload,0xa5,sizeof(payload));
 c.engine->streaming=1;c.engine->eop_flush=1;chunks=2;result_bytes=37;
 assert(char_sgdma_read_write(&f,payload,256,&pos,false)==37);
 assert(queues==1 && unmaps==1 && copyouts==1 && buffers_freed==1);
 for(size_t i=0;i<sizeof(payload);i++)assert((unsigned char)payload[i]==(i<37?0x3c:0xa5));
 result_bytes=129;chunks=1;
 assert(char_sgdma_read_write(&f,payload,128,&pos,false)==-EIO);
 assert(d.flags==3 && copyouts==1 && unmaps==1 && buffers_freed==1);
 assert(c.engine->quarantined_req && c.engine->quarantined_req->owner_cb);
''')

    def test_streaming_result_metadata_is_bounded_before_copy_or_release(self):
        self.run_case(r'''
 struct xdma_result result[2]={{.length=100},{.length=20}};
 struct xdma_desc desc[2]={{.bytes=100},{.bytes=100}};
 struct xdma_transfer t={.res_virt=result,.desc_virt=desc,.desc_num=2,.desc_cmpl=2};
 size_t completed=999;c.engine->streaming=1;c.engine->eop_flush=1;
 assert(!transfer_result_bytes(c.engine,&t,120,&completed) && completed==120);
 assert(transfer_result_bytes(c.engine,&t,119,&completed)==-EIO);
 result[1].length=101;assert(transfer_result_bytes(c.engine,&t,1000,&completed)==-EIO);
 result[1].length=20;t.desc_cmpl=3;assert(transfer_result_bytes(c.engine,&t,1000,&completed)==-EIO);
 t.desc_cmpl=-1;assert(transfer_result_bytes(c.engine,&t,1000,&completed)==-EIO);
''')

    def test_same_engine_queued_callers_cannot_expand_private_allocation(self):
        native(PREAMBLE+implementation()+r'''
struct thread_arg { struct file file; ssize_t result; };
static void *read_thread(void *p) {
 struct thread_arg *a=p;char data[128]={0};loff_t pos=0;
 a->result=char_sgdma_read_write(&a->file,data,sizeof(data),&pos,false);return NULL;
}
int main(void) {
 alarm(5);struct xdma_dev d;struct pci_dev p;struct pci_bus b;setup(&d,&p,&b);
 struct xdma_cdev c={.xdev=&d,.engine=&d.engine_c2h[0]};
 struct thread_arg a[2]={{{&c},0},{{&c},0}};pthread_t threads[2];wait_mode=4;
 assert(!pthread_create(&threads[0],NULL,read_thread,&a[0]));
 pthread_mutex_lock(&wait_lock);while(waiting_count!=1)pthread_cond_wait(&wait_cond,&wait_lock);pthread_mutex_unlock(&wait_lock);
 assert(!pthread_create(&threads[1],NULL,read_thread,&a[1]));
 pthread_mutex_lock(&wait_lock);while(user_io_attempts!=2)pthread_cond_wait(&wait_cond,&wait_lock);pthread_mutex_unlock(&wait_lock);
 assert(buffers_allocated==1 && !buffers_freed && maps==1 && queues==1);
 xdma_device_begin_remove(&d);
 for(unsigned int i=0;i<2;i++)assert(!pthread_join(threads[i],NULL));
 assert(a[0].result==-EIO && a[1].result==-EBUSY);
 assert(buffers_allocated==1 && !buffers_freed && maps==1 && queues==1 && notifications==1);
 return 0;
}
''')

    def test_short_nonfinal_descriptor_and_empty_completion_are_faults(self):
        self.run_case(r'''
 struct xdma_result result[2]={{.length=37},{.length=128}};
 struct xdma_desc desc[2]={{.bytes=128},{.bytes=128}};
 struct xdma_transfer t={.res_virt=result,.desc_virt=desc,.desc_num=2,.desc_cmpl=2};
 size_t completed=999;c.engine->streaming=1;c.engine->eop_flush=1;
 assert(transfer_result_bytes(c.engine,&t,256,&completed)==-EIO);
 result[0].length=128;result[1].length=37;c.engine->eop_flush=0;
 assert(transfer_result_bytes(c.engine,&t,256,&completed)==-EIO);
 t.desc_cmpl=1;assert(transfer_result_bytes(c.engine,&t,256,&completed)==-EIO);
 t.desc_cmpl=0;c.engine->eop_flush=1;
 assert(transfer_result_bytes(c.engine,&t,256,&completed)==-EIO);
''')

    def test_short_result_cannot_continue_to_a_subsequent_transfer(self):
        self.run_case(r'''
 memset(payload,0xa5,sizeof(payload));
 c.engine->streaming=1;c.engine->eop_flush=0;chunks=2;result_bytes=37;
 assert(char_sgdma_read_write(&f,payload,256,&pos,false)==-EIO);
 assert(queues==1 && mutations==1 && !copyouts && !unmaps && !buffers_freed);
 assert(c.engine->quarantined_req && d.flags==3);
 for(size_t i=0;i<sizeof(payload);i++)assert((unsigned char)payload[i]==0xa5);
''')

if __name__=='__main__':
    unittest.main(verbosity=2)
