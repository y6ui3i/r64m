/* What a container lets a program do that r64m has not written: ptrace (to be
 * traced by the parent, which is how a debugger begins) and seccomp (asked what it
 * can do, which is how a program finds out before it gives itself a filter). On
 * the real machine both answer; this is the record of what r64m lacks. */
#define _GNU_SOURCE
#include <errno.h>
#include <stdio.h>
#include <sys/syscall.h>
#include <sys/wait.h>
#include <unistd.h>

static const char *err(long r) { return r >= 0 ? "ok" : errno == ENOSYS ? "ENOSYS" : errno == EPERM ? "EPERM" : errno == EINVAL ? "EINVAL" : "another error"; }

int main(void) {
    setvbuf(stdout, 0, _IONBF, 0);
    unsigned action = 0x7fff0000; /* SECCOMP_RET_ALLOW */
    printf("seccomp, asked whether it can let a call by: %s\n", err(syscall(SYS_seccomp, 2, 0, &action)));
    pid_t child = fork();
    if (child == 0) _exit(syscall(SYS_ptrace, 0, 0, 0, 0) == 0 ? 0 : errno == ENOSYS ? 38 : 1);
    int st;
    waitpid(child, &st, 0);
    printf("ptrace, a child asking to be traced: %s\n", WEXITSTATUS(st) == 0 ? "ok" : WEXITSTATUS(st) == 38 ? "ENOSYS" : "another error");
    return 0;
}
