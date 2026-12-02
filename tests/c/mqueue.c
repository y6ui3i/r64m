/* POSIX message queues, each call as a system call: mq_open (made, made again
 * where it is, opened where it is not), mq_getsetattr, messages sent with
 * priorities and received highest first, a queue that is full and one that is
 * empty (not waiting, and waiting for a while), a message too long for the queue
 * and room too small for a message, mq_notify by a signal when a message comes to
 * an empty queue, a child's message waited for, mq_unlink. */
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <signal.h>
#include <stdio.h>
#include <string.h>
#include <sys/stat.h>
#include <sys/syscall.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

static const char *err(long r) {
    if (r >= 0) return "ok";
    switch (errno) {
    case EEXIST: return "EEXIST"; case ENOENT: return "ENOENT"; case EAGAIN: return "EAGAIN"; case EMSGSIZE: return "EMSGSIZE";
    case ETIMEDOUT: return "ETIMEDOUT"; case EINVAL: return "EINVAL"; case EBADF: return "EBADF"; case EBUSY: return "EBUSY";
    case EACCES: return "EACCES"; default: return "another error";
    }
}

struct attr { long flags, maxmsg, msgsize, curmsgs, reserved[4]; };
struct kernel_sigevent { union sigval value; int signo; int notify; int tid; char pad[44]; };

static volatile int told, told_value;
static void notified(int signal, siginfo_t *info, void *context) { told++; told_value = info->si_value.sival_int; }

int main(void) {
    setvbuf(stdout, 0, _IONBF, 0);
    const char *name = "r64m-queue";
    syscall(SYS_mq_unlink, name);
    struct attr want = { 0, 3, 16, 0, {0} }, is;
    long q = syscall(SYS_mq_open, name, O_CREAT | O_EXCL | O_RDWR | O_NONBLOCK, 0600, &want);
    printf("mq_open %s", err(q));
    long r = syscall(SYS_mq_open, name, O_CREAT | O_EXCL | O_RDWR, 0600, &want);
    printf("; to make what is there: %s", err(r));
    r = syscall(SYS_mq_open, "r64m-no-queue", O_RDWR, 0, 0);
    printf("; what is not there: %s", err(r));
    want.maxmsg = 0;
    r = syscall(SYS_mq_open, "r64m-queue-2", O_CREAT | O_RDWR, 0600, &want);
    printf("; with room for no message: %s\n", err(r));
    want.maxmsg = 3;

    memset(&is, 0xff, sizeof is);
    r = syscall(SYS_mq_getsetattr, (int)q, 0, &is);
    printf("mq_getsetattr %s: flags %lx, at most %ld messages of %ld bytes, %ld there\n", err(r), is.flags, is.maxmsg, is.msgsize, is.curmsgs);

    r = syscall(SYS_mq_timedsend, (int)q, "low", 4L, 1, 0);
    printf("sent %s", err(r));
    r = syscall(SYS_mq_timedsend, (int)q, "high", 5L, 30, 0);
    printf(", %s", err(r));
    r = syscall(SYS_mq_timedsend, (int)q, "middle", 7L, 9, 0);
    printf(", %s", err(r));
    r = syscall(SYS_mq_timedsend, (int)q, "one more", 9L, 9, 0);
    printf("; to a full queue: %s", err(r));
    r = syscall(SYS_mq_timedsend, (int)q, "0123456789abcdefg", 17L, 9, 0);
    printf("; a message too long: %s", err(r));
    r = syscall(SYS_mq_timedsend, (int)q, "x", 1L, 40000, 0);
    printf("; with a priority too high: %s\n", err(r));
    syscall(SYS_mq_getsetattr, (int)q, 0, &is);
    printf("%ld there\n", is.curmsgs);

    char buf[32];
    unsigned prio = 0;
    r = syscall(SYS_mq_timedreceive, (int)q, buf, 8L, &prio, 0);
    printf("into too little room: %s\n", err(r));
    for (int i = 0; i < 3; i++) {
        memset(buf, 0, sizeof buf);
        r = syscall(SYS_mq_timedreceive, (int)q, buf, sizeof buf, &prio, 0);
        printf("received %ld bytes \"%s\" of priority %u\n", r, buf, prio);
    }
    r = syscall(SYS_mq_timedreceive, (int)q, buf, sizeof buf, &prio, 0);
    printf("from an empty queue: %s", err(r));

    /* Waiting now: O_NONBLOCK taken off, and a time that passes. */
    struct attr blocking = { 0, 0, 0, 0, {0} }, was;
    r = syscall(SYS_mq_getsetattr, (int)q, &blocking, &was);
    printf("; to wait: %s, it was %lx", err(r), was.flags);
    struct timespec until;
    clock_gettime(CLOCK_REALTIME, &until);
    until.tv_nsec += 20000000;
    if (until.tv_nsec >= 1000000000) { until.tv_sec++; until.tv_nsec -= 1000000000; }
    r = syscall(SYS_mq_timedreceive, (int)q, buf, sizeof buf, &prio, &until);
    printf("; waited 20 ms: %s\n", err(r));

    struct sigaction sa;
    memset(&sa, 0, sizeof sa);
    sa.sa_sigaction = notified;
    sa.sa_flags = SA_SIGINFO;
    sigaction(SIGUSR1, &sa, 0);
    struct kernel_sigevent ev;
    memset(&ev, 0, sizeof ev);
    ev.notify = 0; ev.signo = SIGUSR1; ev.value.sival_int = 55;
    r = syscall(SYS_mq_notify, (int)q, &ev);
    printf("mq_notify %s", err(r));
    r = syscall(SYS_mq_notify, (int)q, &ev);
    printf(", again while one is asked: %s", err(r));
    pid_t child = fork();
    if (child == 0) {
        usleep(20000);
        long mine = syscall(SYS_mq_open, name, O_WRONLY, 0, 0);
        _exit(syscall(SYS_mq_timedsend, (int)mine, "from the child", 15L, 2, 0) ? 1 : 0);
    }
    int st;
    waitpid(child, &st, 0);
    while (!told) usleep(1000);
    memset(buf, 0, sizeof buf);
    r = syscall(SYS_mq_timedreceive, (int)q, buf, sizeof buf, &prio, 0);
    printf("; told %d time with the value %d; then received \"%s\"", told, told_value, buf);
    r = syscall(SYS_mq_notify, (int)q, 0);
    printf("; taking back what is no longer asked: %s\n", err(r));

    r = syscall(SYS_mq_unlink, name);
    printf("mq_unlink %s", err(r));
    r = syscall(SYS_mq_unlink, name);
    printf(", again: %s", err(r));
    r = syscall(SYS_mq_timedsend, (int)q, "still", 6L, 1, 0);
    printf("; the descriptor still sends: %s", err(r));
    close(q);
    r = syscall(SYS_mq_getsetattr, (int)q, 0, &is);
    printf("; closed: %s\n", err(r));
    return 0;
}
