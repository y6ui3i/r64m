// A tracer that takes a process that did not ask (R187): PTRACE_ATTACH, which
// stops it with SIGSTOP; PTRACE_SEIZE, which does not stop it, and
// PTRACE_INTERRUPT, which does; what is refused. The child waits in a read, which
// it goes on with when it is let go.
#define _GNU_SOURCE
#include <errno.h>
#include <signal.h>
#include <stdio.h>
#include <string.h>
#include <sys/ptrace.h>
#include <sys/user.h>
#include <sys/wait.h>
#include <unistd.h>

#ifndef PTRACE_EVENT_STOP
#define PTRACE_EVENT_STOP 128
#endif

static volatile long counted;

static const char *said(int status) {
    static char text[64];
    if (WIFEXITED(status))
        snprintf(text, sizeof text, "ended with %d", WEXITSTATUS(status));
    else if (WIFSIGNALED(status))
        snprintf(text, sizeof text, "killed by %d", WTERMSIG(status));
    else if (WIFSTOPPED(status) && status >> 16)
        snprintf(text, sizeof text, "stopped by %d, event %d", WSTOPSIG(status), status >> 16);
    else if (WIFSTOPPED(status))
        snprintf(text, sizeof text, "stopped by %d", WSTOPSIG(status));
    else
        snprintf(text, sizeof text, "%#x", status);
    return text;
}

static int wait_for(pid_t pid) {
    int status = 0;
    if (waitpid(pid, &status, __WALL) != pid)
        printf("waitpid: errno %d\n", errno);
    return status;
}

// A child that counts, says it is ready, and reads what it is sent.
static pid_t reader(int fds[2]) {
    int ready[2];
    pipe(fds);
    pipe(ready);
    fflush(stdout);
    pid_t pid = fork();
    if (pid == 0) {
        for (int i = 0; i < 1000; i++)
            counted++;
        write(ready[1], "r", 1);
        char buf[8];
        ssize_t n = read(fds[0], buf, sizeof buf);
        printf("the child read %zd bytes\n", n);
        fflush(stdout);
        _exit((int)n);
    }
    char r;
    read(ready[0], &r, 1);
    close(ready[0]);
    close(ready[1]);
    usleep(100000);
    return pid;
}

static void attach(void) {
    int fds[2];
    pid_t pid = reader(fds);
    errno = 0;
    long a = ptrace(PTRACE_ATTACH, pid, 0, 0);
    printf("ATTACH: %ld\n", a);
    printf("it stops: %s\n", said(wait_for(pid)));
    errno = 0;
    long again = ptrace(PTRACE_ATTACH, pid, 0, 0);
    int again_errno = errno;
    printf("ATTACH again: %ld (errno %d)\n", again, again_errno);
    long word = ptrace(PTRACE_PEEKDATA, pid, (void *)&counted, 0);
    struct user_regs_struct regs;
    long r = ptrace(PTRACE_GETREGS, pid, 0, &regs);
    printf("what it counted: %ld; its registers: %ld, in the call %llu\n", word, r, (unsigned long long)regs.orig_rax);
    printf("DETACH: %ld\n", ptrace(PTRACE_DETACH, pid, 0, 0));
    errno = 0;
    long after = ptrace(PTRACE_PEEKDATA, pid, (void *)&counted, 0);
    int after_errno = errno;
    printf("read after: %ld (errno %d)\n", after, after_errno);
    write(fds[1], "abc", 3);
    printf("it went on: %s\n", said(wait_for(pid)));
    close(fds[0]);
    close(fds[1]);
}

static void seize(void) {
    int fds[2];
    pid_t pid = reader(fds);
    printf("SEIZE: %ld\n", ptrace(PTRACE_SEIZE, pid, 0, (void *)(long)PTRACE_O_TRACESYSGOOD));
    usleep(100000);
    int status = 0;
    pid_t got = waitpid(pid, &status, __WALL | WNOHANG);
    printf("not stopped: %d\n", got == 0);
    printf("INTERRUPT: %ld\n", ptrace(PTRACE_INTERRUPT, pid, 0, 0));
    printf("it stops: %s\n", said(wait_for(pid)));
    ptrace(PTRACE_SYSCALL, pid, 0, 0);
    status = wait_for(pid);
    struct user_regs_struct regs;
    ptrace(PTRACE_GETREGS, pid, 0, &regs);
    printf("then: %s, the call %llu, A %s\n", said(status), (unsigned long long)regs.orig_rax, (long long)regs.rax == -ENOSYS ? "-ENOSYS" : "another");
    ptrace(PTRACE_CONT, pid, 0, 0);
    usleep(100000);
    write(fds[1], "xy", 2);
    printf("it went on: %s\n", said(wait_for(pid)));
    close(fds[0]);
    close(fds[1]);
}

static void refused(void) {
    errno = 0;
    long self = ptrace(PTRACE_ATTACH, getpid(), 0, 0);
    int self_errno = errno;
    errno = 0;
    long none = ptrace(PTRACE_ATTACH, 999999, 0, 0);
    int none_errno = errno;
    errno = 0;
    long bad = ptrace(PTRACE_SEIZE, getpid(), 0, (void *)(1L << 30));
    int bad_errno = errno;
    printf("refused: itself %ld (errno %d), no such %ld (errno %d), options of no meaning %ld (errno %d)\n", self, self_errno, none, none_errno, bad, bad_errno);
}

int main(void) {
    setvbuf(stdout, 0, _IOLBF, 0);
    attach();
    seize();
    refused();
    return 0;
}
