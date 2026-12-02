/* fcntl's commands (R153), beyond those `files` holds: the flags of open files as
 * F_GETFL says them (numbered otherwise on Arm), copies at a least number, locks
 * between processes and of open files, the owner and the signal, a pipe's size,
 * a lease, notes of a directory, hints of writes, and whether two descriptors
 * are one open file. */
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <signal.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/stat.h>
#include <sys/wait.h>
#include <unistd.h>

#ifndef F_DUPFD_QUERY
#define F_DUPFD_QUERY 1027
#endif
#ifndef F_GET_RW_HINT
#define F_GET_RW_HINT 1035
#define F_SET_RW_HINT 1036
#endif

static void say(const char *what, long r) {
    if (r < 0) printf("%s: errno %d\n", what, errno);
    else printf("%s: %ld\n", what, r);
}

static void flags_of(const char *what, int fd) {
    int f = fcntl(fd, F_GETFL);
    printf("%s: F_GETFL %#x\n", what, f);
    close(fd);
}

int main(void) {
    setvbuf(stdout, 0, _IONBF, 0);
    char dir[] = "/tmp/r64m-fcntl-XXXXXX";
    mkdtemp(dir);
    char path[64];
    snprintf(path, sizeof path, "%s/f", dir);
    close(open(path, O_CREAT | O_WRONLY, 0600));

    flags_of("O_RDONLY", open(path, O_RDONLY));
    flags_of("O_WRONLY|O_APPEND", open(path, O_WRONLY | O_APPEND));
    flags_of("O_RDWR|O_NONBLOCK|O_SYNC", open(path, O_RDWR | O_NONBLOCK | O_SYNC));
    flags_of("O_RDONLY|O_DSYNC|O_NOFOLLOW", open(path, O_RDONLY | O_DSYNC | O_NOFOLLOW));
    flags_of("O_DIRECTORY", open(dir, O_RDONLY | O_DIRECTORY));
    flags_of("O_PATH", open(path, O_PATH));
    int fd = open(path, O_RDWR);
    say("F_SETFL O_APPEND|O_NONBLOCK|O_ASYNC", fcntl(fd, F_SETFL, O_APPEND | O_NONBLOCK | O_ASYNC));
    printf("  F_GETFL %#x\n", fcntl(fd, F_GETFL));

    say("F_DUPFD at least 100", fcntl(fd, F_DUPFD, 100));
    int c = fcntl(fd, F_DUPFD_CLOEXEC, 50);
    say("F_DUPFD_CLOEXEC at least 50", c);
    say("  its F_GETFD", fcntl(c, F_GETFD));
    say("F_DUPFD_QUERY of a copy", fcntl(fd, F_DUPFD_QUERY, c));
    int other = open(path, O_RDWR);
    say("F_DUPFD_QUERY of another opening", fcntl(fd, F_DUPFD_QUERY, other));
    say("F_DUPFD at a number too large", fcntl(fd, F_DUPFD, 1 << 30));

    /* Locks between processes. */
    struct flock l = { .l_type = F_WRLCK, .l_whence = SEEK_SET, .l_start = 10, .l_len = 20 };
    say("F_SETLK a write lock of 20 from 10", fcntl(fd, F_SETLK, &l));
    int to_child[2];
    pipe(to_child);
    pid_t me = getpid(), child = fork();
    if (child == 0) {
        int mine = open(path, O_RDWR);
        struct flock q = { .l_type = F_RDLCK, .l_whence = SEEK_SET, .l_start = 0, .l_len = 100 };
        fcntl(mine, F_GETLK, &q);
        printf("  the child's F_GETLK: type %s, from %ld for %ld, by the parent: %s\n", q.l_type == F_WRLCK ? "write" : q.l_type == F_UNLCK ? "none" : "read",
               (long)q.l_start, (long)q.l_len, q.l_pid == me ? "yes" : "no");
        struct flock w = { .l_type = F_RDLCK, .l_whence = SEEK_SET, .l_start = 15, .l_len = 1 };
        printf("  the child's F_SETLK over it: %s\n", fcntl(mine, F_SETLK, &w) < 0 ? (errno == EAGAIN || errno == EACCES ? "refused" : "errno") : "taken");
        struct flock elsewhere = { .l_type = F_WRLCK, .l_whence = SEEK_SET, .l_start = 40, .l_len = 5 };
        printf("  the child's F_SETLK beside it: %s\n", fcntl(mine, F_SETLK, &elsewhere) < 0 ? "refused" : "taken");
        _exit(0);
    }
    waitpid(child, 0, 0);
    struct flock un = { .l_type = F_UNLCK, .l_whence = SEEK_SET, .l_start = 0, .l_len = 0 };
    say("F_SETLK none", fcntl(fd, F_SETLK, &un));

    /* Locks of open files. */
    struct flock o = { .l_type = F_WRLCK, .l_whence = SEEK_SET, .l_start = 0, .l_len = 10 };
    say("F_OFD_SETLK", fcntl(fd, F_OFD_SETLK, &o));
    struct flock oq = { .l_type = F_WRLCK, .l_whence = SEEK_SET, .l_start = 0, .l_len = 10 };
    say("F_OFD_GETLK by another opening", fcntl(other, F_OFD_GETLK, &oq));
    printf("  type %s, pid %d\n", oq.l_type == F_WRLCK ? "write" : oq.l_type == F_UNLCK ? "none" : "read", oq.l_pid);
    struct flock bad = { .l_type = F_WRLCK, .l_whence = SEEK_SET, .l_pid = 1 };
    say("F_OFD_SETLK with a pid", fcntl(fd, F_OFD_SETLK, &bad));

    /* The owner and the signal. */
    say("F_SETOWN", fcntl(fd, F_SETOWN, getpid()));
    printf("F_GETOWN is the process: %s\n", fcntl(fd, F_GETOWN) == getpid() ? "yes" : "no");
    struct f_owner_ex ex = {0};
    say("F_GETOWN_EX", fcntl(fd, F_GETOWN_EX, &ex));
    printf("  type %d, the process: %s\n", ex.type, ex.pid == getpid() ? "yes" : "no");
    say("F_SETSIG SIGUSR2", fcntl(fd, F_SETSIG, SIGUSR2));
    say("F_GETSIG", fcntl(fd, F_GETSIG));
    say("F_SETSIG 100", fcntl(fd, F_SETSIG, 100));

    /* A pipe. */
    int p[2];
    pipe(p);
    say("F_GETPIPE_SZ", fcntl(p[0], F_GETPIPE_SZ));
    say("F_SETPIPE_SZ 70000", fcntl(p[0], F_SETPIPE_SZ, 70000));
    say("F_GETPIPE_SZ", fcntl(p[1], F_GETPIPE_SZ));
    say("F_GETPIPE_SZ of a file", fcntl(fd, F_GETPIPE_SZ));

    /* A lease, notes of a directory, hints. */
    int ro = open(path, O_RDONLY);
    say("F_SETLEASE F_RDLCK", fcntl(ro, F_SETLEASE, F_RDLCK));
    say("F_GETLEASE", fcntl(ro, F_GETLEASE));
    say("F_SETLEASE F_UNLCK", fcntl(ro, F_SETLEASE, F_UNLCK));
    int d = open(dir, O_RDONLY | O_DIRECTORY);
    say("F_NOTIFY DN_CREATE", fcntl(d, F_NOTIFY, DN_CREATE));
    say("F_NOTIFY of a file", fcntl(fd, F_NOTIFY, DN_CREATE));
    unsigned long long hint = 2;
    say("F_SET_RW_HINT short", fcntl(fd, F_SET_RW_HINT, &hint));
    hint = 0;
    say("F_GET_RW_HINT", fcntl(fd, F_GET_RW_HINT, &hint));
    printf("  it is: %llu\n", hint);
    say("fcntl 9999", fcntl(fd, 9999, 0));
    unlink(path);
    rmdir(dir);
    return 0;
}
