// A tracer that seizes a child stopped by SIGSTOP and lets it go on by SIGCONT
// before it waits (R188), with the new ones it follows: the first stop is
// PTRACE_EVENT_STOP (SIGTRAP), then SIGCONT's own; a new thread and a new process
// each start with PTRACE_EVENT_STOP. Each is waited for by its own number, so
// that the order is the program's.
#define _GNU_SOURCE
#include <pthread.h>
#include <signal.h>
#include <stdio.h>
#include <sys/ptrace.h>
#include <sys/wait.h>
#include <unistd.h>

static void *worker(void *a) { return a; }

static void said(const char *who, pid_t pid) {
    int status = 0;
    if (waitpid(pid, &status, __WALL) != pid) {
        printf("%s: not waited for\n", who);
        return;
    }
    siginfo_t si = {0};
    long got = ptrace(PTRACE_GETSIGINFO, pid, 0, &si);
    if (WIFSTOPPED(status))
        printf("%s: stopped by %d, event %d; its siginfo %ld: %d, code %#x\n", who, WSTOPSIG(status), status >> 16, got, si.si_signo, si.si_code);
    else if (WIFEXITED(status))
        printf("%s: ended with %d\n", who, WEXITSTATUS(status));
    else
        printf("%s: %#x\n", who, status);
}

int main(void) {
    setvbuf(stdout, 0, _IOLBF, 0);
    pid_t pid = fork();
    if (pid == 0) {
        raise(SIGSTOP);
        pthread_t t;
        pthread_create(&t, 0, worker, 0);
        pthread_join(t, 0);
        pid_t c = fork();
        if (c == 0)
            _exit(3);
        int s;
        waitpid(c, &s, 0);
        _exit(WEXITSTATUS(s));
    }
    int status;
    waitpid(pid, &status, WUNTRACED);
    printf("stopped itself: %d\n", WIFSTOPPED(status) ? WSTOPSIG(status) : -1);
    printf("SEIZE: %ld\n", ptrace(PTRACE_SEIZE, pid, 0, (void *)(long)(PTRACE_O_TRACECLONE | PTRACE_O_TRACEFORK)));
    kill(pid, SIGCONT);
    usleep(100000);
    printf("CONT before a wait: %ld\n", ptrace(PTRACE_CONT, pid, 0, 0));
    said("the process", pid);
    ptrace(PTRACE_CONT, pid, 0, 0);
    said("the process", pid);
    ptrace(PTRACE_CONT, pid, 0, SIGCONT);
    said("the process", pid);
    unsigned long thread = 0;
    ptrace(PTRACE_GETEVENTMSG, pid, 0, &thread);
    ptrace(PTRACE_CONT, pid, 0, 0);
    said("the thread", thread);
    ptrace(PTRACE_CONT, thread, 0, 0);
    said("the thread", thread);
    said("the process", pid);
    unsigned long child = 0;
    ptrace(PTRACE_GETEVENTMSG, pid, 0, &child);
    ptrace(PTRACE_CONT, pid, 0, 0);
    said("its child", child);
    ptrace(PTRACE_CONT, child, 0, 0);
    said("its child", child);
    said("the process", pid);
    ptrace(PTRACE_CONT, pid, 0, SIGCHLD);
    said("the process", pid);
    return 0;
}
