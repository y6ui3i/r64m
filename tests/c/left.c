/* The calls that were left after R137, each as a system call: landlock (a ruleset
 * made, a rule added, the process restricted to reading under one directory, and
 * what it may then open); memfd_secret (made, given a size, mapped, written and
 * read); remap_file_pages (two pages of a shared mapping of a file swapped);
 * process_mrelease (of a process that is not dying); and what a container refuses
 * or has not: the new calls of mounting, the calls of files and modules that
 * x86-64 alone still has, pidfd_getfd, process_madvise, set_mempolicy_home_node,
 * and the four that are not there. */
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/prctl.h>
#include <sys/stat.h>
#include <sys/syscall.h>
#include <sys/wait.h>
#include <unistd.h>

static const char *err(long r) {
    if (r >= 0) return "ok";
    switch (errno) {
    case EPERM: return "EPERM"; case EINVAL: return "EINVAL"; case ENOSYS: return "ENOSYS"; case EACCES: return "EACCES";
    case EFAULT: return "EFAULT"; case EBADF: return "EBADF"; case ENOENT: return "ENOENT"; case EOPNOTSUPP: return "EOPNOTSUPP";
    case ESRCH: return "ESRCH"; case ENOMEM: return "ENOMEM"; case E2BIG: return "E2BIG"; default: return "another error";
    }
}

struct ruleset_attr { uint64_t handled_access_fs; };
struct __attribute__((packed)) path_beneath { uint64_t allowed_access; int32_t parent_fd; };

int main(void) {
    setvbuf(stdout, 0, _IONBF, 0);
    system("rm -rf /tmp/r64m-left");
    mkdir("/tmp/r64m-left", 0755);
    int f = open("/tmp/r64m-left/inside", O_CREAT | O_WRONLY, 0644);
    write(f, "inside", 6);
    close(f);

    /* Landlock: reading a file (bit 2) and reading a directory (bit 3) are handled,
     * and allowed under /tmp/r64m-left alone. */
    long abi = syscall(444, 0, 0, 1 /* LANDLOCK_CREATE_RULESET_VERSION */);
    printf("landlock's version: some %d", abi >= 1);
    struct ruleset_attr ra = { (1 << 2) | (1 << 3) };
    long rs = syscall(444, &ra, sizeof ra, 0);
    printf("; a ruleset %s", err(rs));
    struct path_beneath pb = { (1 << 2) | (1 << 3), open("/tmp/r64m-left", O_PATH) };
    long r = syscall(445, (int)rs, 1 /* PATH_BENEATH */, &pb, 0);
    printf("; a rule %s", err(r));
    r = syscall(445, (int)rs, 9, &pb, 0);
    printf("; a rule of a kind there is not: %s", err(r));
    r = syscall(446, (int)rs, 0);
    printf("; restricted without no_new_privs: %s\n", err(r));
    pid_t child = fork();
    if (child == 0) {
        prctl(PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0);
        r = syscall(446, (int)rs, 0);
        int in = open("/tmp/r64m-left/inside", O_RDONLY);
        char got[8] = {0};
        read(in, got, 6);
        int out = open("/etc/hostname", O_RDONLY);
        int e = errno;
        int w = open("/tmp/r64m-left/new", O_CREAT | O_WRONLY, 0644);
        printf("restricted: %s; reads under its directory: \"%s\"; reads elsewhere: %s; writes (not handled): %s\n", err(r), got, out < 0 && e == EACCES ? "EACCES" : out < 0 ? "another error" : "ok", err(w));
        _exit(0);
    }
    waitpid(child, 0, 0);

    long sec = syscall(447, 0);
    if (sec >= 0) {
        long t = ftruncate((int)sec, 4096);
        char *m = mmap(0, 4096, PROT_READ | PROT_WRITE, MAP_SHARED, (int)sec, 0);
        if (m != MAP_FAILED) strcpy(m, "a secret");
        printf("memfd_secret ok: a size %s, mapped %s, \"%s\"", err(t), m == MAP_FAILED ? "no" : "yes", m == MAP_FAILED ? "" : m);
        long more = syscall(447, 0x8000);
        printf("; with a flag there is not: %s\n", err(more));
    } else {
        printf("memfd_secret: %s\n", err(sec));
    }

    int file = open("/tmp/r64m-left/pages", O_CREAT | O_RDWR, 0644);
    char page[4096];
    for (int i = 0; i < 3; i++) { memset(page, 'A' + i, sizeof page); write(file, page, sizeof page); }
    char *m = mmap(0, 3 * 4096, PROT_READ | PROT_WRITE, MAP_SHARED, file, 0);
    r = syscall(SYS_remap_file_pages, m, 4096L, 0, 2L, 0);
    printf("remap_file_pages of the first page to the file's third: %s, the three now %c%c%c", err(r), m[0], m[4096], m[8192]);
    char *priv = mmap(0, 4096, PROT_READ, MAP_PRIVATE, file, 0);
    r = syscall(SYS_remap_file_pages, priv, 4096L, 0, 1L, 0);
    printf("; of a private mapping: %s", err(r));
    r = syscall(SYS_remap_file_pages, m + 1, 4096L, 0, 1L, 0);
    printf("; from inside a page: %s\n", err(r));

    long me = syscall(SYS_pidfd_open, getpid(), 0);
    r = syscall(448, (int)me, 0);
    printf("process_mrelease of one that is not dying: %s", err(r));
    r = syscall(448, -1, 0);
    printf("; of nothing: %s\n", err(r));

    char z[64];
    memset(z, 0, sizeof z);
    printf("refused: open_tree %s, move_mount %s, fsopen %s, fsconfig %s, fsmount %s, fspick %s, mount_setattr %s\n",
           err(syscall(428, -100, "/", 0)), err(syscall(429, -1, "", -1, "", 0)), err(syscall(430, "tmpfs", 0)), err(syscall(431, -1, 0, 0, 0, 0)),
           err(syscall(432, -1, 0, 0)), err(syscall(433, -100, "/", 0)), err(syscall(442, -100, "/", 0, z, 32L)));
    printf("refused: pidfd_getfd %s, process_madvise %s, set_mempolicy_home_node %s\n", err(syscall(438, (int)me, 0, 0)), err(syscall(440, (int)me, z, 1L, 8, 0)), err(syscall(450, m, 4096L, 0, 0)));
    printf("refused: uselib %s, ustat %s, sysfs %s, _sysctl %s, create_module %s, get_kernel_syms %s, query_module %s\n", err(syscall(134, "/none")), err(syscall(136, 0, z)), err(syscall(139, 3)),
           err(syscall(156, z)), err(syscall(174, "x", 0L)), err(syscall(177, 0)), err(syscall(178, "x", 0, 0, 0L, 0)));
    printf("refused: nfsservctl %s, getpmsg %s, putpmsg %s, afs_syscall %s, tuxcall %s, security %s, vserver %s\n", err(syscall(180)), err(syscall(181)), err(syscall(182)), err(syscall(183)),
           err(syscall(184)), err(syscall(185)), err(syscall(236)));
    printf("not there: set_thread_area %s, get_thread_area %s, epoll_ctl_old %s, epoll_wait_old %s\n", err(syscall(205, z)), err(syscall(211, z)), err(syscall(214)), err(syscall(215)));
    system("rm -rf /tmp/r64m-left");
    return 0;
}
