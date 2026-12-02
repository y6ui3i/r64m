/* Who a process is, and what it may do: setreuid and setregid, setfsuid and
 * setfsgid (which answer with what was there before), capget and capset (the
 * capabilities read, one dropped, and that it cannot be taken back), personality,
 * and the calls that change what a process sees of the system, which a container
 * does not allow: chroot allowed and the others refused as the kernel refuses
 * them here (unshare, setns, mount, umount2). Then, as another user: what is no
 * longer allowed. Each as a system call. */
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <sched.h>
#include <stdint.h>
#include <stdio.h>
#include <string.h>
#include <sys/mount.h>
#include <sys/stat.h>
#include <sys/syscall.h>
#include <sys/wait.h>
#include <unistd.h>

static const char *err(long r) {
    if (r >= 0) return "ok";
    switch (errno) {
    case EPERM: return "EPERM"; case EINVAL: return "EINVAL"; case EACCES: return "EACCES"; case ENOENT: return "ENOENT";
    case EBADF: return "EBADF"; case ENOSYS: return "ENOSYS"; case EFAULT: return "EFAULT"; case ENOTDIR: return "ENOTDIR";
    default: return "another error";
    }
}

struct cap_header { uint32_t version; int pid; };
struct cap_data { uint32_t effective, permitted, inheritable; };

int main(void) {
    setvbuf(stdout, 0, _IONBF, 0);
    printf("uid %d, euid %d, gid %d, egid %d\n", (int)getuid(), (int)geteuid(), (int)getgid(), (int)getegid());

    struct cap_header h = { 0, 0 };
    struct cap_data d[2];
    long r = syscall(SYS_capget, &h, 0);
    printf("capget with no version: %s, and the kernel's version is told %x\n", err(r), h.version);
    h.version = 0x20080522; h.pid = 0;
    memset(d, 0, sizeof d);
    r = syscall(SYS_capget, &h, d);
    /* CAP_CHOWN is bit 0, CAP_KILL 5, CAP_SYS_ADMIN 21, CAP_SYS_TIME 25. */
    printf("capget %s: may chown %d, kill %d, be the system's administrator %d, set the clock %d\n", err(r), d[0].effective & 1, d[0].effective >> 5 & 1, d[0].effective >> 21 & 1, d[0].effective >> 25 & 1);

    r = syscall(SYS_personality, 0xffffffffUL);
    printf("personality asked: %lx", r);
    r = syscall(SYS_personality, 0x0040000UL);
    long now = syscall(SYS_personality, 0xffffffffUL);
    printf("; set to one without the random layout: it was %lx, and is %lx\n", r, now);
    syscall(SYS_personality, 0UL);

    r = syscall(SYS_unshare, CLONE_NEWNS);
    printf("unshare of the mounts: %s", err(r));
    r = syscall(SYS_unshare, 0);
    printf("; of nothing: %s", err(r));
    r = syscall(SYS_unshare, 0x10);
    printf("; of what cannot be: %s\n", err(r));
    int self = open("/proc/self/ns/uts", O_RDONLY);
    r = syscall(SYS_setns, self, 0);
    printf("setns to its own: %s", err(r));
    r = syscall(SYS_setns, -1, 0);
    printf("; to nothing: %s\n", err(r));
    mkdir("/tmp/r64m-mnt", 0755);
    r = syscall(SYS_mount, "none", "/tmp/r64m-mnt", "tmpfs", 0L, 0);
    printf("mount: %s", err(r));
    r = syscall(SYS_umount2, "/tmp/r64m-mnt", 0);
    printf("; umount2 of what is not mounted: %s", err(r));
    r = syscall(SYS_umount2, "/tmp/r64m-none", 0);
    printf("; of nothing: %s\n", err(r));
    rmdir("/tmp/r64m-mnt");

    /* In a child, so that what is given up is the child's alone. */
    if (fork() == 0) {
        long was = syscall(SYS_setfsuid, 1000);
        long then = syscall(SYS_setfsuid, -1);
        printf("setfsuid: it was %ld, and then %ld", was, then);
        was = syscall(SYS_setfsgid, 1000);
        then = syscall(SYS_setfsgid, -1);
        printf("; setfsgid: it was %ld, and then %ld\n", was, then);
        syscall(SYS_setfsuid, 0);
        syscall(SYS_setfsgid, 0);

        d[0].effective &= ~1u;
        r = syscall(SYS_capset, &h, d);
        struct cap_data again[2];
        syscall(SYS_capget, &h, again);
        printf("capset without chown: %s, and then %d (permitted still %d)", err(r), again[0].effective & 1, again[0].permitted & 1);
        d[0].permitted &= ~1u;
        r = syscall(SYS_capset, &h, d);
        d[0].permitted |= 1; d[0].effective |= 1;
        long back = syscall(SYS_capset, &h, d);
        printf("; given up for good: %s, and taken back: %s\n", err(r), err(back));

        r = syscall(SYS_chroot, "/tmp");
        printf("chroot: %s", err(r));
        r = syscall(SYS_chroot, "/none");
        printf("; to nothing: %s\n", err(r));

        r = syscall(SYS_setregid, 1000, 2000);
        printf("setregid: %s, gid %d, egid %d", err(r), (int)getgid(), (int)getegid());
        r = syscall(SYS_setreuid, 1000, 2000);
        printf("; setreuid: %s, uid %d, euid %d", err(r), (int)getuid(), (int)geteuid());
        r = syscall(SYS_setreuid, 0, -1);
        printf("; back to root: %s", err(r));
        r = syscall(SYS_setreuid, -1, 1000);
        printf("; the effective to the real: %s, euid %d\n", err(r), (int)geteuid());
        syscall(SYS_capget, &h, again);
        r = syscall(SYS_chroot, "/tmp");
        printf("as another user: capabilities %x, chroot: %s, setregid to root: ", again[0].effective, err(r));
        r = syscall(SYS_setregid, 0, 0);
        printf("%s\n", err(r));
        _exit(0);
    }
    wait(0);
    return 0;
}
