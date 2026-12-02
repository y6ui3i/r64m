/* Children as clone makes them (R160): with CLONE_VM (and CLONE_VFORK, as a C
 * library's posix_spawn makes them, which tells of a program that is not there
 * by the memory it shares), CLONE_FILES, CLONE_FS, CLONE_PARENT_SETTID, and an
 * end signal other than SIGCHLD. */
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
static char stack[64 * 1024] __attribute__((aligned(16)));
static volatile int shared_word;
static int fd_to_close;
static volatile pid_t seen_tid;

static int writes_word(void *a) { shared_word = 42; return 7; }
static int closes_fd(void *a) { close(fd_to_close); return 0; }
static int changes_dir(void *a) { chdir("/usr"); return 0; }
static int quiet(void *a) { return 3; }

static volatile int usr1;
static void on_usr1(int s) { usr1++; }

int main(void) {
    setvbuf(stdout, 0, _IONBF, 0);
    int status, r;
    pid_t c, sp;
    /* clone. */
    shared_word = 0;
    c = clone(writes_word, stack + sizeof stack, CLONE_VM | CLONE_VFORK | SIGCHLD, 0);
    printf("clone CLONE_VM|CLONE_VFORK: the parent sees the child's write %d", shared_word == 42);
    waitpid(c, &status, 0);
    printf(", it ended with %d\n", WEXITSTATUS(status));
    shared_word = 0;
    c = clone(writes_word, stack + sizeof stack, CLONE_VM | SIGCHLD, 0);
    waitpid(c, &status, 0);
    printf("clone CLONE_VM: the parent sees the child's write %d, it ended with %d\n", shared_word == 42, WEXITSTATUS(status));
    shared_word = 0;
    c = clone(writes_word, stack + sizeof stack, SIGCHLD, 0);
    waitpid(c, &status, 0);
    printf("clone without CLONE_VM: the parent sees it %d\n", shared_word == 42);
    fd_to_close = open("/dev/null", O_RDONLY);
    c = clone(closes_fd, stack + sizeof stack, CLONE_FILES | SIGCHLD, 0);
    waitpid(c, &status, 0);
    printf("clone CLONE_FILES: the child's close is the parent's %d\n", fcntl(fd_to_close, F_GETFD) < 0 && errno == EBADF);
    fd_to_close = open("/dev/null", O_RDONLY);
    c = clone(closes_fd, stack + sizeof stack, SIGCHLD, 0);
    waitpid(c, &status, 0);
    printf("clone without it: the parent's is open %d\n", fcntl(fd_to_close, F_GETFD) >= 0);
    chdir("/tmp");
    c = clone(changes_dir, stack + sizeof stack, CLONE_FS | SIGCHLD, 0);
    waitpid(c, &status, 0);
    char cwd[64];
    getcwd(cwd, sizeof cwd);
    printf("clone CLONE_FS: the parent's directory is %s\n", cwd);
    chdir("/tmp");
    c = clone(changes_dir, stack + sizeof stack, SIGCHLD, 0);
    waitpid(c, &status, 0);
    getcwd(cwd, sizeof cwd);
    printf("clone without it: %s\n", cwd);
    pid_t ptid = 0;
    c = clone(quiet, stack + sizeof stack, CLONE_PARENT_SETTID | SIGCHLD, 0, &ptid);
    waitpid(c, &status, 0);
    printf("clone CLONE_PARENT_SETTID: the child's number written %d\n", ptid == c);
    signal(SIGUSR1, on_usr1);
    c = clone(quiet, stack + sizeof stack, SIGUSR1, 0);
    usleep(200000);
    r = waitpid(c, &status, WNOHANG);
    int all = waitpid(c, &status, __WALL) == c;
    printf("clone ending with SIGUSR1: waitpid without __WALL %d, with __WALL %d, status %d, SIGUSR1 came %d\n", r, all, WEXITSTATUS(status), usr1);

    char *nothere[] = { "nothere", 0 };
    r = posix_spawn(&sp, "/nothere", 0, 0, nothere, environ);
    if (r == 0) {
        waitpid(sp, &status, 0);
        printf("posix_spawn of nothing: %d, status %d\n", r, WEXITSTATUS(status));
    } else {
        printf("posix_spawn of nothing: ENOENT %d\n", r == ENOENT);
    }
    return 0;
}
