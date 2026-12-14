/* Signals sent with what they carry, and processes made and named the newer ways:
 * rt_sigqueueinfo and rt_tgsigqueueinfo (a signal with a value, as the handler is
 * told it); pidfd_open and pidfd_send_signal (a process held by a descriptor,
 * signalled through it, and the descriptor readable when it has ended); clone3,
 * which a container may say it has not; execveat (a program by its descriptor, and by a name under a
 * directory's descriptor); process_vm_readv and process_vm_writev of the process's
 * own memory; restart_syscall asked for directly. Each as a system call. */
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <poll.h>
#include <sched.h>
#include <signal.h>
#include <stdint.h>
#include <stdio.h>
#include <string.h>
#include <sys/syscall.h>
#include <sys/uio.h>
#include <sys/wait.h>
#include <unistd.h>

static const char *err(long r) {
    if (r >= 0) return "ok";
    switch (errno) {
    case EPERM: return "EPERM"; case EINVAL: return "EINVAL"; case ESRCH: return "ESRCH"; case EBADF: return "EBADF";
    case E2BIG: return "E2BIG"; case EINTR: return "EINTR"; case EFAULT: return "EFAULT"; case ENOENT: return "ENOENT";
    case ENOSYS: return "ENOSYS"; default: return "another error";
    }
}

static volatile int got_signal, got_code, got_value, from_me;
static void told(int signal, siginfo_t *info, void *context) {
    got_signal = signal; got_code = info->si_code; got_value = info->si_value.sival_int; from_me = info->si_pid == getpid();
}
static volatile int child_got;
static void child_told(int signal) { child_got = signal; }

struct clone_args { uint64_t flags, pidfd, child_tid, parent_tid, exit_signal, stack, stack_size, tls, set_tid, set_tid_size, cgroup; };

