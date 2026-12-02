/* POSIX timers and the calls beside them, each as a system call: timer_create with
 * a signal that carries a value; timer_settime, once and repeating; what the
 * handler is told (that it is a timer's, which timer, the value); timer_gettime
 * and timer_getoverrun; a timer that tells one thread; timer_delete, and what is
 * said of a timer that is not there; clock_settime, which a container refuses;
 * epoll_pwait2 with a time in nanoseconds; futex_waitv, which waits on several
 * words at once. */
#define _GNU_SOURCE
#include <errno.h>
#include <pthread.h>
#include <signal.h>
#include <stdint.h>
#include <stdio.h>
#include <string.h>
#include <sys/epoll.h>
#include <sys/syscall.h>
#include <time.h>
#include <unistd.h>

static const char *err(long r) {
    if (r >= 0) return "ok";
    switch (errno) {
    case EPERM: return "EPERM"; case EINVAL: return "EINVAL"; case EAGAIN: return "EAGAIN"; case ETIMEDOUT: return "ETIMEDOUT";
    case EFAULT: return "EFAULT"; case EBADF: return "EBADF"; case EINTR: return "EINTR"; default: return "another error";
    }
}

static volatile int fired, code, value, which, on_thread;
static void rang(int signal, siginfo_t *info, void *context) {
    /* What it was first, and that it rang last: the thread that waits for it reads
     * the rest once it sees it (R153: the other way round, a thread that waited
     * read on_thread before the handler on another thread had written it). */
    code = info->si_code; value = info->si_value.sival_int; which = info->si_timerid; on_thread = (int)syscall(SYS_gettid);
    fired++;
}

struct kernel_sigevent { union sigval value; int signo; int notify; int tid; char pad[44]; };
struct waiter { uint64_t val; uint64_t uaddr; uint32_t flags; uint32_t reserved; };

static volatile int thread_tid, release_thread;
static void *waits(void *a) {
    thread_tid = (int)syscall(SYS_gettid);
    while (!release_thread) usleep(1000);
    return 0;
}

