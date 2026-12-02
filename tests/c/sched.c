/* The calls of scheduling and priority, asked as system calls where a C library
 * would answer some of them itself: the policy and its parameter, read and set;
 * the range of priorities of each policy; the round-robin interval; the nice value
 * of a process, read and lowered, and that it cannot be raised again without the
 * right; the CPUs a thread may run on, narrowed to one and read back;
 * sched_getattr and sched_setattr. What needs a right the container has not is
 * refused as the kernel refuses it. */
#define _GNU_SOURCE
#include <errno.h>
#include <sched.h>
#include <stdint.h>
#include <stdio.h>
#include <string.h>
#include <sys/resource.h>
#include <sys/syscall.h>
#include <time.h>
#include <unistd.h>

struct attr { uint32_t size, policy; uint64_t flags; int32_t nice; uint32_t priority; uint64_t runtime, deadline, period; };

static const char *err(long r) { return r >= 0 ? "ok" : errno == EPERM ? "EPERM" : errno == EINVAL ? "EINVAL" : errno == ESRCH ? "ESRCH" : errno == EACCES ? "EACCES" : errno == E2BIG ? "E2BIG" : "another error"; }

int main(void) {
    setvbuf(stdout, 0, _IONBF, 0);
    struct sched_param p = { 99 };
    long r = syscall(SYS_sched_getscheduler, 0);
    printf("policy %ld", r);
    r = syscall(SYS_sched_getparam, 0, &p);
    printf(", its parameter %s %d\n", err(r), p.sched_priority);
    int policies[] = { SCHED_OTHER, SCHED_FIFO, SCHED_RR, SCHED_BATCH, SCHED_IDLE };
    for (int i = 0; i < 5; i++) {
        long lo = syscall(SYS_sched_get_priority_min, policies[i]), hi = syscall(SYS_sched_get_priority_max, policies[i]);
        printf("policy %d: priorities %ld to %ld\n", policies[i], lo, hi);
    }
    r = syscall(SYS_sched_get_priority_max, 77);
    printf("no such policy: %s\n", err(r));

    p.sched_priority = 0;
    r = syscall(SYS_sched_setscheduler, 0, SCHED_BATCH, &p);
    long now = syscall(SYS_sched_getscheduler, 0);
    printf("to batch: %s, now %ld\n", err(r), now);
    p.sched_priority = 5;
    r = syscall(SYS_sched_setparam, 0, &p);
    printf("a priority where the policy has none: %s\n", err(r));
    p.sched_priority = 10;
    r = syscall(SYS_sched_setscheduler, 0, SCHED_FIFO, &p);
    printf("to a real-time policy: %s\n", err(r));
    p.sched_priority = 0;
    r = syscall(SYS_sched_setscheduler, 0, SCHED_OTHER, &p);
    printf("back to the usual: %s\n", err(r));
    r = syscall(SYS_sched_getscheduler, 999999);
    printf("of nobody: %s\n", err(r));

    struct timespec interval = { -1, -1 };
    r = syscall(SYS_sched_rr_get_interval, 0, &interval);
    printf("the interval: %s, a time %d\n", err(r), interval.tv_sec == 0 && interval.tv_nsec >= 0 && interval.tv_nsec < 1000000000);

    /* The system call's own answer is 20 less the nice value. */
    r = syscall(SYS_getpriority, PRIO_PROCESS, 0);
    printf("getpriority says %ld", r);
    r = syscall(SYS_setpriority, PRIO_PROCESS, 0, 7);
    now = syscall(SYS_getpriority, PRIO_PROCESS, 0);
    printf("; nicer by 7: %s, then %ld", err(r), now);
    r = syscall(SYS_setpriority, PRIO_PROCESS, 0, 0);
    now = syscall(SYS_getpriority, PRIO_PROCESS, 0);
    printf("; back to 0: %s, then %ld\n", err(r), now);
    r = syscall(SYS_getpriority, 9, 0);
    printf("of no such kind: %s\n", err(r));

    cpu_set_t all, one, got;
    CPU_ZERO(&all);
    r = syscall(SYS_sched_getaffinity, 0, sizeof all, &all);
    int first = -1;
    for (int i = 0; i < CPU_SETSIZE && first < 0; i++) if (CPU_ISSET(i, &all)) first = i;
    printf("getaffinity gives a size %d and some CPU %d\n", r > 0 && r <= (long)sizeof all, first >= 0);
    CPU_ZERO(&one);
    CPU_SET(first, &one);
    r = syscall(SYS_sched_setaffinity, 0, sizeof one, &one);
    CPU_ZERO(&got);
    syscall(SYS_sched_getaffinity, 0, sizeof got, &got);
    printf("narrowed to one: %s, and it is the one %d of %d\n", err(r), CPU_ISSET(first, &got) != 0, CPU_COUNT(&got));
    CPU_ZERO(&one);
    r = syscall(SYS_sched_setaffinity, 0, sizeof one, &one);
    printf("to none: %s\n", err(r));
    r = syscall(SYS_sched_setaffinity, 0, sizeof all, &all);
    printf("back to all: %s\n", err(r));

    struct attr a;
    memset(&a, 0xff, sizeof a);
    r = syscall(SYS_sched_getattr, 0, &a, sizeof a, 0);
    printf("getattr %s: size %u, policy %u, nice %d, priority %u\n", err(r), a.size, a.policy, a.nice, a.priority);
    memset(&a, 0, sizeof a);
    a.size = sizeof a; a.policy = SCHED_OTHER; a.nice = 3;
    r = syscall(SYS_sched_setattr, 0, &a, 0);
    now = syscall(SYS_getpriority, PRIO_PROCESS, 0);
    printf("setattr with nice 3: %s, getpriority then %ld\n", err(r), now);
    a.size = 8;
    r = syscall(SYS_sched_setattr, 0, &a, 0);
    printf("a size too small: %s\n", err(r));
    return 0;
}