int main(int argc, char **argv) {
    setvbuf(stdout, 0, _IONBF, 0);
    struct sigaction sa;
    memset(&sa, 0, sizeof sa);
    sa.sa_sigaction = told;
    sa.sa_flags = SA_SIGINFO;
    sigaction(SIGUSR1, &sa, 0);
    sigaction(SIGUSR2, &sa, 0);

    siginfo_t info;
    memset(&info, 0, sizeof info);
    info.si_signo = SIGUSR1; info.si_code = SI_QUEUE; info.si_pid = getpid(); info.si_uid = getuid(); info.si_value.sival_int = 4242;
    long r = syscall(SYS_rt_sigqueueinfo, getpid(), SIGUSR1, &info);
    printf("rt_sigqueueinfo %s: signal %d, code %d, value %d, from me %d\n", err(r), got_signal, got_code, got_value, from_me);
    info.si_signo = SIGUSR2; info.si_code = -7; info.si_value.sival_int = 77;
    r = syscall(SYS_rt_tgsigqueueinfo, getpid(), (int)syscall(SYS_gettid), SIGUSR2, &info);
    printf("rt_tgsigqueueinfo %s: signal %d, code %d, value %d\n", err(r), got_signal, got_code, got_value);
    info.si_code = 1;
    r = syscall(SYS_rt_sigqueueinfo, getpid(), SIGUSR1, &info);
    printf("with a code only the kernel may give: %s", err(r));
    r = syscall(SYS_rt_sigqueueinfo, 999999, SIGUSR1, &info);
    printf("; to nobody: %s\n", err(r));

    int ready[2];
    pipe(ready);
    pid_t child = fork();
    if (child == 0) {
        /* The signal is held until the child waits for it: between a test of
         * the flag and pause() it would be waited for again, for ever (R277). */
        sigset_t held, before_it;
        sigemptyset(&held);
        sigaddset(&held, SIGUSR1);
        sigprocmask(SIG_BLOCK, &held, &before_it);
        signal(SIGUSR1, child_told);
        write(ready[1], "r", 1);
        while (!child_got) sigsuspend(&before_it);
        _exit(child_got);
    }
    char c;
    read(ready[0], &c, 1);
    long pidfd = syscall(SYS_pidfd_open, child, 0);
    struct pollfd p = { (int)pidfd, POLLIN, 0 };
    int before = poll(&p, 1, 0);
    r = syscall(SYS_pidfd_send_signal, (int)pidfd, SIGUSR1, 0, 0);
    int st = 0;
    int after = poll(&p, 1, 5000);
    waitpid(child, &st, 0);
    printf("pidfd_open %s, closed at exec %d, nothing to read while it runs %d; pidfd_send_signal %s; then readable %d, and it ended with %d\n", err(pidfd), (fcntl(pidfd, F_GETFD) & 1), before == 0, err(r), after == 1, WEXITSTATUS(st));
    r = syscall(SYS_pidfd_send_signal, (int)pidfd, SIGUSR1, 0, 0);
    printf("to one that has ended: %s", err(r));
    r = syscall(SYS_pidfd_open, 999999, 0);
    printf("; pidfd_open of nobody: %s", err(r));
    r = syscall(SYS_pidfd_open, getpid(), 0x40);
    printf("; with a flag there is not: %s\n", err(r));

    /* clone3. (In a container of Docker's the answer is that there is no such
     * call, whatever is asked: its rule, so that a C library takes the older
     * one. Where there is one, a child is made as fork makes it.) */
    int fd_of_it = -1;
    struct clone_args ca;
    memset(&ca, 0, sizeof ca);
    ca.flags = CLONE_PIDFD;
    ca.pidfd = (uint64_t)(uintptr_t)&fd_of_it;
    ca.exit_signal = SIGCHLD;
    r = syscall(SYS_clone3, &ca, sizeof ca);
    if (r == 0) _exit(7);
    int made = errno;
    if (r > 0) waitpid((pid_t)r, &st, 0);
    errno = made;
    printf("clone3: %s", r > 0 ? "a child" : err(r));
    r = syscall(SYS_clone3, &ca, 8L);
    printf("; with a size too small: %s\n", err(r));

    char *env[] = { 0 };
    child = fork();
    if (child == 0) {
        int fd = open("/bin/echo", O_RDONLY);
        char *args[] = { "echo", "run by its descriptor", 0 };
        syscall(SYS_execveat, fd, "", args, env, AT_EMPTY_PATH);
        _exit(99);
    }
    waitpid(child, &st, 0);
    child = fork();
    if (child == 0) {
        int dir = open("/bin", O_RDONLY | O_DIRECTORY);
        char *args[] = { "echo", "run by a name under a directory", 0 };
        syscall(SYS_execveat, dir, "echo", args, env, 0);
        _exit(99);
    }
    waitpid(child, &st, 0);
    r = syscall(SYS_execveat, -1, "echo", argv, env, 0);
    printf("execveat under no directory: %s", err(r));
    r = syscall(SYS_execveat, AT_FDCWD, "/bin/echo", argv, env, 0x8000);
    printf("; with a flag there is not: %s\n", err(r));

    char here[16] = "in this process", there[16] = {0};
    struct iovec local = { there, 16 }, remote = { here, 16 };
    r = syscall(SYS_process_vm_readv, getpid(), &local, 1L, &remote, 1L, 0L);
    printf("process_vm_readv of itself: %ld \"%s\"", r, there);
    struct iovec from = { "written across", 15 }, to = { here, 15 };
    r = syscall(SYS_process_vm_writev, getpid(), &from, 1L, &to, 1L, 0L);
    printf("; process_vm_writev: %ld \"%s\"", r, here);
    remote.iov_base = (void *)8;
    r = syscall(SYS_process_vm_readv, getpid(), &local, 1L, &remote, 1L, 0L);
    printf("; from nowhere: %s", err(r));
    r = syscall(SYS_process_vm_readv, 999999, &local, 1L, &remote, 1L, 0L);
    printf("; of nobody: %s\n", err(r));

    r = syscall(SYS_restart_syscall);
    printf("restart_syscall with nothing to begin again: %s\n", err(r));
    return 0;
}
