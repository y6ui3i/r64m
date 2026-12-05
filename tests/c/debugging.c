// What a debugger and strace ask of the kernel (R186), one by one: a child of
// vfork that asks to be traced; a call cut short by the tracer's SIGSTOP, started
// again; the events of clone, fork, exec and exit; a watchpoint by the debug
// registers; the tracee's /proc/PID/mem, auxv and exe; a signal whose action is
// the default one, seen by the tracer first.
#define _GNU_SOURCE
#include <elf.h>
#include <errno.h>
#include <fcntl.h>
#include <pthread.h>
#include <signal.h>
#include <stddef.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/auxv.h>
#include <sys/ptrace.h>
#include <sys/syscall.h>
#include <sys/user.h>
#include <sys/wait.h>
#include <unistd.h>

#ifndef PTRACE_EVENT_STOP
#define PTRACE_EVENT_STOP 128
#endif

static volatile int watched;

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
        printf("waitpid: %s\n", strerror(errno));
    return status;
}

// A child that asks to be traced and stops: the tracer has it stopped.
static pid_t traced_child(void (*body)(void)) {
    pid_t pid = fork();
    if (pid == 0) {
        ptrace(PTRACE_TRACEME, 0, 0, 0);
        raise(SIGSTOP);
        body();
        _exit(0);
    }
    int status = wait_for(pid);
    if (!WIFSTOPPED(status) || WSTOPSIG(status) != SIGSTOP)
        printf("the child did not stop: %s\n", said(status));
    return pid;
}

static void vforked(void) {
    pid_t pid = vfork();
    if (pid == 0) {
        ptrace(PTRACE_TRACEME, 0, 0, 0);
        execl("/bin/true", "true", (char *)0);
        _exit(127);
    }
    int status = wait_for(pid);
    printf("a child of vfork asked to be traced and started a program: %s\n", said(status));
    ptrace(PTRACE_CONT, pid, 0, 0);
    printf("and went on: %s\n", said(wait_for(pid)));
}

static int pipe_fds[2];

static void reads(void) {
    char buf[8];
    ssize_t n = read(pipe_fds[0], buf, sizeof buf);
    printf("the child read %zd bytes (%s)\n", n, n < 0 ? strerror(errno) : "no error");
    fflush(stdout);
    _exit(n == 3 ? 0 : 1);
}

static void cut_short(void) {
    pipe(pipe_fds);
    fflush(stdout);
    pid_t pid = traced_child(reads);
    ptrace(PTRACE_CONT, pid, 0, 0);
    usleep(200000);
    kill(pid, SIGSTOP);
    printf("stopped where it reads: %s\n", said(wait_for(pid)));
    ptrace(PTRACE_CONT, pid, 0, 0);
    usleep(100000);
    write(pipe_fds[1], "abc", 3);
    printf("and went on: %s\n", said(wait_for(pid)));
    close(pipe_fds[0]);
    close(pipe_fds[1]);
}

static void *thread_body(void *a) {
    return a;
}

static void threads_and_ends(void) {
    pthread_t t;
    pthread_create(&t, 0, thread_body, 0);
    pthread_join(t, 0);
    exit(7);
}

static void events_of_clone_and_exit(void) {
    fflush(stdout);
    pid_t pid = traced_child(threads_and_ends);
    ptrace(PTRACE_SETOPTIONS, pid, 0, PTRACE_O_TRACECLONE | PTRACE_O_TRACEEXIT);
    ptrace(PTRACE_CONT, pid, 0, 0);
    int status = wait_for(pid);
    unsigned long message = 0;
    ptrace(PTRACE_GETEVENTMSG, pid, 0, &message);
    printf("clone: %s, a new thread %s\n", said(status), message != 0 && message != (unsigned long)pid ? "named" : "not named");
    int first = wait_for((pid_t)message);
    printf("the new thread first: %s\n", said(first));
    pid_t thread = (pid_t)message;
    ptrace(PTRACE_CONT, thread, 0, 0);
    ptrace(PTRACE_CONT, pid, 0, 0);
    // The thread ends first: the process waits for it.
    status = wait_for(thread);
    ptrace(PTRACE_GETEVENTMSG, thread, 0, &message);
    printf("the thread's exit event: %s, the status to be %#lx\n", said(status), message);
    ptrace(PTRACE_CONT, thread, 0, 0);
    printf("the thread: %s\n", said(wait_for(thread)));
    status = wait_for(pid);
    ptrace(PTRACE_GETEVENTMSG, pid, 0, &message);
    printf("the process's exit event: %s, the status to be %#lx\n", said(status), message);
    ptrace(PTRACE_CONT, pid, 0, 0);
    printf("the process: %s\n", said(wait_for(pid)));
}

