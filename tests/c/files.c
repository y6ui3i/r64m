/* Calls of files that have newer kin and are still asked for, and newer ones, each
 * as a system call: creat; utime, utimes and futimesat, and the times they leave;
 * mknod and mknodat (a fifo, a file, one that is there already); the older
 * getdents; readahead; sync and syncfs; preadv2 and pwritev2; copy_file_range;
 * splice, tee and vmsplice through pipes; memfd_create with its seals;
 * close_range; openat2 with what it may refuse; fchmodat2. In a directory of its
 * own under /tmp, removed at the end. */
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/stat.h>
#include <sys/syscall.h>
#include <sys/time.h>
#include <sys/uio.h>
#include <unistd.h>
#include <utime.h>

static const char *err(long r) {
    if (r >= 0) return "ok";
    switch (errno) {
    case EPERM: return "EPERM"; case ENOENT: return "ENOENT"; case EBADF: return "EBADF"; case EEXIST: return "EEXIST";
    case EINVAL: return "EINVAL"; case ESPIPE: return "ESPIPE"; case EXDEV: return "EXDEV"; case ELOOP: return "ELOOP";
    case E2BIG: return "E2BIG"; case ENOSYS: return "ENOSYS"; case EOPNOTSUPP: return "EOPNOTSUPP"; case EISDIR: return "EISDIR";
    case EACCES: return "EACCES"; case ENOTDIR: return "ENOTDIR"; default: return "another error";
    }
}

struct old_entry { unsigned long ino; unsigned long off; unsigned short len; char name[]; };
struct how { uint64_t flags, mode, resolve; };

static int by_name(const void *a, const void *b) { return strcmp(*(char *const *)a, *(char *const *)b); }

