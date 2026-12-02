/* The kernel's asynchronous I/O (io_setup and its kin), as a database asks it: a
 * context; writes and reads handed in several at once, each with a word of its
 * own that comes back with its result; the pieces of one request in a list
 * (PWRITEV, PREADV); a request that tells an eventfd when it is done; what a
 * request of a descriptor that is not open is answered; results waited for with
 * a time (io_getevents, io_pgetevents); the ring the context is, read where the
 * context says it lies; io_cancel; io_destroy. Each as a system call. */
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <stdint.h>
#include <stdio.h>
#include <string.h>
#include <sys/eventfd.h>
#include <sys/syscall.h>
#include <sys/uio.h>
#include <time.h>
#include <unistd.h>

struct iocb { uint64_t data; uint32_t key, rw_flags; uint16_t opcode; int16_t prio; uint32_t fd; uint64_t buf, nbytes; int64_t offset; uint64_t reserved; uint32_t flags, resfd; };
struct event { uint64_t data, obj; int64_t res, res2; };
struct ring { uint32_t id, nr, head, tail, magic, compat, incompat, header_length; };

static const char *err(long r) {
    if (r >= 0) return "ok";
    switch (errno) {
    case EINVAL: return "EINVAL"; case EBADF: return "EBADF"; case EAGAIN: return "EAGAIN"; case EFAULT: return "EFAULT";
    case EINTR: return "EINTR"; case ENOSYS: return "ENOSYS"; default: return "another error";
    }
}

