/* Children of clone that do not share the memory but share something else
 * (R161): CLONE_FILES (a descriptor closed by the child), CLONE_FS (a directory
 * changed by the child), and an end signal other than SIGCHLD (reaped with
 * __WALL). (With CLONE_VM: clone_vm.) */
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <sched.h>
#include <signal.h>
#include <stdio.h>
#include <sys/wait.h>
#include <unistd.h>

static char stack[256 * 1024] __attribute__((aligned(16)));
static int fd_to_close;
static int closes_fd(void *a) { close(fd_to_close); return 0; }
static int changes_dir(void *a) { chdir("/usr"); return 0; }
static int quiet(void *a) { return 3; }
static volatile int usr1;
static void on_usr1(int s) { usr1++; }

int main(void) {
    setvbuf(stdout, 0, _IONBF, 0);
    int status, r;
    pid_t c;
    fd_to_close = open("/dev/null", O_RDONLY);
    c = clone(closes_fd, stack + sizeof stack, CLONE_FILES | SIGCHLD, 0);
    waitpid(c, &status, 0);
    printf("CLONE_FILES: the child's close is the parent's %d\n", fcntl(fd_to_close, F_GETFD) < 0 && errno == EBADF);
    chdir("/tmp");
    c = clone(changes_dir, stack + sizeof stack, CLONE_FS | SIGCHLD, 0);
    waitpid(c, &status, 0);
    char cwd[64];
    getcwd(cwd, sizeof cwd);
    printf("CLONE_FS: the parent's directory is %s\n", cwd);
    signal(SIGUSR1, on_usr1);
    c = clone(quiet, stack + sizeof stack, SIGUSR1, 0);
    usleep(200000);
    r = waitpid(c, &status, WNOHANG);
    int all = waitpid(c, &status, __WALL) == c;
    printf("ending with SIGUSR1: waitpid without __WALL %d, with __WALL %d, status %d, SIGUSR1 came %d\n", r, all, WEXITSTATUS(status), usr1);
    return 0;
}
