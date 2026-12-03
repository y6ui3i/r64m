/* Time, and the calls only x86-64 has (R167): the `time` call against
 * clock_gettime; gettimeofday, time and getcpu by the vsyscall page at
 * 0xffffffffff600000 (the vDSO is vdso.c's); each clock read and its resolution; a clock that is none;
 * nanosleep of a negative time; clock_nanosleep to an absolute time;
 * modify_ldt, iopl and ioperm. What differs between machines (the time itself,
 * a resolution's size where it is not fixed) is said only as a comparison. */
#define _GNU_SOURCE
#include <errno.h>
#include <setjmp.h>
#include <signal.h>
#include <stdint.h>
#include <stdio.h>
#include <string.h>
#include <sys/syscall.h>
#include <sys/time.h>
#include <time.h>
#include <unistd.h>

static sigjmp_buf back;
static volatile int caught;

static void on_segv(int sig, siginfo_t *info, void *context) {
    (void)info; (void)context;
    caught = sig;
    siglongjmp(back, 1);
}

static long raw(long n, long a, long b, long c) {
    long r = syscall(n, a, b, c);
    return r < 0 ? -errno : r;
}

static const char *named(long r) {
    static char text[32];
    if (r >= 0) { snprintf(text, sizeof text, "%ld", r); return text; }
    switch (-r) {
    case EPERM: return "EPERM";
    case EINVAL: return "EINVAL";
    case ENOSYS: return "ENOSYS";
    case EFAULT: return "EFAULT";
    }
    snprintf(text, sizeof text, "-%ld", -r);
    return text;
}

static void vsyscall(void) {
    struct sigaction sa = {0};
    sa.sa_sigaction = on_segv;
    sa.sa_flags = SA_SIGINFO | SA_NODEFER;
    sigaction(SIGSEGV, &sa, 0);

    typedef long (*gtod_t)(struct timeval *, void *);
    typedef long (*time_t_)(time_t *);
    typedef long (*getcpu_t)(unsigned *, unsigned *, void *);
    gtod_t gtod = (gtod_t)0xffffffffff600000UL;
    time_t_ vtime = (time_t_)0xffffffffff600400UL;
    getcpu_t vgetcpu = (getcpu_t)0xffffffffff600800UL;

    caught = 0;
    if (!sigsetjmp(back, 1)) {
        struct timeval tv = {0};
        struct timespec ts;
        clock_gettime(CLOCK_REALTIME, &ts);
        long r = gtod(&tv, 0);
        long d = (long)tv.tv_sec - (long)ts.tv_sec;
        printf("vsyscall gettimeofday: %ld, within a second of the clock %d\n", r, d >= 0 && d <= 1);
    } else {
        printf("vsyscall gettimeofday: signal %d\n", caught);
    }
    caught = 0;
    if (!sigsetjmp(back, 1)) {
        time_t t = 0;
        long r = vtime(&t);
        long now = time(0);
        printf("vsyscall time: the same as returned %d, within a second %d\n", r == (long)t, now - r >= 0 && now - r <= 1);
    } else {
        printf("vsyscall time: signal %d\n", caught);
    }
    caught = 0;
    if (!sigsetjmp(back, 1)) {
        unsigned cpu = 99999, node = 99999;
        long r = vgetcpu(&cpu, &node, 0);
        printf("vsyscall getcpu: %ld, a cpu set %d\n", r, cpu != 99999);
    } else {
        printf("vsyscall getcpu: signal %d\n", caught);
    }
    caught = 0;
    if (!sigsetjmp(back, 1)) {
        volatile unsigned char b = *(volatile unsigned char *)0xffffffffff600000UL;
        printf("vsyscall page read: %d\n", b != 0x5a);
    } else {
        printf("vsyscall page read: signal %d\n", caught);
    }
    signal(SIGSEGV, SIG_DFL);
}

