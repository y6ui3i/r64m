/* How signals are delivered (R154): who sent one and how (si_code, si_pid,
 * si_value); SIGCHLD of a child that ends, stops and goes on; SA_RESTART,
 * SA_RESETHAND, SA_NODEFER and the mask while a handler runs; a signal kept
 * pending, waited for (sigwaitinfo, sigtimedwait), read from a signalfd, or let
 * in by sigsuspend; real-time signals queued and ordinary ones not; the order
 * of those pending; SIGPIPE; what exec keeps of signals; abort. */
#define _GNU_SOURCE
#include <errno.h>
#include <pthread.h>
#include <signal.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/signalfd.h>
#include <sys/syscall.h>
#include <sys/time.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

static volatile int got, code, value, depth, deepest, entries, order[16], ordered;
static volatile pid_t from;

static void caught(int s, siginfo_t *i, void *u) {
    code = i->si_code;
    from = i->si_pid;
    value = i->si_value.sival_int;
    got = s;
}

static void on(int s, void (*h)(int, siginfo_t *, void *), int flags, sigset_t *mask) {
    struct sigaction sa = { .sa_sigaction = h, .sa_flags = SA_SIGINFO | flags };
    if (mask) sa.sa_mask = *mask;
    sigaction(s, &sa, 0);
}

/* Raises its own signal from within, until it has been entered three times:
 * nested, or one after another as each is let in when the last returns. */
static void nested(int s, siginfo_t *i, void *u) {
    depth++;
    entries++;
    if (depth > deepest) deepest = depth;
    if (entries < 3) raise(s);
    depth--;
}

static void noted(int s, siginfo_t *i, void *u) {
    if (ordered < 16) order[ordered++] = s;
}

static int blocked_in_handler;
static void looks(int s, siginfo_t *i, void *u) {
    sigset_t now;
    sigprocmask(SIG_BLOCK, 0, &now);
    blocked_in_handler = sigismember(&now, SIGUSR2) * 2 + sigismember(&now, s);
}

static void quiet(int s, siginfo_t *i, void *u) {}

static void *in_thread(void *a) {
    syscall(SYS_tgkill, getpid(), syscall(SYS_gettid), SIGUSR1);
    return 0;
}

/* After exec, this program again: what the kernel says of its signals. */
static int status_lines(void) {
    FILE *f = fopen("/proc/self/status", "r");
    char line[256];
    while (fgets(line, sizeof line, f))
        if (!strncmp(line, "SigBlk:", 7) || !strncmp(line, "SigIgn:", 7) || !strncmp(line, "SigCgt:", 7))
            /* Of the three signals this program set: what it was started with by
             * whoever ran it is not its own. */
            printf("  after exec, %.6s HUP %d USR1 %d USR2 %d\n", line, (int)(strtoull(line + 8, 0, 16) & 1), (int)(strtoull(line + 8, 0, 16) >> 9 & 1),
                   (int)(strtoull(line + 8, 0, 16) >> 11 & 1));
    struct sigaction now;
    sigaction(SIGHUP, 0, &now);
    printf("  after exec, SIGHUP's handler is the default %d\n", now.sa_handler == SIG_DFL);
    return 0;
}