int main(void) {
    setvbuf(stdout, 0, _IONBF, 0);
    unlink("/tmp/r64m-aio");
    int fd = open("/tmp/r64m-aio", O_CREAT | O_RDWR, 0600);
    uint64_t ctx = 0;
    long r = syscall(SYS_io_setup, 8, &ctx);
    struct ring *ring = (struct ring *)(uintptr_t)ctx;
    printf("io_setup %s: a context %d, and where it says, a ring: magic %x, room for some %d, empty %d\n", err(r), ctx != 0, ring->magic, ring->nr >= 8, ring->head == ring->tail);
    uint64_t another = 1;
    r = syscall(SYS_io_setup, 8, &another);
    printf("io_setup into a word that is not zero: %s", err(r));
    r = syscall(SYS_io_setup, 0, &another);
    printf("; for no requests: %s\n", err(r));

    struct iocb w1, w2, bad;
    memset(&w1, 0, sizeof w1); memset(&w2, 0, sizeof w2); memset(&bad, 0, sizeof bad);
    w1.data = 0x1111; w1.opcode = 1 /* PWRITE */; w1.fd = fd; w1.buf = (uintptr_t)"first part, "; w1.nbytes = 12; w1.offset = 0;
    w2.data = 0x2222; w2.opcode = 1; w2.fd = fd; w2.buf = (uintptr_t)"second part"; w2.nbytes = 11; w2.offset = 12;
    struct iocb *two[2] = { &w1, &w2 };
    r = syscall(SYS_io_submit, ctx, 2L, two);
    printf("io_submit of two writes: %ld", r);
    struct event ev[4];
    memset(ev, 0, sizeof ev);
    r = syscall(SYS_io_getevents, ctx, 2L, 4L, ev, 0);
    /* In the order they were handed in, here: they are done at once. */
    printf("; io_getevents %ld: [%llx wrote %lld, its request %d] [%llx wrote %lld, its request %d]\n", r, (unsigned long long)ev[0].data, (long long)ev[0].res, ev[0].obj == (uintptr_t)&w1,
           (unsigned long long)ev[1].data, (long long)ev[1].res, ev[1].obj == (uintptr_t)&w2);

    char back[32] = {0};
    struct iocb rd;
    memset(&rd, 0, sizeof rd);
    rd.data = 0x3333; rd.opcode = 0 /* PREAD */; rd.fd = fd; rd.buf = (uintptr_t)back; rd.nbytes = 31; rd.offset = 6;
    struct iocb *one[1] = { &rd };
    syscall(SYS_io_submit, ctx, 1L, one);
    r = syscall(SYS_io_getevents, ctx, 1L, 4L, ev, 0);
    printf("a read from 6: %ld, %lld bytes \"%s\"\n", r, (long long)ev[0].res, back);

    char a[8] = {0}, b[8] = {0};
    struct iovec out[2] = { { "<", 1 }, { "list>", 5 } }, in[2] = { { a, 3 }, { b, 7 } };
    struct iocb wv, rv;
    memset(&wv, 0, sizeof wv); memset(&rv, 0, sizeof rv);
    wv.data = 0x4444; wv.opcode = 8 /* PWRITEV */; wv.fd = fd; wv.buf = (uintptr_t)out; wv.nbytes = 2; wv.offset = 23;
    one[0] = &wv;
    syscall(SYS_io_submit, ctx, 1L, one);
    syscall(SYS_io_getevents, ctx, 1L, 4L, ev, 0);
    long wrote = ev[0].res;
    rv.data = 0x5555; rv.opcode = 7 /* PREADV */; rv.fd = fd; rv.buf = (uintptr_t)in; rv.nbytes = 2; rv.offset = 20;
    one[0] = &rv;
    syscall(SYS_io_submit, ctx, 1L, one);
    syscall(SYS_io_getevents, ctx, 1L, 4L, ev, 0);
    printf("a write of a list of two: %ld; a read into a list of two from 20: %lld \"%s\" \"%s\"\n", wrote, (long long)ev[0].res, a, b);

    int efd = eventfd(0, EFD_NONBLOCK);
    struct iocb sync;
    memset(&sync, 0, sizeof sync);
    sync.data = 0x6666; sync.opcode = 2 /* FSYNC */; sync.fd = fd; sync.flags = 1 /* RESFD */; sync.resfd = efd;
    one[0] = &sync;
    r = syscall(SYS_io_submit, ctx, 1L, one);
    struct timespec while_ = { 2, 0 };
    long got = syscall(SYS_io_getevents, ctx, 1L, 4L, ev, &while_);
    uint64_t count = 0;
    long told = read(efd, &count, 8);
    printf("a sync that tells an eventfd: handed in %ld, done %ld with %lld, the eventfd told %ld of %llu\n", r, got, (long long)ev[0].res, told, (unsigned long long)count);

    bad.data = 0x7777; bad.opcode = 0; bad.fd = 999; bad.buf = (uintptr_t)back; bad.nbytes = 4;
    struct iocb *mixed[2] = { &rd, &bad };
    r = syscall(SYS_io_submit, ctx, 2L, mixed);
    printf("two, the second of a descriptor that is not open: %ld handed in", r);
    syscall(SYS_io_getevents, ctx, 1L, 4L, ev, 0);
    one[0] = &bad;
    r = syscall(SYS_io_submit, ctx, 1L, one);
    printf("; it alone: %s", err(r));
    bad.fd = fd; bad.opcode = 99;
    r = syscall(SYS_io_submit, ctx, 1L, one);
    printf("; an operation there is not: %s", err(r));
    r = syscall(SYS_io_submit, ctx, 0L, one);
    printf("; none: %ld\n", r);

    struct timespec brief = { 0, 5000000 };
    r = syscall(SYS_io_getevents, ctx, 1L, 4L, ev, &brief);
    printf("io_getevents with nothing done, for 5 ms: %ld", r);
    r = syscall(SYS_io_getevents, ctx, 0L, 4L, ev, 0);
    printf("; asking for none at least: %ld", r);
    r = syscall(333 /* io_pgetevents */, ctx, 1L, 4L, ev, &brief, 0);
    printf("; io_pgetevents for 5 ms: %ld", r);
    r = syscall(SYS_io_getevents, ctx, 3L, 2L, ev, 0);
    printf("; at least three into room for two: %s", err(r));
    printf("; the ring is empty %d\n", ring->head == ring->tail);

    struct event result;
    r = syscall(SYS_io_cancel, ctx, &rd, &result);
    printf("io_cancel of one that is done: %s", err(r));
    r = syscall(SYS_io_destroy, ctx);
    printf("; io_destroy %s", err(r));
    r = syscall(SYS_io_destroy, ctx);
    printf(", again: %s", err(r));
    r = syscall(SYS_io_submit, ctx, 1L, one);
    printf("; io_submit to it: %s\n", err(r));
    r = syscall(SYS_ioprio_get, 1, 0);
    long set = syscall(SYS_ioprio_set, 1, 0, (2 << 13) | 6);
    long now = syscall(SYS_ioprio_get, 1, 0);
    printf("ioprio_get %ld; set to best effort, 6: %s; then %lx\n", r, err(set), now);
    unlink("/tmp/r64m-aio");
    return 0;
}
