/* Children as they are waited for (R160): waitid and waitpid with their options
 * (WEXITED, WNOWAIT, WNOHANG, WUNTRACED, WCONTINUED, of a group, with none),
 * sessions and groups, and posix_spawn of a program. (What clone's flags make:
 * clone_flags.) Numbers of processes are said as comparisons. */
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <sched.h>
#include <signal.h>
#include <spawn.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/wait.h>
#include <unistd.h>

extern char **environ;

int main(void) {
    setvbuf(stdout, 0, _IONBF, 0);
    siginfo_t info;
    int status;

    /* waitid. */
    pid_t c = fork();
    if (c == 0) _exit(5);
    memset(&info, 0, sizeof info);
    /* (Each call made before what it says is read: the order a function's
     * arguments are worked out in is not C's to say.) */
    int r = waitid(P_PID, c, &info, WEXITED | WNOWAIT);
    printf("waitid WEXITED|WNOWAIT: %d, CLD_EXITED %d, status %d, the child %d\n", r, info.si_code == CLD_EXITED, info.si_status, info.si_pid == c);
    r = waitpid(c, &status, 0) == c;
    printf("  and then waitpid reaps it: %d, status %d\n", r, WEXITSTATUS(status));
    r = waitpid(-1, &status, WNOHANG);
    printf("waitpid with none: %d, ECHILD %d\n", r, errno == ECHILD);
    c = fork();
    if (c == 0) {
        pause();
        _exit(0);
    }
    printf("waitpid WNOHANG of a child running: %d\n", waitpid(c, &status, WNOHANG));
    kill(c, SIGSTOP);
    r = waitpid(c, &status, WUNTRACED) == c;
    printf("waitpid WUNTRACED: %d, stopped %d by %d\n", r, WIFSTOPPED(status), WSTOPSIG(status));
    kill(c, SIGCONT);
    r = waitpid(c, &status, WCONTINUED) == c;
    printf("waitpid WCONTINUED: %d, continued %d\n", r, WIFCONTINUED(status));
    kill(c, SIGTERM);
    waitpid(c, &status, 0);
    printf("  killed by %d\n", WTERMSIG(status));
    c = fork();
    if (c == 0) {
        setpgid(0, 0);
        pid_t g = fork();
        if (g == 0) _exit(9);
        memset(&info, 0, sizeof info);
        int rr = waitid(P_PGID, getpgrp(), &info, WEXITED);
        printf("  waitid of its own group: %d, the grandchild %d, status %d\n", rr, info.si_pid == g, info.si_status);
        _exit(0);
    }
    waitpid(c, &status, 0);
    c = fork();
    if (c == 0) {
        pid_t s = setsid();
        printf("setsid in a child: a session of its own %d, its group the same %d\n", s == getpid(), getpgrp() == getpid());
        int again = setsid();
        printf("  setsid again: %d, EPERM %d\n", again, errno == EPERM);
        _exit(0);
    }
    waitpid(c, &status, 0);

    /* posix_spawn. */
    pid_t sp;
    char *argv[] = { "sh", "-c", "exit 4", 0 };
    r = posix_spawn(&sp, "/bin/sh", 0, 0, argv, environ);
    waitpid(sp, &status, 0);
    printf("posix_spawn: %d, it ended with %d\n", r, WEXITSTATUS(status));
    return 0;
}
