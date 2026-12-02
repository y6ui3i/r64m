/* Calls that reach into the kernel or the machine itself. A container of Docker's
 * refuses most of them whatever they are given (bpf, perf_event_open,
 * userfaultfd, the three of io_uring, syslog, the kernel's modules, swap, reboot,
 * the kernel's keys, the machine's ports, the host's names and its time), and a
 * few it lets by (the clock's adjustment and the table of segments, to read; a
 * file's handle). What each is answered. */
#define _GNU_SOURCE
#include <errno.h>
#include <stdio.h>
#include <string.h>
#include <sys/syscall.h>
#include <unistd.h>

static const char *err(long r) {
    if (r >= 0) return "ok";
    switch (errno) {
    case EPERM: return "EPERM"; case EINVAL: return "EINVAL"; case ENOSYS: return "ENOSYS"; case EACCES: return "EACCES";
    case EFAULT: return "EFAULT"; case E2BIG: return "E2BIG"; case EBADF: return "EBADF"; case ENOENT: return "ENOENT";
    case EOPNOTSUPP: return "EOPNOTSUPP"; default: return "another error";
    }
}

int main(void) {
    setvbuf(stdout, 0, _IONBF, 0);
    char zeros[256];
    memset(zeros, 0, sizeof zeros);
    printf("bpf: %s\n", err(syscall(SYS_bpf, 0, zeros, 72L)));
    printf("perf_event_open: %s\n", err(syscall(SYS_perf_event_open, zeros, 0, -1, -1, 0L)));
    printf("userfaultfd: %s\n", err(syscall(SYS_userfaultfd, 0)));
    printf("io_uring_setup: %s\n", err(syscall(425, 4, zeros)));
    printf("io_uring_enter: %s\n", err(syscall(426, -1, 0, 0, 0, 0, 0)));
    printf("io_uring_register: %s\n", err(syscall(427, -1, 0, 0, 0)));
    printf("syslog: %s\n", err(syscall(SYS_syslog, 10, 0, 0)));
    printf("init_module: %s\n", err(syscall(SYS_init_module, zeros, 0L, "")));
    printf("delete_module: %s\n", err(syscall(SYS_delete_module, "none", 0)));
    printf("adjtimex, to read: %s\n", err(syscall(SYS_adjtimex, zeros) >= 0 ? 0 : -1));
    printf("swapon: %s\n", err(syscall(SYS_swapon, "/none", 0)));
    printf("reboot: %s\n", err(syscall(SYS_reboot, 0, 0, 0, 0)));
    printf("acct: %s\n", err(syscall(SYS_acct, 0)));
    printf("kexec_load: %s\n", err(syscall(SYS_kexec_load, 0L, 0L, 0, 0L)));
    printf("add_key: %s\n", err(syscall(SYS_add_key, "user", "r64m", "x", 1L, -1)));
    printf("keyctl: %s\n", err(syscall(SYS_keyctl, 0, 0, 0, 0, 0)));
    printf("quotactl: %s\n", err(syscall(SYS_quotactl, 0, 0, 0, 0)));
    printf("vhangup: %s\n", err(syscall(SYS_vhangup)));
    printf("iopl: %s\n", err(syscall(SYS_iopl, 3)));
    printf("ioperm: %s\n", err(syscall(SYS_ioperm, 0L, 1L, 1)));
    printf("modify_ldt, to read: %s\n", err(syscall(SYS_modify_ldt, 0, zeros, 16L)));
    printf("lookup_dcookie: %s\n", err(syscall(212, 0L, zeros, 16L)));
    printf("name_to_handle_at: %s\n", err(syscall(SYS_name_to_handle_at, -100, "/", zeros, zeros, 0)));
    printf("kcmp of itself: %s\n", err(syscall(SYS_kcmp, getpid(), getpid(), 0, 0L, 0L)));
    printf("move_pages: %s\n", err(syscall(SYS_move_pages, 0, 0L, 0, 0, 0, 0)));
    printf("migrate_pages: %s\n", err(syscall(SYS_migrate_pages, 0, 0L, 0, 0)));
    printf("fanotify_init: %s\n", err(syscall(SYS_fanotify_init, 0, 0)));
    printf("open_by_handle_at: %s\n", err(syscall(SYS_open_by_handle_at, -1, zeros, 0)));
    printf("clock_adjtime: %s\n", err(syscall(SYS_clock_adjtime, 0, zeros) >= 0 ? 0 : -1));
    printf("settimeofday: %s\n", err(syscall(SYS_settimeofday, zeros, 0)));
    printf("sethostname: %s\n", err(syscall(SYS_sethostname, "x", 1L)));
    printf("setdomainname: %s\n", err(syscall(SYS_setdomainname, "x", 1L)));
    printf("pivot_root: %s\n", err(syscall(SYS_pivot_root, "/", "/")));
    return 0;
}
