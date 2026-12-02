/* Children of clone that share the memory with their parent (R161): with
 * CLONE_VM and CLONE_VFORK (the parent goes on when the child has ended, and
 * sees what it wrote), as a C library's posix_spawn makes one (which tells of a
 * program that is not there by that memory); with CLONE_VM alone (waited for
 * as any child); with CLONE_VM and CLONE_FILES, CLONE_FS, or an end signal of
 * SIGUSR1; a child of its own process number; and, for what is not shared, one
 * without CLONE_VM. */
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
static char stack[256 * 1024] __attribute__((aligned(16)));
static volatile int shared_word;
static volatile pid_t its_pid;
static int fd_to_close;

static int writes_word(void *a) { its_pid = getpid(); shared_word = 42; return 7; }
static int slow_write(void *a) { usleep(100000); shared_word = 43; return 8; }
static int closes_fd(void *a) { close(fd_to_close); return 0; }
static int changes_dir(void *a) { chdir("/usr"); return 0; }
static int quiet(void *a) { return 3; }

static volatile int usr1;
static void on_usr1(int s) { usr1++; }

int main(void) {
    setvbuf(stdout, 0, _IONBF, 0);
    int status, r;
    pid_t c, sp;

    shared_word = 0;
    its_pid = 0;
    c = clone(writes_word, stack + sizeof stack, CLONE_VM | CLONE_VFORK | SIGCHLD, 0);
    int seen = shared_word == 42;
    r = waitpid(c, &status, 0) == c;
    printf("CLONE_VM|CLONE_VFORK: the parent sees the child's write %d, waited for %d, it ended with %d, of a process of its own %d\n", seen, r, WEXITSTATUS(status),
           its_pid == c && its_pid != getpid());

    shared_word = 0;
    c = clone(slow_write, stack + sizeof stack, CLONE_VM | SIGCHLD, 0);
    r = waitpid(c, &status, 0) == c;
    printf("CLONE_VM: waited for %d, it ended with %d, the parent sees its write %d\n", r, WEXITSTATUS(status), shared_word == 43);

    shared_word = 0;
    c = clone(writes_word, stack + sizeof stack, SIGCHLD, 0);
    waitpid(c, &status, 0);
    printf("without CLONE_VM: the parent sees it %d\n", shared_word == 42);

    fd_to_close = open("/dev/null", O_RDONLY);
    c = clone(closes_fd, stack + sizeof stack, CLONE_VM | CLONE_FILES | SIGCHLD, 0);
    waitpid(c, &status, 0);
    printf("CLONE_VM|CLONE_FILES: the child's close is the parent's %d\n", fcntl(fd_to_close, F_GETFD) < 0 && errno == EBADF);
    fd_to_close = open("/dev/null", O_RDONLY);
    c = clone(closes_fd, stack + sizeof stack, CLONE_VM | SIGCHLD, 0);
    waitpid(c, &status, 0);
    printf("CLONE_VM alone: the parent's is open %d\n", fcntl(fd_to_close, F_GETFD) >= 0);
    chdir("/tmp");
    c = clone(changes_dir, stack + sizeof stack, CLONE_VM | CLONE_FS | SIGCHLD, 0);
    waitpid(c, &status, 0);
    char cwd[64];
    getcwd(cwd, sizeof cwd);
    printf("CLONE_VM|CLONE_FS: the parent's directory is %s\n", cwd);

    pid_t ptid = 0;
    c = clone(quiet, stack + sizeof stack, CLONE_VM | CLONE_VFORK | CLONE_PARENT_SETTID | SIGCHLD, 0, &ptid);
    waitpid(c, &status, 0);
    printf("CLONE_PARENT_SETTID: the child's number written %d\n", ptid == c);

    signal(SIGUSR1, on_usr1);
    c = clone(quiet, stack + sizeof stack, CLONE_VM | CLONE_VFORK | SIGUSR1, 0);
    usleep(100000);
    r = waitpid(c, &status, WNOHANG);
    int all = waitpid(c, &status, __WALL) == c;
    printf("CLONE_VM ending with SIGUSR1: waitpid without __WALL %d, with __WALL %d, status %d, SIGUSR1 came %d\n", r, all, WEXITSTATUS(status), usr1);

    char *nothere[] = { "nothere", 0 };
    r = posix_spawn(&sp, "/nothere", 0, 0, nothere, environ);
    if (r == 0) {
        waitpid(sp, &status, 0);
        printf("posix_spawn of nothing: %d, status %d\n", r, WEXITSTATUS(status));
    } else {
        printf("posix_spawn of nothing: ENOENT %d\n", r == ENOENT);
    }
    char *argv[] = { "sh", "-c", "exit 4", 0 };
    r = posix_spawn(&sp, "/bin/sh", 0, 0, argv, environ);
    waitpid(sp, &status, 0);
    printf("posix_spawn of a program: %d, it ended with %d\n", r, WEXITSTATUS(status));
    return 0;
}
