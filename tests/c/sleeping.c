// nanosleep and clock_nanosleep cut short by a signal (R189). With no handler to
// enter (stopped and let go on, by SIGSTOP or a tracer; a signal ignored), the
// kernel starts the sleep again until the time it was to end, the stop's time
// counted: a relative one by restart_syscall, one to an absolute time as it was.
// With a handler, EINTR, SA_RESTART or not, the time left written for a relative
// one. A tracer sees, at the stop, the A register -ERESTART_RESTARTBLOCK (-516) or
// -ERESTARTNOHAND (-514) and the call's number in orig_rax; going on to the next
// call's entry, restart_syscall (219) or the call again.
#define _GNU_SOURCE
#include <errno.h>
#include <signal.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/ptrace.h>
#include <sys/syscall.h>
#include <sys/user.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

static long ms_since(const struct timespec *t0) {
    struct timespec t;
    clock_gettime(CLOCK_MONOTONIC, &t);
    return (t.tv_sec - t0->tv_sec) * 1000 + (t.tv_nsec - t0->tv_nsec) / 1000000;
}

// How long, said coarsely: what the machines differ by does not show.
static const char *about(long ms, long expected) {
    if (ms < expected - 50)
        return "short";
    if (ms > expected + 250)
        return "long";
    return "on time";
}

static void on_signal(int sig) { (void)sig; }

// How long the sleep is to take as the kernel has it, set before each child.
static long expected;
// Whether only that the time left was written is said, not how much: stopped by
// a tracer, when the stop comes depends on how fast the tracer and the tracee go
// (R190: by r64m's interpreter, later than on the real machine).
static int written_only;

enum { NANO, REL, ABS, REAL };
static const char *names[] = {"nanosleep", "clock_nanosleep", "clock_nanosleep TIMER_ABSTIME", "clock_nanosleep CLOCK_REALTIME"};

// One sleep of 400 ms, by `how`, in this process: what it returned, how long it
// took, and the time it said was left, in hundreds of milliseconds.
static void sleep_once(int how) {
    struct timespec t0, req = {0, 400 * 1000000}, rem = {-1, 0};
    clock_gettime(CLOCK_MONOTONIC, &t0);
    long r;
    if (how == NANO) {
        r = syscall(SYS_nanosleep, &req, &rem);
    } else if (how == ABS) {
        struct timespec until = t0;
        until.tv_nsec += req.tv_nsec;
        if (until.tv_nsec >= 1000000000) {
            until.tv_sec++;
            until.tv_nsec -= 1000000000;
        }
        r = syscall(SYS_clock_nanosleep, CLOCK_MONOTONIC, TIMER_ABSTIME, &until, &rem);
    } else {
        r = syscall(SYS_clock_nanosleep, how == REAL ? CLOCK_REALTIME : CLOCK_MONOTONIC, 0, &req, &rem);
    }
    int e = r < 0 ? errno : 0;
    long ms = ms_since(&t0);
    printf("  %s: %ld (%s), %s", names[how], r, e ? strerror(e) : "-", about(ms, expected));
    if (rem.tv_sec == -1)
        printf(", nothing left written\n");
    else if (written_only)
        printf(", the time left written\n");
    else
        printf(", left %ld00 ms\n", (rem.tv_sec * 1000 + rem.tv_nsec / 1000000 + 50) / 100);
}

// A child that sleeps once by `how`; the parent sends `sig` 100 ms in, and if it
// stopped it, SIGCONT `stop` ms after.
static void untraced(int how, int sig, int stop, long ms) {
    expected = ms;
    pid_t pid = fork();
    if (pid == 0) {
        sleep_once(how);
        fflush(stdout);
        _exit(0);
    }
    usleep(100000);
    kill(pid, sig);
    if (sig == SIGSTOP) {
        usleep(stop * 1000);
        kill(pid, SIGCONT);
    }
    int status;
    waitpid(pid, &status, 0);
}

// The same, the child stopped by a tracer that seized it: what the tracer sees at
// the stop and at the next call's entry.
static void traced(int how, int stop) {
    expected = 400;
    written_only = 1;
    pid_t pid = fork();
    if (pid == 0) {
        sleep_once(how);
        fflush(stdout);
        _exit(0);
    }
    usleep(50000);
    long seized = ptrace(PTRACE_SEIZE, pid, 0, 0);
    usleep(50000);
    long interrupted = ptrace(PTRACE_INTERRUPT, pid, 0, 0);
    printf("  SEIZE %ld, INTERRUPT %ld\n", seized, interrupted);
    int status;
    waitpid(pid, &status, 0);
    struct user_regs_struct r;
    ptrace(PTRACE_GETREGS, pid, 0, &r);
    printf("  stopped (%#x): A %lld, orig_rax %lld\n", status >> 8, (long long)r.rax, (long long)r.orig_rax);
    fflush(stdout);
    usleep(stop * 1000);
    ptrace(PTRACE_SYSCALL, pid, 0, 0);
    waitpid(pid, &status, 0);
    ptrace(PTRACE_GETREGS, pid, 0, &r);
    printf("  at the entry of %lld\n", (long long)r.orig_rax);
    fflush(stdout);
    // Let go on, not detached: a detach wakes the sleep again, and the time left
    // is written once more (hal's).
    ptrace(PTRACE_CONT, pid, 0, 0);
    waitpid(pid, &status, 0);
    printf("  then %#x\n", status);
    written_only = 0;
}

int main(void) {
    setvbuf(stdout, 0, _IOLBF, 0);
    for (int how = NANO; how <= REAL; how++) {
        printf("%s\n", names[how]);
        printf(" stopped 100 ms by SIGSTOP:\n");
        untraced(how, SIGSTOP, 100, 400);
        printf(" stopped past its end by SIGSTOP:\n");
        untraced(how, SIGSTOP, 800, 900);
        printf(" SIGWINCH, its action the default (ignored):\n");
        untraced(how, SIGWINCH, 0, 400);
        printf(" stopped 100 ms by a tracer:\n");
        traced(how, 100);
    }
    struct sigaction sa;
    memset(&sa, 0, sizeof sa);
    sa.sa_handler = on_signal;
    sigaction(SIGUSR1, &sa, 0);
    sa.sa_flags = SA_RESTART;
    sigaction(SIGUSR2, &sa, 0);
    for (int how = NANO; how <= REAL; how++) {
        printf("%s\n", names[how]);
        printf(" SIGUSR1, handled:\n");
        untraced(how, SIGUSR1, 0, 100);
        printf(" SIGUSR2, handled, SA_RESTART:\n");
        untraced(how, SIGUSR2, 0, 100);
    }
    return 0;
}