static void forks(void) {
    pid_t pid = fork();
    if (pid == 0)
        _exit(4);
    int status;
    waitpid(pid, &status, 0);
    _exit(WEXITSTATUS(status));
}

static void events_of_fork(void) {
    fflush(stdout);
    pid_t pid = traced_child(forks);
    ptrace(PTRACE_SETOPTIONS, pid, 0, PTRACE_O_TRACEFORK);
    ptrace(PTRACE_CONT, pid, 0, 0);
    int status = wait_for(pid);
    unsigned long message = 0;
    ptrace(PTRACE_GETEVENTMSG, pid, 0, &message);
    printf("fork: %s\n", said(status));
    printf("the new process first: %s\n", said(wait_for((pid_t)message)));
    ptrace(PTRACE_CONT, (pid_t)message, 0, 0);
    printf("and then: %s\n", said(wait_for((pid_t)message)));
    ptrace(PTRACE_CONT, pid, 0, 0);
    // Its SIGCHLD, a signal it is stopped for, then its end.
    status = wait_for(pid);
    printf("the parent: %s\n", said(status));
    ptrace(PTRACE_CONT, pid, 0, 0);
    printf("and then: %s\n", said(wait_for(pid)));
}

static void writes_watched(void) {
    watched = 5;
    watched = 6;
}

static void watchpoint(void) {
    fflush(stdout);
    pid_t pid = traced_child(writes_watched);
    long dr = offsetof(struct user, u_debugreg);
    long a = ptrace(PTRACE_POKEUSER, pid, dr, (void *)&watched);
    // DR0 enabled locally, for writes (01) of four bytes (11).
    long b = ptrace(PTRACE_POKEUSER, pid, dr + 7 * 8, (void *)(1L | 1L << 16 | 3L << 18));
    printf("the debug registers written: %ld %ld\n", a, b);
    ptrace(PTRACE_CONT, pid, 0, 0);
    int status = wait_for(pid);
    siginfo_t si;
    ptrace(PTRACE_GETSIGINFO, pid, 0, &si);
    long dr6 = ptrace(PTRACE_PEEKUSER, pid, dr + 6 * 8, 0);
    long value = ptrace(PTRACE_PEEKDATA, pid, (void *)&watched, 0);
    printf("a write watched: %s, code %d, DR6 %#lx, the value %ld\n", said(status), si.si_code, dr6 & 0xf, value & 0xffffffff);
    ptrace(PTRACE_POKEUSER, pid, dr + 6 * 8, 0);
    ptrace(PTRACE_CONT, pid, 0, 0);
    status = wait_for(pid);
    value = ptrace(PTRACE_PEEKDATA, pid, (void *)&watched, 0);
    printf("and again: %s, the value %ld\n", said(status), value & 0xffffffff);
    ptrace(PTRACE_POKEUSER, pid, dr + 7 * 8, 0);
    printf("the debug register DR7 read back %ld\n", ptrace(PTRACE_PEEKUSER, pid, dr + 7 * 8, 0));
    errno = 0;
    long dr4 = ptrace(PTRACE_POKEUSER, pid, dr + 4 * 8, 0);
    int dr4_errno = errno;
    printf("DR4 written: %ld (errno %d)\n", dr4, dr4_errno);
    ptrace(PTRACE_CONT, pid, 0, 0);
    printf("and went on: %s\n", said(wait_for(pid)));
}

static void prints_watched(void) {
    printf("the child has %d\n", watched);
    fflush(stdout);
}