int main(void) {
    setvbuf(stdout, 0, _IONBF, 0);
    struct sigaction sa;
    memset(&sa, 0, sizeof sa);
    sa.sa_sigaction = rang;
    sa.sa_flags = SA_SIGINFO;
    sigaction(SIGUSR1, &sa, 0);
    sigaction(SIGUSR2, &sa, 0);

    struct kernel_sigevent ev;
    memset(&ev, 0, sizeof ev);
    ev.notify = 0 /* SIGEV_SIGNAL */; ev.signo = SIGUSR1; ev.value.sival_int = 1234;
    int id = -1;
    long r = syscall(SYS_timer_create, CLOCK_MONOTONIC, &ev, &id);
    printf("timer_create %s", err(r));
    struct itimerspec once = { { 0, 0 }, { 0, 20000000 } }, left = { { 9, 9 }, { 9, 9 } }, old;
    r = syscall(SYS_timer_settime, id, 0, &once, &old);
    long g = syscall(SYS_timer_gettime, id, &left);
    printf("; set for 20 ms: %s, it had been unset %d; timer_gettime %s: some of it left %d, no interval %d\n", err(r), old.it_value.tv_sec == 0 && old.it_value.tv_nsec == 0, err(g),
           left.it_value.tv_sec == 0 && left.it_value.tv_nsec > 0 && left.it_value.tv_nsec <= 20000000, left.it_interval.tv_sec == 0 && left.it_interval.tv_nsec == 0);
    while (!fired) usleep(1000);
    printf("it rang %d time: a timer's %d, the timer made %d, the value %d\n", fired, code == SI_TIMER, which == id, value);
    syscall(SYS_timer_gettime, id, &left);
    printf("after it rang, unset %d\n", left.it_value.tv_sec == 0 && left.it_value.tv_nsec == 0);

    fired = 0;
    struct itimerspec again = { { 0, 5000000 }, { 0, 5000000 } };
    syscall(SYS_timer_settime, id, 0, &again, 0);
    while (fired < 5) usleep(1000);
    struct itimerspec stop = { { 0, 0 }, { 0, 0 } };
    r = syscall(SYS_timer_settime, id, 0, &stop, &old);
    long over = syscall(SYS_timer_getoverrun, id);
    int then = fired;
    usleep(30000);
    printf("every 5 ms: five and more %d; stopped %s, it had an interval of 5 ms %d; none after %d; timer_getoverrun says a count %d\n", then >= 5, err(r), old.it_interval.tv_nsec == 5000000, fired == then, over >= 0);

    /* At a moment of the clock, not after a while (TIMER_ABSTIME). */
    fired = 0;
    struct timespec now;
    clock_gettime(CLOCK_MONOTONIC, &now);
    struct itimerspec at = { { 0, 0 }, { now.tv_sec, now.tv_nsec + 10000000 } };
    if (at.it_value.tv_nsec >= 1000000000) { at.it_value.tv_sec++; at.it_value.tv_nsec -= 1000000000; }
    r = syscall(SYS_timer_settime, id, 1, &at, 0);
    while (!fired) usleep(1000);
    printf("at a moment: %s, rang %d\n", err(r), fired);

    /* One that tells a thread, not the process (SIGEV_THREAD_ID). */
    pthread_t t;
    pthread_create(&t, 0, waits, 0);
    while (!thread_tid) usleep(1000);
    memset(&ev, 0, sizeof ev);
    ev.notify = 4 /* SIGEV_THREAD_ID */; ev.signo = SIGUSR2; ev.value.sival_int = 99; ev.tid = thread_tid;
    int id2 = -1;
    r = syscall(SYS_timer_create, CLOCK_MONOTONIC, &ev, &id2);
    fired = 0; on_thread = 0;
    syscall(SYS_timer_settime, id2, 0, &once, 0);
    while (!fired) usleep(1000);
    printf("for one thread: %s, a second timer with another number %d, rang on that thread %d, the value %d\n", err(r), id2 != id, on_thread == thread_tid, value);
    release_thread = 1;
    pthread_join(t, 0);

    ev.notify = 4; ev.tid = 999999;
    int id3 = -1;
    r = syscall(SYS_timer_create, CLOCK_MONOTONIC, &ev, &id3);
    printf("for a thread that is not: %s", err(r));
    r = syscall(SYS_timer_create, 99, 0, &id3);
    printf("; on a clock that is not: %s", err(r));
    r = syscall(SYS_timer_create, CLOCK_REALTIME, 0, &id3);
    printf("; with nothing said of how to tell: %s", err(r));
    long d = syscall(SYS_timer_delete, id3);
    printf(", deleted %s\n", err(d));
    r = syscall(SYS_timer_delete, id);
    printf("timer_delete %s", err(r));
    r = syscall(SYS_timer_delete, id);
    printf(", again: %s", err(r));
    r = syscall(SYS_timer_gettime, id, &left);
    printf("; timer_gettime of it: %s", err(r));
    r = syscall(SYS_timer_settime, id2, 0, (void *)8, 0);
    printf("; timer_settime from nowhere: %s\n", err(r));
    syscall(SYS_timer_delete, id2);

    struct timespec ts = { 1000, 0 };
    r = syscall(SYS_clock_settime, CLOCK_REALTIME, &ts);
    printf("clock_settime: %s", err(r));
    r = syscall(SYS_clock_settime, CLOCK_MONOTONIC, &ts);
    printf("; of the clock that only goes on: %s\n", err(r));

    int ep = epoll_create1(0), p[2];
    pipe(p);
    struct epoll_event e = { EPOLLIN, { .u64 = 0x1122334455667788 } }, out[2];
    epoll_ctl(ep, EPOLL_CTL_ADD, p[0], &e);
    struct timespec brief = { 0, 2000000 };
    r = syscall(SYS_epoll_pwait2, ep, out, 2, &brief, 0, 8L);
    printf("epoll_pwait2 with nothing ready, 2 ms: %ld", r);
    write(p[1], "x", 1);
    memset(out, 0, sizeof out);
    r = syscall(SYS_epoll_pwait2, ep, out, 2, &brief, 0, 8L);
    printf("; with one ready: %ld, what was asked %x, its word %llx", r, out[0].events, (unsigned long long)out[0].data.u64);
    brief.tv_nsec = 2000000000;
    r = syscall(SYS_epoll_pwait2, ep, out, 2, &brief, 0, 8L);
    printf("; with a time that is none: %s\n", err(r));

    uint32_t a = 1, b = 2;
    struct waiter w[2] = { { 1, (uintptr_t)&a, 2 /* 32 bits */, 0 }, { 2, (uintptr_t)&b, 2, 0 } };
    clock_gettime(CLOCK_MONOTONIC, &now);
    struct timespec until = { now.tv_sec, now.tv_nsec + 5000000 };
    if (until.tv_nsec >= 1000000000) { until.tv_sec++; until.tv_nsec -= 1000000000; }
    r = syscall(449 /* futex_waitv */, w, 2, 0, &until, CLOCK_MONOTONIC);
    printf("futex_waitv on two words that are as said, until 5 ms on: %s", err(r));
    w[1].val = 7;
    r = syscall(449, w, 2, 0, &until, CLOCK_MONOTONIC);
    printf("; with one that is not as said: %s", err(r));
    r = syscall(449, w, 0, 0, 0, CLOCK_MONOTONIC);
    printf("; on none: %s\n", err(r));
    return 0;
}
