/* Extended attributes, by all twelve of their calls (set, get, list and remove; of
 * a path, of a link itself, of a descriptor), and inotify: what is told of a
 * directory when files in it are made, written, renamed and removed, and when the
 * watch itself is taken away. In a directory of its own under /tmp. */
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/inotify.h>
#include <sys/stat.h>
#include <sys/syscall.h>
#include <unistd.h>

static const char *err(long r) {
    if (r >= 0) return "ok";
    switch (errno) {
    case ENODATA: return "ENODATA"; case EEXIST: return "EEXIST"; case ERANGE: return "ERANGE"; case EPERM: return "EPERM";
    case ENOTSUP: return "ENOTSUP"; case EINVAL: return "EINVAL"; case EBADF: return "EBADF"; case ENOENT: return "ENOENT";
    case EAGAIN: return "EAGAIN"; default: return "another error";
    }
}

/* The names in a list of attributes, in their order, apart from the system's own. */
static void names(const char *what, const char *list, long len) {
    printf("%s:", what);
    for (long at = 0; at < len; at += strlen(list + at) + 1)
        if (strncmp(list + at, "user.", 5) == 0) printf(" %s", list + at);
    printf("\n");
}

int main(void) {
    setvbuf(stdout, 0, _IONBF, 0);
    system("rm -rf /tmp/r64m-watch");
    if (mkdir("/tmp/r64m-watch", 0755) || chdir("/tmp/r64m-watch")) { perror("mkdir"); return 1; }
    int fd = open("file", O_CREAT | O_RDWR, 0644);
    symlink("file", "link");
    char v[64], list[256];

    long r = syscall(SYS_setxattr, "file", "user.one", "first", 5L, 0);
    printf("setxattr %s", err(r));
    r = syscall(SYS_setxattr, "file", "user.one", "again", 5L, 1 /* XATTR_CREATE */);
    printf("; to make what is there: %s", err(r));
    r = syscall(SYS_setxattr, "file", "user.two", "x", 1L, 2 /* XATTR_REPLACE */);
    printf("; to replace what is not: %s", err(r));
    r = syscall(SYS_fsetxattr, fd, "user.two", "second value", 12L, 0);
    printf("; fsetxattr %s", err(r));
    r = syscall(SYS_lsetxattr, "link", "user.three", "x", 1L, 0);
    printf("; of a link itself: %s\n", err(r));

    memset(v, 0, sizeof v);
    r = syscall(SYS_getxattr, "link", "user.one", v, sizeof v);
    printf("getxattr through the link %ld \"%s\"", r, v);
    r = syscall(SYS_getxattr, "file", "user.two", 0, 0L);
    printf("; how long the second is: %ld", r);
    r = syscall(SYS_getxattr, "file", "user.two", v, 3L);
    printf("; into too little: %s", err(r));
    memset(v, 0, sizeof v);
    r = syscall(SYS_fgetxattr, fd, "user.two", v, sizeof v);
    printf("; fgetxattr %ld \"%s\"", r, v);
    r = syscall(SYS_lgetxattr, "link", "user.one", v, sizeof v);
    printf("; of the link itself: %s", err(r));
    r = syscall(SYS_getxattr, "file", "user.none", v, sizeof v);
    printf("; of none: %s\n", err(r));

    r = syscall(SYS_listxattr, "file", list, sizeof list);
    names("listxattr", list, r);
    r = syscall(SYS_flistxattr, fd, list, sizeof list);
    names("flistxattr", list, r);
    r = syscall(SYS_llistxattr, "link", list, sizeof list);
    names("llistxattr of the link", list, r);
    r = syscall(SYS_listxattr, "file", list, 3L);
    printf("listxattr into too little: %s\n", err(r));

    r = syscall(SYS_removexattr, "file", "user.one");
    printf("removexattr %s", err(r));
    r = syscall(SYS_removexattr, "file", "user.one");
    printf(", again: %s", err(r));
    r = syscall(SYS_fremovexattr, fd, "user.two");
    printf("; fremovexattr %s", err(r));
    r = syscall(SYS_lremovexattr, "link", "user.three");
    printf("; of the link itself: %s", err(r));
    r = syscall(SYS_listxattr, "file", list, sizeof list);
    names("; left", list, r);

    long old = syscall(SYS_inotify_init);
    long in = syscall(SYS_inotify_init1, IN_NONBLOCK | IN_CLOEXEC);
    printf("inotify_init %s, inotify_init1 %s, closed at exec %d", err(old), err(in), (fcntl(in, F_GETFD) & 1));
    long none = syscall(SYS_inotify_init1, 0x40);
    printf("; with a flag there is not: %s\n", err(none));
    long watch = syscall(SYS_inotify_add_watch, (int)in, ".", IN_CREATE | IN_DELETE | IN_MODIFY | IN_MOVED_FROM | IN_MOVED_TO | IN_CLOSE_WRITE);
    long same = syscall(SYS_inotify_add_watch, (int)in, ".", IN_CREATE);
    long bad = syscall(SYS_inotify_add_watch, (int)in, "nothing", IN_CREATE);
    printf("add_watch %s, of the same again the same number %d, of nothing: %s\n", err(watch), watch == same, err(bad));
    char buf[4096];
    r = read(in, buf, sizeof buf);
    printf("nothing has happened: %s\n", err(r));
    /* (The second add_watch replaced the mask: put back.) */
    syscall(SYS_inotify_add_watch, (int)in, ".", IN_CREATE | IN_DELETE | IN_MODIFY | IN_MOVED_FROM | IN_MOVED_TO | IN_CLOSE_WRITE);

    int made = open("new", O_CREAT | O_WRONLY, 0644);
    write(made, "x", 1);
    close(made);
    rename("new", "renamed");
    unlink("renamed");
    mkdir("dir", 0755);
    long got = read(in, buf, sizeof buf);
    unsigned moved_from = 0, moved_to = 0;
    for (long at = 0; at < got;) {
        struct inotify_event *e = (struct inotify_event *)(buf + at);
        if (e->mask & IN_MOVED_FROM) moved_from = e->cookie;
        if (e->mask & IN_MOVED_TO) moved_to = e->cookie;
        printf("  %x %s%s\n", e->mask, e->len ? e->name : "(no name)", e->wd == watch ? "" : " (of another watch)");
        at += sizeof *e + e->len;
    }
    printf("the two halves of the renaming are told as one %d\n", moved_from != 0 && moved_from == moved_to);
    r = syscall(SYS_inotify_rm_watch, (int)in, (int)watch);
    got = read(in, buf, sizeof buf);
    struct inotify_event *e = (struct inotify_event *)buf;
    printf("rm_watch %s, and told of it: %x", err(r), got > 0 ? e->mask : 0);
    r = syscall(SYS_inotify_rm_watch, (int)in, (int)watch);
    printf("; again: %s\n", err(r));

    chdir("/");
    system("rm -rf /tmp/r64m-watch");
    return 0;
}