int main(int argc, char **argv) {
    setvbuf(stdout, 0, _IONBF, 0);
    if (argc > 1) return status_lines();
    pid_t me = getpid();
    on(SIGUSR1, caught, 0, 0);

    /* Who and how. */
    kill(me, SIGUSR1);
    printf("kill: signal %d, SI_USER %d, from this process %d\n", got, code == SI_USER, from == me);
    union sigval v = { .sival_int = 42 };
    sigqueue(me, SIGUSR1, v);
    printf("sigqueue: SI_QUEUE %d, the value %d\n", code == SI_QUEUE, value);
    pthread_t t;
    pthread_create(&t, 0, in_thread, 0);
    pthread_join(t, 0);
    printf("tgkill: SI_TKILL %d\n", code == SI_TKILL);
    raise(SIGUSR1);
    printf("raise: SI_TKILL %d\n", code == SI_TKILL);

    /* SIGCHLD. */
    on(SIGCHLD, caught, 0, 0);
    got = 0;
    pid_t child = fork();
    if (child == 0) _exit(3);
    while (!got) usleep(1000);
    printf("a child ends: CLD_EXITED %d, from the child %d\n", code == CLD_EXITED, from == child);
    waitpid(child, 0, 0);
    child = fork();
    if (child == 0) {
        for (;;) pause();
    }
    got = 0;
    kill(child, SIGSTOP);
    while (!got) usleep(1000);
    printf("stopped: CLD_STOPPED %d\n", code == CLD_STOPPED);
    got = 0;
    kill(child, SIGCONT);
    while (!got) usleep(1000);
    printf("going on: CLD_CONTINUED %d\n", code == CLD_CONTINUED);
    got = 0;
    kill(child, SIGKILL);
    while (!got) usleep(1000);
    printf("killed: CLD_KILLED %d\n", code == CLD_KILLED);
    waitpid(child, 0, 0);
    on(SIGCHLD, caught, SA_NOCLDSTOP, 0);
    child = fork();
    if (child == 0) {
        for (;;) pause();
    }
    usleep(50000);
    got = 0;
    kill(child, SIGSTOP);
    usleep(100000);
    printf("stopped, SA_NOCLDSTOP: told %d\n", got != 0);
    kill(child, SIGKILL);
    waitpid(child, 0, 0);
    signal(SIGCHLD, SIG_DFL);

    /* SA_RESTART. */
    int p[2];
    pipe(p);
    on(SIGALRM, quiet, SA_RESTART, 0);
    struct itimerval tick = { .it_value = { 0, 50000 } };
    if ((child = fork()) == 0) {
        usleep(200000);
        write(p[1], "x", 1);
        _exit(0);
    }
    setitimer(ITIMER_REAL, &tick, 0);
    char c;
    long r = read(p[0], &c, 1);
    printf("read with SA_RESTART: %ld\n", r);
    waitpid(child, 0, 0);
    on(SIGALRM, quiet, 0, 0);
    setitimer(ITIMER_REAL, &tick, 0);
    r = read(p[0], &c, 1);
    printf("read without: %ld, EINTR %d\n", r, errno == EINTR);

    /* SA_RESETHAND, SA_NODEFER, the mask. */
    on(SIGUSR2, caught, SA_RESETHAND, 0);
    raise(SIGUSR2);
    struct sigaction now;
    sigaction(SIGUSR2, 0, &now);
    printf("SA_RESETHAND: caught %d, then the default %d\n", got == SIGUSR2, now.sa_handler == SIG_DFL);
    on(SIGUSR1, nested, SA_NODEFER, 0);
    depth = deepest = entries = 0;
    raise(SIGUSR1);
    printf("SA_NODEFER: entered %d times, nested %d deep\n", entries, deepest);
    on(SIGUSR1, nested, 0, 0);
    depth = deepest = entries = 0;
    raise(SIGUSR1);
    printf("without: entered %d times, %d deep\n", entries, deepest);
    sigset_t two;
    sigemptyset(&two);
    sigaddset(&two, SIGUSR2);
    on(SIGUSR1, looks, 0, &two);
    raise(SIGUSR1);
    printf("in the handler, blocked: the handler's own %d, sa_mask's %d\n", blocked_in_handler & 1, blocked_in_handler >> 1);

    /* Pending, waited for. */
    sigset_t one, pending;
    sigemptyset(&one);
    sigaddset(&one, SIGUSR1);
    sigprocmask(SIG_BLOCK, &one, 0);
    kill(me, SIGUSR1);
    kill(me, SIGUSR1);
    sigpending(&pending);
    printf("blocked and sent twice: pending %d\n", sigismember(&pending, SIGUSR1));
    siginfo_t info;
    int s = sigwaitinfo(&one, &info);
    printf("sigwaitinfo: %d, SI_USER %d\n", s, info.si_code == SI_USER);
    struct timespec brief = { 0, 20000000 };
    s = sigtimedwait(&one, &info, &brief);
    printf("again, for 20 ms: %d, EAGAIN %d (the two were one)\n", s, errno == EAGAIN);
    int fd = signalfd(-1, &one, 0);
    sigqueue(me, SIGUSR1, v);
    struct signalfd_siginfo si;
    r = read(fd, &si, sizeof si);
    printf("signalfd: %ld bytes, signal %u, SI_QUEUE %d, the value %d\n", r, si.ssi_signo, si.ssi_code == SI_QUEUE, si.ssi_int);
    close(fd);
    on(SIGUSR1, caught, 0, 0);
    got = 0;
    kill(me, SIGUSR1);
    sigset_t open;
    sigprocmask(SIG_BLOCK, 0, &open);
    sigdelset(&open, SIGUSR1);
    sigsuspend(&open);
    printf("sigsuspend: caught %d, blocked after %d\n", got == SIGUSR1, ({ sigset_t b; sigprocmask(SIG_BLOCK, 0, &b); sigismember(&b, SIGUSR1); }));

    /* Queued, and in order. */
    sigset_t all;
    sigemptyset(&all);
    sigaddset(&all, SIGRTMIN);
    sigaddset(&all, SIGRTMIN + 1);
    sigaddset(&all, SIGUSR1);
    sigaddset(&all, SIGUSR2);
    sigaddset(&all, SIGHUP);
    sigprocmask(SIG_BLOCK, &all, 0);
    on(SIGRTMIN, noted, 0, 0);
    on(SIGRTMIN + 1, noted, 0, 0);
    on(SIGUSR1, noted, 0, 0);
    on(SIGUSR2, noted, 0, 0);
    on(SIGHUP, noted, 0, 0);
    ordered = 0;
    for (int i = 0; i < 3; i++) sigqueue(me, SIGRTMIN + 1, v);
    for (int i = 0; i < 3; i++) sigqueue(me, SIGRTMIN, v);
    for (int i = 0; i < 3; i++) kill(me, SIGUSR2);
    kill(me, SIGUSR1);
    kill(me, SIGHUP);
    sigprocmask(SIG_UNBLOCK, &all, 0);
    printf("let in:");
    for (int i = 0; i < ordered; i++) printf(" %s", order[i] == SIGHUP ? "HUP" : order[i] == SIGUSR1 ? "USR1" : order[i] == SIGUSR2 ? "USR2" : order[i] == SIGRTMIN ? "RT0" : "RT1");
    printf("\n");

    /* SIGPIPE. */
    int q[2];
    pipe(q);
    close(q[0]);
    on(SIGPIPE, caught, 0, 0);
    got = 0;
    r = write(q[1], "x", 1);
    printf("a pipe with no reader: %ld, EPIPE %d, SIGPIPE %d\n", r, errno == EPIPE, got == SIGPIPE);

    /* What exec keeps: ignored stays ignored, caught is the default, the mask
     * stays. */
    signal(SIGUSR2, SIG_IGN);
    on(SIGHUP, caught, 0, 0);
    sigprocmask(SIG_BLOCK, &one, 0);
    if ((child = fork()) == 0) {
        execl(argv[0], argv[0], "status", (char *)0);
        _exit(127);
    }
    waitpid(child, 0, 0);
    sigprocmask(SIG_UNBLOCK, &one, 0);
    signal(SIGUSR2, SIG_DFL);

    /* abort, with a handler that returns. */
    if ((child = fork()) == 0) {
        on(SIGABRT, quiet, 0, 0);
        abort();
    }
    int status;
    waitpid(child, &status, 0);
    printf("abort with a handler that returns: killed by %d\n", WIFSIGNALED(status) ? WTERMSIG(status) : -1);
    return 0;
}