int main(void) {
    setvbuf(stdout, 0, _IONBF, 0);

    struct timespec ts;
    clock_gettime(CLOCK_REALTIME, &ts);
    long t = raw(SYS_time, 0, 0, 0);
    time_t stored = 0;
    long t2 = raw(SYS_time, (long)&stored, 0, 0);
    printf("time: within a second of the clock %d, stored the same %d\n",
           t - ts.tv_sec >= 0 && t - ts.tv_sec <= 1, (long)stored == t2);
    printf("time to a bad address: %s\n", named(raw(SYS_time, 8, 0, 0)));
    struct timeval tv;
    long g = raw(SYS_gettimeofday, (long)&tv, 0, 0);
    printf("gettimeofday: %ld, within a second %d, microseconds below a million %d\n",
           g, tv.tv_sec - ts.tv_sec >= 0 && tv.tv_sec - ts.tv_sec <= 1, tv.tv_usec >= 0 && tv.tv_usec < 1000000);
    struct timezone tz = {99, 99};
    g = raw(SYS_gettimeofday, 0, (long)&tz, 0);
    printf("gettimeofday of the zone alone: %ld, zone %d %d\n", g, tz.tz_minuteswest, tz.tz_dsttime);

    vsyscall();

    struct { int id; const char *name; } clocks[] = {
        {CLOCK_REALTIME, "REALTIME"}, {CLOCK_MONOTONIC, "MONOTONIC"},
        {CLOCK_PROCESS_CPUTIME_ID, "PROCESS_CPUTIME_ID"}, {CLOCK_THREAD_CPUTIME_ID, "THREAD_CPUTIME_ID"},
        {CLOCK_MONOTONIC_RAW, "MONOTONIC_RAW"}, {CLOCK_REALTIME_COARSE, "REALTIME_COARSE"},
        {CLOCK_MONOTONIC_COARSE, "MONOTONIC_COARSE"}, {CLOCK_BOOTTIME, "BOOTTIME"},
        {CLOCK_TAI, "TAI"},
    };
    for (unsigned i = 0; i < sizeof clocks / sizeof *clocks; i++) {
        struct timespec a = {0, -1}, b = {0, -1}, res = {-1, -1};
        long r1 = raw(SYS_clock_gettime, clocks[i].id, (long)&a, 0);
        long r2 = raw(SYS_clock_gettime, clocks[i].id, (long)&b, 0);
        long r3 = raw(SYS_clock_getres, clocks[i].id, (long)&res, 0);
        int forward = b.tv_sec > a.tv_sec || (b.tv_sec == a.tv_sec && b.tv_nsec >= a.tv_nsec);
        int coarse = clocks[i].id == CLOCK_REALTIME_COARSE || clocks[i].id == CLOCK_MONOTONIC_COARSE;
        printf("%s: %ld %ld, not back %d, nanoseconds in range %d, resolution %ld: ", clocks[i].name, r1, r2,
               forward, a.tv_nsec >= 0 && a.tv_nsec < 1000000000, r3);
        if (coarse) printf("above a nanosecond %d, at most 10 ms %d\n", res.tv_sec == 0 && res.tv_nsec > 1, res.tv_sec == 0 && res.tv_nsec <= 10000000);
        else printf("%ld.%09ld\n", (long)res.tv_sec, res.tv_nsec);
    }
    struct timespec rt, tai;
    clock_gettime(CLOCK_REALTIME, &rt);
    clock_gettime(CLOCK_TAI, &tai);
    printf("TAI less REALTIME, seconds: from 0 to 37 %d\n", tai.tv_sec - rt.tv_sec >= 0 && tai.tv_sec - rt.tv_sec <= 37);
    struct timespec mono, boot;
    clock_gettime(CLOCK_MONOTONIC, &mono);
    clock_gettime(CLOCK_BOOTTIME, &boot);
    printf("BOOTTIME not below MONOTONIC: %d\n", boot.tv_sec >= mono.tv_sec);

    printf("clock 99: %s\n", named(raw(SYS_clock_gettime, 99, (long)&ts, 0)));
    printf("clock -1: %s\n", named(raw(SYS_clock_gettime, -1, (long)&ts, 0)) );
    printf("getres of clock 99: %s\n", named(raw(SYS_clock_getres, 99, (long)&ts, 0)));
    printf("getres to no place: %s\n", named(raw(SYS_clock_getres, CLOCK_MONOTONIC, 0, 0)));
    printf("clock_gettime to a bad address: %s\n", named(raw(SYS_clock_gettime, CLOCK_MONOTONIC, 8, 0)));
    printf("clock_settime of REALTIME: %s\n", named(raw(SYS_clock_settime, CLOCK_REALTIME, (long)&rt, 0)));
    printf("clock_settime of MONOTONIC: %s\n", named(raw(SYS_clock_settime, CLOCK_MONOTONIC, (long)&mono, 0)));

    struct timespec neg = {-1, 0}, badns = {0, 1000000000};
    printf("nanosleep of -1 s: %s\n", named(raw(SYS_nanosleep, (long)&neg, 0, 0)));
    printf("nanosleep of a billion ns: %s\n", named(raw(SYS_nanosleep, (long)&badns, 0, 0)));
    struct timespec zero = {0, 0};
    printf("nanosleep of nothing: %s\n", named(raw(SYS_nanosleep, (long)&zero, 0, 0)));
    printf("clock_nanosleep of clock 99: %d\n", clock_nanosleep(99, 0, &zero, 0));
    printf("clock_nanosleep of THREAD_CPUTIME_ID: %d\n", clock_nanosleep(CLOCK_THREAD_CPUTIME_ID, 0, &zero, 0));
    struct timespec start, until, end;
    clock_gettime(CLOCK_MONOTONIC, &start);
    until = start;
    until.tv_nsec += 50000000;
    if (until.tv_nsec >= 1000000000) { until.tv_sec++; until.tv_nsec -= 1000000000; }
    int r = clock_nanosleep(CLOCK_MONOTONIC, TIMER_ABSTIME, &until, 0);
    clock_gettime(CLOCK_MONOTONIC, &end);
    long waited = (end.tv_sec - start.tv_sec) * 1000000000L + end.tv_nsec - start.tv_nsec;
    printf("clock_nanosleep to 50 ms on: %d, not woken early %d, within a second %d\n", r, waited >= 50000000, waited < 1000000000);
    clock_gettime(CLOCK_MONOTONIC, &start);
    r = clock_nanosleep(CLOCK_MONOTONIC, TIMER_ABSTIME, &zero, 0);
    clock_gettime(CLOCK_MONOTONIC, &end);
    waited = (end.tv_sec - start.tv_sec) * 1000000000L + end.tv_nsec - start.tv_nsec;
    printf("clock_nanosleep to a time past: %d, at once %d\n", r, waited < 100000000);
    clock_gettime(CLOCK_REALTIME, &until);
    until.tv_nsec += 20000000;
    if (until.tv_nsec >= 1000000000) { until.tv_sec++; until.tv_nsec -= 1000000000; }
    r = clock_nanosleep(CLOCK_REALTIME, TIMER_ABSTIME, &until, 0);
    clock_gettime(CLOCK_REALTIME, &end);
    printf("clock_nanosleep to a REALTIME time: %d, not woken early %d\n", r,
           end.tv_sec > until.tv_sec || (end.tv_sec == until.tv_sec && end.tv_nsec >= until.tv_nsec));

    unsigned char ldt[64];
    memset(ldt, 0x5a, sizeof ldt);
    long m = raw(SYS_modify_ldt, 0, (long)ldt, sizeof ldt);
    printf("modify_ldt read: %s\n", named(m));
    memset(ldt, 0x5a, sizeof ldt);
    m = raw(SYS_modify_ldt, 2, (long)ldt, sizeof ldt);
    int zeros = 0;
    for (unsigned i = 0; i < sizeof ldt; i++) zeros += ldt[i] == 0;
    printf("modify_ldt read of the default: %s, zeros %d\n", named(m), zeros);
    static unsigned char big[4096];
    printf("modify_ldt read of the default, 4096 asked: %s\n", named(raw(SYS_modify_ldt, 2, (long)big, sizeof big)));
    printf("modify_ldt read of the default to a bad address: %s\n", named(raw(SYS_modify_ldt, 2, 8, 16)));
    printf("modify_ldt of function 7: %s\n", named(raw(SYS_modify_ldt, 7, (long)ldt, sizeof ldt)));
    printf("iopl(3): %s\n", named(raw(SYS_iopl, 3, 0, 0)));
    printf("iopl(4): %s\n", named(raw(SYS_iopl, 4, 0, 0)));
    printf("ioperm of port 0x80: %s\n", named(raw(SYS_ioperm, 0x80, 1, 1)));
    printf("ioperm beyond the ports: %s\n", named(raw(SYS_ioperm, 0x10000, 1, 1)));
    unsigned cpu = 99999, node = 99999;
    long gc = raw(SYS_getcpu, (long)&cpu, (long)&node, 0);
    printf("getcpu: %ld, a cpu below 4096 %d, node %u\n", gc, cpu < 4096, node);
    return 0;
}
