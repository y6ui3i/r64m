/* What a program sees of its descriptors (R184): the listing of its own and of
 * another process's, how many it may open before it is refused, a descriptor put
 * at a high number and closed, close_range over all above 2, and what a program
 * it starts has open. Under r64m, none of it shows the cache r64m keeps. */
#define _GNU_SOURCE
#include <dirent.h>
#include <errno.h>
#include <fcntl.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/resource.h>
#include <sys/stat.h>
#include <sys/syscall.h>
#include <sys/wait.h>
#include <unistd.h>

static int numbers(const char *dir, int mine, int *out, int room) {
    DIR *d = opendir(dir);
    if (!d) {
        return -errno;
    }
    int n = 0, own = dirfd(d);
    struct dirent *e;
    while ((e = readdir(d))) {
        if (e->d_name[0] == '.') {
            continue;
        }
        int fd = atoi(e->d_name);
        /* The listing's own descriptor is left out where it is this process's. */
        if (mine && fd == own) {
            continue;
        }
        if (n < room) {
            out[n++] = fd;
        }
    }
    closedir(d);
    for (int i = 1; i < n; i++) {
        for (int j = i; j > 0 && out[j - 1] > out[j]; j--) {
            int t = out[j];
            out[j] = out[j - 1];
            out[j - 1] = t;
        }
    }
    return n;
}

static void show(const char *what, const char *dir, int mine) {
    int fds[64];
    int n = numbers(dir, mine, fds, 64);
    printf("%s:", what);
    for (int i = 0; i < n; i++) {
        printf(" %d", fds[i]);
    }
    printf("\n");
}

static void run(const char *command) {
    fflush(stdout);
    pid_t child = fork();
    if (child == 0) {
        execl("/bin/sh", "sh", "-c", command, (char *)0);
        _exit(99);
    }
    int st;
    waitpid(child, &st, 0);
    printf("ended with %d\n", WEXITSTATUS(st));
}

int main(void) {
    /* A soft limit of 1024 wherever this is run (the hard one as it is). */
    struct rlimit start;
    getrlimit(RLIMIT_NOFILE, &start);
    start.rlim_cur = start.rlim_max < 1024 ? start.rlim_max : 1024;
    setrlimit(RLIMIT_NOFILE, &start);
    show("own", "/proc/self/fd", 1);
    char dir[64];
    snprintf(dir, sizeof dir, "/proc/%d/task/%d/fd", getpid(), getpid());
    show("own by its task", dir, 1);
    /* Another process's: a child that waits, listed by the parent. */
    int p[2];
    pipe(p);
    pid_t child = fork();
    if (child == 0) {
        char c;
        read(p[0], &c, 1);
        _exit(0);
    }
    snprintf(dir, sizeof dir, "/proc/%d/fd", child);
    show("a child's", dir, 0);
    write(p[1], "x", 1);
    close(p[1]);
    close(p[0]);
    waitpid(child, 0, 0);

    /* As many as may be opened, under a soft limit of 64. */
    struct rlimit was, low;
    getrlimit(RLIMIT_NOFILE, &was);
    low = was;
    low.rlim_cur = 64;
    setrlimit(RLIMIT_NOFILE, &low);
    int opened = 0, highest = -1, fd;
    while ((fd = open("/dev/null", O_RDONLY)) >= 0) {
        opened++;
        highest = fd;
    }
    printf("opened %d, the highest %d, then errno %d\n", opened, highest, errno);
    for (int i = 3; i <= highest; i++) {
        close(i);
    }
    setrlimit(RLIMIT_NOFILE, &was);

    /* High numbers: given by dup2, and asked of the kernel. */
    int numbers_[] = { 1000, 1023, 1024 };
    for (int i = 0; i < 3; i++) {
        int n = numbers_[i];
        int got = dup2(1, n);
        printf("dup2 onto %d: %d", n, got < 0 ? -errno : got);
        printf(", closed %d", close(n) < 0 ? -errno : 0);
        printf(", closed again %d\n", close(n) < 0 ? -errno : 0);
    }
    printf("fcntl F_GETFD of 1000: %d\n", fcntl(1000, F_GETFD) < 0 ? -errno : 0);

    /* Opened, then closed above 2 by close_range. */
    open("/dev/null", O_RDONLY);
    open("/dev/null", O_RDONLY);
    show("with two more", "/proc/self/fd", 1);
    printf("close_range: %ld\n", syscall(SYS_close_range, 3, ~0U, 0));
    show("after close_range", "/proc/self/fd", 1);

    /* What a program started has open, twice (the second as the first). */
    run("ls /proc/self/fd | wc -l");
    run("ls /proc/self/fd | wc -l");
    return 0;
}