int main(void) {
    setvbuf(stdout, 0, _IONBF, 0);
    const char *dir = "/tmp/r64m-files";
    system("rm -rf /tmp/r64m-files");
    if (mkdir(dir, 0755) || chdir(dir)) { perror(dir); return 1; }
    umask(022);
    struct stat st;

    long fd = syscall(SYS_creat, "made", 0640);
    long w = write(fd, "0123456789abcdef", 16);
    fstat(fd, &st);
    printf("creat %s: mode %o, %ld bytes written, then %ld long", err(fd), st.st_mode & 07777, w, (long)st.st_size);
    long again = syscall(SYS_creat, "made", 0600);
    fstat(again, &st);
    printf("; again: %s, and it is %ld long, mode %o\n", err(again), (long)st.st_size, st.st_mode & 07777);
    close(again);
    close(fd);
    /* (creat opens for writing alone: for what follows, for both.) */
    fd = open("made", O_RDWR);
    w = write(fd, "0123456789abcdef", 16);

    struct utimbuf ut = { 1000, 2000 };
    long r = syscall(SYS_utime, "made", &ut);
    stat("made", &st);
    printf("utime %s: %ld %ld", err(r), (long)st.st_atime, (long)st.st_mtime);
    struct timeval tv[2] = { { 3000, 500000 }, { 4000, 250000 } };
    r = syscall(SYS_utimes, "made", tv);
    stat("made", &st);
    printf("; utimes %s: %ld.%09ld %ld.%09ld", err(r), (long)st.st_atime, st.st_atim.tv_nsec, (long)st.st_mtime, st.st_mtim.tv_nsec);
    int here = open(".", O_RDONLY | O_DIRECTORY);
    tv[0].tv_sec = 5000; tv[1].tv_sec = 6000;
    r = syscall(SYS_futimesat, here, "made", tv);
    stat("made", &st);
    printf("; futimesat %s: %ld %ld\n", err(r), (long)st.st_atime, (long)st.st_mtime);
    r = syscall(SYS_utime, "made", 0);
    stat("made", &st);
    printf("utime to now %s: later than 6000 %d", err(r), st.st_mtime > 6000);
    r = syscall(SYS_utime, "none", &ut);
    printf("; of nothing: %s", err(r));
    tv[0].tv_usec = 1000000;
    r = syscall(SYS_utimes, "made", tv);
    printf("; with a million microseconds: %s\n", err(r));

    r = syscall(SYS_mknod, "fifo", S_IFIFO | 0600, 0);
    stat("fifo", &st);
    printf("mknod of a fifo %s: a fifo %d, mode %o", err(r), S_ISFIFO(st.st_mode), st.st_mode & 0777);
    r = syscall(SYS_mknod, "fifo", S_IFIFO | 0600, 0);
    printf("; again: %s", err(r));
    r = syscall(SYS_mknodat, here, "plain", S_IFREG | 0666, 0);
    stat("plain", &st);
    printf("; mknodat of a file %s: a file %d, mode %o", err(r), S_ISREG(st.st_mode), st.st_mode & 0777);
    r = syscall(SYS_mknod, "none/x", S_IFREG | 0600, 0);
    printf("; under nothing: %s\n", err(r));

    /* By a descriptor opened now: whether one opened before the files were made
     * is told of them is the file system's to say, and they say differently. */
    int listing = open(".", O_RDONLY | O_DIRECTORY);
    char buf[1024];
    char *names[16];
    int n = 0;
    for (;;) {
        long got = syscall(SYS_getdents, listing, buf, sizeof buf);
        if (got <= 0) break;
        for (long at = 0; at < got;) {
            struct old_entry *e = (struct old_entry *)(buf + at);
            /* The kind is the entry's last byte. */
            char kind = buf[at + e->len - 1];
            char *line = malloc(64);
            snprintf(line, 64, "%s(%d)", e->name, kind);
            if (n < 16) names[n++] = line;
            at += e->len;
        }
    }
    qsort(names, n, sizeof *names, by_name);
    printf("getdents:");
    for (int i = 0; i < n; i++) printf(" %s", names[i]);
    printf("\n");
    r = syscall(SYS_getdents, listing, buf, 8);
    printf("getdents at the end, into 8 bytes: %ld; of a file: ", r);
    r = syscall(SYS_getdents, (int)fd, buf, sizeof buf);
    printf("%s\n", err(r));

    int p[2], q[2];
    pipe(p); pipe(q);
    r = syscall(SYS_readahead, (int)fd, 0L, 4096L);
    printf("readahead %s", err(r));
    r = syscall(SYS_readahead, p[0], 0L, 4096L);
    printf(", of a pipe: %s", err(r));
    r = syscall(SYS_sync);
    printf("; sync %ld", r);
    r = syscall(SYS_syncfs, (int)fd);
    printf(", syncfs %s", err(r));
    r = syscall(SYS_syncfs, -1);
    printf(", of nothing: %s\n", err(r));

    struct iovec two[2] = { { "AB", 2 }, { "CDE", 3 } };
    r = syscall(SYS_pwritev2, (int)fd, two, 2, 4L, 0L, 0);
    printf("pwritev2 at 4: %ld", r);
    char a[4] = {0}, b[8] = {0};
    struct iovec into[2] = { { a, 3 }, { b, 6 } };
    r = syscall(SYS_preadv2, (int)fd, into, 2, 2L, 0L, 0);
    printf("; preadv2 at 2: %ld \"%s\" \"%s\"", r, a, b);
    lseek(fd, 0, SEEK_SET);
    memset(a, 0, sizeof a); memset(b, 0, sizeof b);
    r = syscall(SYS_preadv2, (int)fd, into, 2, -1L, -1L, 0);
    printf("; where the file stands: %ld \"%s\" \"%s\", and it stands at %ld", r, a, b, (long)lseek(fd, 0, SEEK_CUR));
    r = syscall(SYS_preadv2, (int)fd, into, 2, 0L, 0L, 0x4000);
    printf("; with a flag there is not: %s\n", err(r));

    int in = open("made", O_RDONLY), out = open("copy", O_CREAT | O_RDWR, 0600);
    long off = 4;
    r = syscall(SYS_copy_file_range, in, &off, out, 0, 20L, 0);
    char copied[40] = {0};
    pread(out, copied, 39, 0);
    printf("copy_file_range from 4: %ld, the place then %ld, \"%s\"", r, off, copied);
    r = syscall(SYS_copy_file_range, in, 0, out, 0, 5L, 0);
    r = syscall(SYS_copy_file_range, in, 0, p[1], 0, 5L, 0);
    printf("; into a pipe: %s\n", err(r));

    write(p[1], "through the pipe", 16);
    r = syscall(SYS_tee, p[0], q[1], 7L, 0);
    char t[32] = {0};
    long got = read(q[0], t, 31);
    printf("tee %ld: \"%s\" (%ld)", r, t, got);
    int sink = open("spliced", O_CREAT | O_RDWR, 0600);
    r = syscall(SYS_splice, p[0], 0, sink, 0, 8L, 0);
    memset(t, 0, sizeof t);
    pread(sink, t, 31, 0);
    printf("; splice into a file %ld: \"%s\"", r, t);
    off = 2;
    r = syscall(SYS_splice, sink, &off, q[1], 0, 4L, 0);
    memset(t, 0, sizeof t);
    got = read(q[0], t, 31);
    printf("; out of it from 2: %ld \"%s\", the place then %ld", r, t, off);
    struct iovec v = { "vm", 2 };
    r = syscall(SYS_vmsplice, q[1], &v, 1L, 0);
    memset(t, 0, sizeof t);
    got = read(q[0], t, 31);
    printf("; vmsplice %ld: \"%s\"", r, t);
    r = syscall(SYS_splice, sink, 0, out, 0, 4L, 0);
    printf("; with no pipe: %s\n", err(r));

    long mem = syscall(SYS_memfd_create, "name", 3);
    w = write(mem, "kept in memory", 14);
    fstat(mem, &st);
    char path[64], link[64] = {0};
    snprintf(path, sizeof path, "/proc/self/fd/%ld", mem);
    readlink(path, link, 63);
    printf("memfd_create %s: %ld bytes, a file %d, named %s, closed at exec %d", err(mem), (long)st.st_size, S_ISREG(st.st_mode), link, (fcntl(mem, F_GETFD) & FD_CLOEXEC) != 0);
    r = fcntl(mem, F_ADD_SEALS, F_SEAL_WRITE | F_SEAL_GROW);
    long seals = fcntl(mem, F_GET_SEALS);
    w = write(mem, "x", 1);
    printf("; sealed %s, the seals %lx, a write then: %s", err(r), seals, err(w));
    long none = syscall(SYS_memfd_create, "x", 0x8000);
    printf("; with a flag there is not: %s\n", err(none));

    int f1 = dup(here), f2 = dup(here), f3 = dup(here);
    r = syscall(SYS_close_range, f1, f2, 4);
    printf("close_range to close at exec %s: %d %d %d", err(r), (fcntl(f1, F_GETFD) & 1), (fcntl(f2, F_GETFD) & 1), (fcntl(f3, F_GETFD) & 1));
    r = syscall(SYS_close_range, f1, f2, 0);
    long c1 = fcntl(f1, F_GETFD), c2 = fcntl(f2, F_GETFD), c3 = fcntl(f3, F_GETFD);
    printf("; closed %s: %ld %ld %ld", err(r), c1, c2, c3);
    r = syscall(SYS_close_range, f2, f1, 0);
    printf("; the last before the first: %s\n", err(r));

    symlink("made", "link");
    mkdir("sub", 0755);
    struct how h = { O_RDONLY, 0, 0 };
    r = syscall(SYS_openat2, here, "made", &h, sizeof h);
    printf("openat2 %s", err(r));
    h.resolve = 0x08;
    r = syscall(SYS_openat2, here, "sub/../made", &h, sizeof h);
    printf("; beneath, by way of ..: %s", err(r));
    r = syscall(SYS_openat2, here, "../r64m-files/made", &h, sizeof h);
    printf("; beneath, out and in again: %s", err(r));
    h.resolve = 0x04;
    r = syscall(SYS_openat2, here, "link", &h, sizeof h);
    printf("; no symlinks, of one: %s", err(r));
    h.resolve = 0;
    r = syscall(SYS_openat2, here, "made", &h, 8L);
    printf("; a size too small: %s", err(r));
    h.flags = O_RDONLY; h.mode = 0600;
    r = syscall(SYS_openat2, here, "made", &h, sizeof h);
    printf("; a mode with nothing to make: %s\n", err(r));

    r = syscall(452 /* fchmodat2 */, here, "made", 0604, 0);
    stat("made", &st);
    printf("fchmodat2 %s: mode %o", err(r), st.st_mode & 0777);
    r = syscall(452, here, "link", 0600, AT_SYMLINK_NOFOLLOW);
    printf("; of a symlink itself: %s", err(r));
    r = syscall(452, here, "made", 0600, 0x8000);
    printf("; with a flag there is not: %s\n", err(r));

    chdir("/");
    system("rm -rf /tmp/r64m-files");
    return 0;
}