static void proc_files(void) {
    fflush(stdout);
    watched = 41;
    pid_t pid = traced_child(prints_watched);
    char path[64];
    snprintf(path, sizeof path, "/proc/%d/mem", pid);
    int fd = open(path, O_RDWR);
    int got = 0, now = 42;
    ssize_t r = pread(fd, &got, sizeof got, (off_t)(unsigned long)&watched);
    ssize_t w = pwrite(fd, &now, sizeof now, (off_t)(unsigned long)&watched);
    char byte;
    errno = 0;
    ssize_t nowhere = pread(fd, &byte, 1, 0);
    int nowhere_errno = errno;
    printf("its memory: read %zd bytes (%d), wrote %zd, where nothing is %zd (errno %d)\n", r, got, w, nowhere, nowhere_errno);
    close(fd);
    snprintf(path, sizeof path, "/proc/%d/auxv", pid);
    fd = open(path, O_RDONLY);
    Elf64_auxv_t aux[64];
    ssize_t n = read(fd, aux, sizeof aux);
    close(fd);
    unsigned long entry = 0;
    for (ssize_t i = 0; i < n / (ssize_t)sizeof aux[0]; i++)
        if (aux[i].a_type == AT_ENTRY)
            entry = aux[i].a_un.a_val;
    printf("its auxiliary vector says the entry is ours: %d\n", entry == getauxval(AT_ENTRY));
    char theirs[256] = {0}, ours[256] = {0};
    snprintf(path, sizeof path, "/proc/%d/exe", pid);
    readlink(path, theirs, sizeof theirs - 1);
    readlink("/proc/self/exe", ours, sizeof ours - 1);
    printf("its program is ours: %d\n", strcmp(theirs, ours) == 0);
    ptrace(PTRACE_CONT, pid, 0, 0);
    printf("and went on: %s\n", said(wait_for(pid)));
}

static void starts_true(void) {
    execl("/bin/true", "true", (char *)0);
}

static void exec_at_calls(void) {
    fflush(stdout);
    pid_t pid = traced_child(starts_true);
    ptrace(PTRACE_SETOPTIONS, pid, 0, PTRACE_O_TRACESYSGOOD | PTRACE_O_TRACEEXEC);
    ptrace(PTRACE_SYSCALL, pid, 0, 0);
    // The calls before `execve` are the C library's (musl's `raise` has one more
    // than glibc's): passed over unsaid.
    int seen = 0;
    for (int i = 0; i < 40 && seen < 3; i++) {
        int status = wait_for(pid);
        struct user_regs_struct regs;
        ptrace(PTRACE_GETREGS, pid, 0, &regs);
        int call = WIFSTOPPED(status) && WSTOPSIG(status) == (SIGTRAP | 0x80);
        if (call && regs.orig_rax != SYS_execve && !seen) {
            ptrace(PTRACE_SYSCALL, pid, 0, 0);
            continue;
        }
        seen++;
        if (call)
            printf("a call's stop: %llu, A %s\n", (unsigned long long)regs.orig_rax, (long long)regs.rax == -ENOSYS ? "-ENOSYS" : regs.rax == 0 ? "0" : "another");
        else
            printf("then: %s, orig_rax %llu\n", said(status), (unsigned long long)regs.orig_rax);
        ptrace(PTRACE_SYSCALL, pid, 0, 0);
    }
    kill(pid, SIGKILL);
    printf("killed: %s\n", said(wait_for(pid)));
}

static void sleeps(void) {
    pause();
}

static void default_action(void) {
    fflush(stdout);
    pid_t pid = traced_child(sleeps);
    ptrace(PTRACE_CONT, pid, 0, 0);
    usleep(100000);
    kill(pid, SIGTERM);
    int status = wait_for(pid);
    siginfo_t si;
    ptrace(PTRACE_GETSIGINFO, pid, 0, &si);
    printf("SIGTERM, its action the default: %s, from us %d\n", said(status), si.si_pid == getpid());
    ptrace(PTRACE_CONT, pid, 0, SIGTERM);
    printf("let through: %s\n", said(wait_for(pid)));
}

int main(void) {
    setvbuf(stdout, 0, _IOLBF, 0);
    vforked();
    cut_short();
    events_of_clone_and_exit();
    events_of_fork();
    watchpoint();
    proc_files();
    exec_at_calls();
    default_action();
    return 0;
}
