/* seccomp: what can be asked of it; filters refused as the kernel refuses them;
 * then, each in a child of its own (a filter is not taken back), what each action
 * does: ERRNO, TRAP (a SIGSYS that says which call, from where, of which
 * architecture), KILL_PROCESS, KILL_THREAD (alone, and among threads), LOG, TRACE
 * and USER_NOTIF with nobody to tell; which of two filters' answers stands; a
 * filter that looks at the arguments and the architecture; one that works out its
 * answer with the machine's arithmetic and its sixteen words of memory; filters
 * kept across fork and execve; one given to every thread at once (TSYNC); and
 * the strict mode, which a process already under a filter (a container's) may not
 * be put in. */
#define _GNU_SOURCE
#include <dirent.h>
#include <errno.h>
#include <pthread.h>
#include <signal.h>
#include <stddef.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/prctl.h>
#include <sys/syscall.h>
#include <sys/wait.h>
#include <unistd.h>

static const char *err(long r) {
    if (r >= 0) return "ok";
    switch (errno) {
    case EPERM: return "EPERM"; case EINVAL: return "EINVAL"; case ENOSYS: return "ENOSYS"; case EACCES: return "EACCES";
    case EFAULT: return "EFAULT"; case EOPNOTSUPP: return "EOPNOTSUPP"; case EBADF: return "EBADF"; case ENOMEM: return "ENOMEM";
    default: { static char b[24]; snprintf(b, sizeof b, "errno %d", errno); return b; }
    }
}

/* What the kernel's headers say, written here: one of the two images has none. */
struct sock_filter { unsigned short code; unsigned char jt, jf; unsigned int k; };
struct sock_fprog { unsigned short len; struct sock_filter *filter; };
struct seccomp_data { int nr; unsigned arch; unsigned long long instruction_pointer; unsigned long long args[6]; };
enum { BPF_LD = 0, BPF_LDX = 1, BPF_ST = 2, BPF_STX = 3, BPF_ALU = 4, BPF_JMP = 5, BPF_RET = 6, BPF_MISC = 7 };
enum { BPF_W = 0, BPF_H = 0x08, BPF_IMM = 0, BPF_ABS = 0x20, BPF_MEM = 0x60, BPF_LEN = 0x80 };
enum { BPF_ADD = 0, BPF_SUB = 0x10, BPF_MUL = 0x20, BPF_DIV = 0x30, BPF_OR = 0x40, BPF_AND = 0x50, BPF_LSH = 0x60, BPF_RSH = 0x70, BPF_NEG = 0x80, BPF_MOD = 0x90, BPF_XOR = 0xa0 };
enum { BPF_JA = 0, BPF_JEQ = 0x10, BPF_JGT = 0x20, BPF_JGE = 0x30, BPF_JSET = 0x40, BPF_K = 0, BPF_X = 0x08, BPF_A = 0x10, BPF_TAX = 0, BPF_TXA = 0x80 };
#define BPF_STMT(code, k) { (unsigned short)(code), 0, 0, k }
#define BPF_JUMP(code, k, jt, jf) { (unsigned short)(code), jt, jf, k }
#define SECCOMP_SET_MODE_STRICT 0
#define SECCOMP_SET_MODE_FILTER 1
#define SECCOMP_GET_ACTION_AVAIL 2
#define SECCOMP_GET_NOTIF_SIZES 3
#define SECCOMP_MODE_STRICT 1
#define SECCOMP_FILTER_FLAG_TSYNC 1u
#define SECCOMP_RET_KILL_PROCESS 0x80000000u
#define SECCOMP_RET_KILL_THREAD 0u
#define SECCOMP_RET_TRAP 0x00030000u
#define SECCOMP_RET_ERRNO 0x00050000u
#define SECCOMP_RET_USER_NOTIF 0x7fc00000u
#define SECCOMP_RET_TRACE 0x7ff00000u
#define SECCOMP_RET_LOG 0x7ffc0000u
#define SECCOMP_RET_ALLOW 0x7fff0000u
#define AUDIT_ARCH_X86_64 0xc000003eu
#define NR offsetof(struct seccomp_data, nr)
#define ARCH offsetof(struct seccomp_data, arch)
#define ARG0 offsetof(struct seccomp_data, args[0])

static long install(struct sock_filter *f, unsigned short len, unsigned flags) {
    struct sock_fprog p = { len, f };
    return syscall(SYS_seccomp, SECCOMP_SET_MODE_FILTER, flags, &p);
}

/* If the call is `nr`, answer `ret`; else let it be. */
static long only(int nr, unsigned ret, unsigned flags) {
    struct sock_filter f[] = {
        BPF_STMT(BPF_LD | BPF_W | BPF_ABS, NR),
        BPF_JUMP(BPF_JMP | BPF_JEQ | BPF_K, nr, 0, 1),
        BPF_STMT(BPF_RET | BPF_K, ret),
        BPF_STMT(BPF_RET | BPF_K, SECCOMP_RET_ALLOW),
    };
    return install(f, 4, flags);
}

static void ended(const char *what, pid_t child) {
    int st;
    waitpid(child, &st, 0);
    if (WIFSIGNALED(st)) printf("%s: ended by signal %d\n", what, WTERMSIG(st));
    else printf("%s: ended with %d\n", what, WEXITSTATUS(st));
}

static volatile int sys_code, sys_errno, sys_call, sys_addr_set;
static volatile unsigned sys_arch;
static void on_sigsys(int s, siginfo_t *info, void *ctx) {
    sys_code = info->si_code; sys_errno = info->si_errno; sys_call = info->si_syscall; sys_arch = info->si_arch; sys_addr_set = info->si_call_addr != 0;
}

static volatile int go;
static void *calls_getppid(void *a) {
    while (!go) usleep(1000);
    long r = syscall(SYS_getppid);
    return (void *)(r < 0 ? (long)errno : 0L);
}
static void *calls_and_dies(void *a) { syscall(SYS_getppid); return (void *)1L; }

int main(int argc, char **argv) {
    setvbuf(stdout, 0, _IONBF, 0);
    if (argc > 1) {
        long r = syscall(SYS_getppid);
        printf("after execve, getppid: %s\n", err(r));
        return 0;
    }
    unsigned actions[] = { SECCOMP_RET_KILL_PROCESS, SECCOMP_RET_KILL_THREAD, SECCOMP_RET_TRAP, SECCOMP_RET_ERRNO, SECCOMP_RET_USER_NOTIF, SECCOMP_RET_TRACE, SECCOMP_RET_LOG, SECCOMP_RET_ALLOW, 0x12340000 };
    printf("actions there are:");
    for (int i = 0; i < 9; i++) printf(" %x:%s", actions[i], err(syscall(SYS_seccomp, SECCOMP_GET_ACTION_AVAIL, 0, &actions[i])));
    printf("\n");
    unsigned short sizes[3] = {0};
    long r = syscall(SYS_seccomp, SECCOMP_GET_NOTIF_SIZES, 0, sizes);
    printf("sizes %s: %u %u %u\n", err(r), sizes[0], sizes[1], sizes[2]);
    printf("mode %ld; an operation there is not: %s\n", (long)prctl(PR_GET_SECCOMP), err(syscall(SYS_seccomp, 99, 0, 0)));

    struct sock_filter allow[] = { BPF_STMT(BPF_RET | BPF_K, SECCOMP_RET_ALLOW) };
    r = install(allow, 1, 0);
    printf("a filter without no_new_privs: %s\n", err(r));
    prctl(PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0);
    printf("refused: of no length %s", err(install(allow, 0, 0)));
    struct sock_filter jump_out[] = { BPF_JUMP(BPF_JMP | BPF_JA, 5, 0, 0), BPF_STMT(BPF_RET | BPF_K, SECCOMP_RET_ALLOW) };
    printf(", a jump out of it %s", err(install(jump_out, 2, 0)));
    struct sock_filter no_ret[] = { BPF_STMT(BPF_LD | BPF_W | BPF_ABS, NR) };
    printf(", not ending in a return %s", err(install(no_ret, 1, 0)));
    struct sock_filter half[] = { BPF_STMT(BPF_LD | BPF_H | BPF_ABS, NR), BPF_STMT(BPF_RET | BPF_K, SECCOMP_RET_ALLOW) };
    printf(", a load of half a word %s", err(install(half, 2, 0)));
    struct sock_filter past[] = { BPF_STMT(BPF_LD | BPF_W | BPF_ABS, 64), BPF_STMT(BPF_RET | BPF_K, SECCOMP_RET_ALLOW) };
    printf(", a load past the data %s", err(install(past, 2, 0)));
    struct sock_filter odd[] = { BPF_STMT(BPF_LD | BPF_W | BPF_ABS, 2), BPF_STMT(BPF_RET | BPF_K, SECCOMP_RET_ALLOW) };
    printf(", a load not at a multiple of four %s", err(install(odd, 2, 0)));
    struct sock_filter div0[] = { BPF_STMT(BPF_ALU | BPF_DIV | BPF_K, 0), BPF_STMT(BPF_RET | BPF_K, SECCOMP_RET_ALLOW) };
    printf(", a division by nothing %s", err(install(div0, 2, 0)));
    struct sock_filter mem[] = { BPF_STMT(BPF_LD | BPF_MEM, 16), BPF_STMT(BPF_RET | BPF_K, SECCOMP_RET_ALLOW) };
    printf(", a word of memory there is not %s", err(install(mem, 2, 0)));
    struct sock_filter mod[] = { BPF_STMT(BPF_ALU | BPF_MOD | BPF_K, 7), BPF_STMT(BPF_RET | BPF_K, SECCOMP_RET_ALLOW) };
    printf(", the remainder %s", err(install(mod, 2, 0)));
    printf(", a flag there is not %s\n", err(install(allow, 1, 1u << 20)));

    pid_t c;
    if ((c = fork()) == 0) {
        r = only(SYS_getppid, SECCOMP_RET_ERRNO | 77, 0);
        long g = syscall(SYS_getppid);
        int e = errno;
        long big = only(SYS_getuid, SECCOMP_RET_ERRNO | 9999, 0);
        long u = syscall(SYS_getuid);
        printf("ERRNO: installed %s, getppid %ld errno %d; one of 9999: %s, getuid %ld errno %d; mode now %ld\n", err(r), g, e, err(big), u, errno, (long)prctl(PR_GET_SECCOMP));
        _exit(0);
    }
    ended("ERRNO", c);

    if ((c = fork()) == 0) {
        struct sigaction sa;
        memset(&sa, 0, sizeof sa);
        sa.sa_sigaction = on_sigsys;
        sa.sa_flags = SA_SIGINFO;
        sigaction(SIGSYS, &sa, 0);
        only(SYS_getuid, SECCOMP_RET_TRAP | 0x42, 0);
        r = syscall(SYS_getuid);
        printf("TRAP: the call says %ld (its own number); the signal says code %d, data %x, call %d, architecture %x, from somewhere %d\n", r, sys_code, sys_errno, sys_call, sys_arch, sys_addr_set);
        _exit(0);
    }
    ended("TRAP", c);
    if ((c = fork()) == 0) { only(SYS_getuid, SECCOMP_RET_TRAP, 0); syscall(SYS_getuid); _exit(0); }
    ended("TRAP with no handler", c);
    if ((c = fork()) == 0) { only(SYS_getppid, SECCOMP_RET_KILL_PROCESS, 0); syscall(SYS_getppid); _exit(0); }
    ended("KILL_PROCESS", c);
    if ((c = fork()) == 0) { only(SYS_getppid, SECCOMP_RET_KILL_THREAD, 0); syscall(SYS_getppid); _exit(0); }
    ended("KILL_THREAD, the only thread", c);
    if ((c = fork()) == 0) {
        only(SYS_getppid, SECCOMP_RET_KILL_THREAD, 0);
        pthread_t t;
        pthread_create(&t, 0, calls_and_dies, 0);
        /* Not joined: one C library's join waits for ever for a thread the kernel
         * ended. Its threads are counted instead, until it is one. */
        int left = 0;
        for (int i = 0; i < 2000; i++) {
            left = 0;
            DIR *d = opendir("/proc/self/task");
            for (struct dirent *e; d && (e = readdir(d));) left += e->d_name[0] != '.';
            if (d) closedir(d);
            if (left == 1) break;
            usleep(1000);
        }
        printf("KILL_THREAD among threads: the threads left %d, and this one goes on\n", left);
        _exit(3);
    }
    ended("KILL_THREAD among threads", c);
    if ((c = fork()) == 0) {
        only(SYS_getppid, 0x12340000, 0);
        syscall(SYS_getppid);
        _exit(0);
    }
    ended("an action there is not", c);
    if ((c = fork()) == 0) {
        only(SYS_getppid, SECCOMP_RET_LOG, 0);
        long a = syscall(SYS_getppid);
        only(SYS_getuid, SECCOMP_RET_TRACE, 0);
        long b = syscall(SYS_getuid);
        int eb = errno;
        only(SYS_geteuid, SECCOMP_RET_USER_NOTIF, 0);
        long n = syscall(SYS_geteuid);
        printf("LOG lets it by %d; TRACE with no tracer: %ld errno %d; USER_NOTIF with nobody to tell: %ld errno %d\n", a > 0, b, eb, n, errno);
        _exit(0);
    }
    ended("LOG, TRACE, USER_NOTIF", c);
    if ((c = fork()) == 0) {
        struct sigaction sa;
        memset(&sa, 0, sizeof sa);
        sa.sa_sigaction = on_sigsys;
        sa.sa_flags = SA_SIGINFO;
        sigaction(SIGSYS, &sa, 0);
        only(SYS_getppid, SECCOMP_RET_ERRNO | 5, 0);
        only(SYS_getppid, SECCOMP_RET_ERRNO | 9, 0);
        long a = syscall(SYS_getppid);
        printf("two of a kind: %ld errno %d (the newer)\n", a, errno);
        only(SYS_getppid, SECCOMP_RET_TRAP, 0);
        only(SYS_getppid, SECCOMP_RET_ERRNO | 11, 0);
        sys_code = 0;
        syscall(SYS_getppid);
        printf("TRAP before ERRNO: the signal came %d\n", sys_code == 1);
        _exit(0);
    }
    ended("which stands", c);
    if ((c = fork()) == 0) {
        struct sock_filter f[] = {
            BPF_STMT(BPF_LD | BPF_W | BPF_ABS, ARCH),
            BPF_JUMP(BPF_JMP | BPF_JEQ | BPF_K, AUDIT_ARCH_X86_64, 1, 0),
            BPF_STMT(BPF_RET | BPF_K, SECCOMP_RET_ERRNO | 1),
            BPF_STMT(BPF_LD | BPF_W | BPF_ABS, NR),
            BPF_JUMP(BPF_JMP | BPF_JEQ | BPF_K, SYS_write, 0, 3),
            BPF_STMT(BPF_LD | BPF_W | BPF_ABS, ARG0),
            BPF_JUMP(BPF_JMP | BPF_JEQ | BPF_K, 2, 0, 1),
            BPF_STMT(BPF_RET | BPF_K, SECCOMP_RET_ERRNO | EBADF),
            BPF_STMT(BPF_RET | BPF_K, SECCOMP_RET_ALLOW),
        };
        r = install(f, 9, 0);
        long w = write(2, "x", 1);
        printf("by the arguments: %s; a write to 2: %s; to 1 it goes\n", err(r), err(w));
        _exit(0);
    }
    ended("by the arguments", c);
    if ((c = fork()) == 0) {
        /* For getppid: (((nr << 3) >> 1) ^ 5) - 2, then / 3, then * 7 & 63, through
         * memory and the index register, with a jump on bits and on more. (Not a
         * remainder: a filter may not have that, above.) */
        struct sock_filter f[] = {
            BPF_STMT(BPF_LD | BPF_W | BPF_ABS, NR),
            BPF_JUMP(BPF_JMP | BPF_JEQ | BPF_K, SYS_getppid, 1, 0),
            BPF_STMT(BPF_RET | BPF_K, SECCOMP_RET_ALLOW),
            BPF_STMT(BPF_ALU | BPF_LSH | BPF_K, 3),
            BPF_STMT(BPF_ALU | BPF_RSH | BPF_K, 1),
            BPF_STMT(BPF_ALU | BPF_XOR | BPF_K, 5),
            BPF_STMT(BPF_ALU | BPF_SUB | BPF_K, 2),
            BPF_STMT(BPF_ST, 3),
            BPF_STMT(BPF_LDX | BPF_W | BPF_IMM, 3),
            BPF_STMT(BPF_LD | BPF_MEM, 3),
            BPF_STMT(BPF_ALU | BPF_DIV | BPF_X, 0),
            BPF_STMT(BPF_MISC | BPF_TAX, 0),
            BPF_STMT(BPF_LD | BPF_W | BPF_IMM, 7),
            BPF_STMT(BPF_ALU | BPF_MUL | BPF_X, 0),
            BPF_STMT(BPF_ALU | BPF_AND | BPF_K, 0x3f),
            BPF_JUMP(BPF_JMP | BPF_JSET | BPF_K, 0x80000000, 3, 0),
            BPF_JUMP(BPF_JMP | BPF_JGT | BPF_K, 1000, 2, 0),
            BPF_STMT(BPF_ALU | BPF_OR | BPF_K, SECCOMP_RET_ERRNO),
            BPF_STMT(BPF_RET | BPF_A, 0),
            BPF_STMT(BPF_RET | BPF_K, SECCOMP_RET_KILL_PROCESS),
        };
        r = install(f, 20, 0);
        long g = syscall(SYS_getppid);
        int eg = errno;
        struct sock_filter g2[] = {
            BPF_STMT(BPF_LD | BPF_W | BPF_ABS, NR),
            BPF_JUMP(BPF_JMP | BPF_JEQ | BPF_K, SYS_getuid, 1, 0),
            BPF_STMT(BPF_RET | BPF_K, SECCOMP_RET_ALLOW),
            BPF_STMT(BPF_LD | BPF_W | BPF_LEN, 0),
            BPF_STMT(BPF_LDX | BPF_W | BPF_LEN, 0),
            BPF_STMT(BPF_ALU | BPF_ADD | BPF_X, 0),
            BPF_STMT(BPF_ALU | BPF_NEG, 0),
            BPF_STMT(BPF_ALU | BPF_AND | BPF_K, 0xff),
            BPF_STMT(BPF_STX, 15),
            BPF_STMT(BPF_LDX | BPF_MEM, 15),
            BPF_STMT(BPF_MISC | BPF_TXA, 0),
            BPF_JUMP(BPF_JMP | BPF_JGE | BPF_X, 0, 0, 1),
            BPF_STMT(BPF_ALU | BPF_OR | BPF_K, SECCOMP_RET_ERRNO),
            BPF_STMT(BPF_RET | BPF_A, 0),
        };
        long r2 = only(SYS_getuid, SECCOMP_RET_ALLOW, 0);
        r2 = install(g2, 14, 0);
        long u = syscall(SYS_getuid);
        printf("worked out: %s, getppid %ld errno %d; by the length: %s, getuid %ld errno %d\n", err(r), g, eg, err(r2), u, errno);
        _exit(0);
    }
    ended("worked out", c);
    if ((c = fork()) == 0) {
        only(SYS_getppid, SECCOMP_RET_ERRNO | 33, 0);
        pid_t g = fork();
        if (g == 0) { long a = syscall(SYS_getppid); printf("a child of the filtered: %ld errno %d\n", a, errno); _exit(0); }
        waitpid(g, 0, 0);
        char *args[] = { argv[0], "after", 0 };
        execv(argv[0], args);
        _exit(9);
    }
    ended("across fork and execve", c);
    if ((c = fork()) == 0) {
        pthread_t t;
        void *v;
        pthread_create(&t, 0, calls_getppid, 0);
        usleep(10000);
        r = only(SYS_getppid, SECCOMP_RET_ERRNO | 44, SECCOMP_FILTER_FLAG_TSYNC);
        go = 1;
        pthread_join(t, &v);
        printf("TSYNC: %ld; the other thread's getppid had errno %ld\n", r, (long)v);
        _exit(0);
    }
    ended("TSYNC", c);
    if ((c = fork()) == 0) {
        r = prctl(PR_SET_SECCOMP, SECCOMP_MODE_STRICT);
        printf("strict, in a container: %s\n", err(r));
        r = syscall(SYS_seccomp, SECCOMP_SET_MODE_STRICT, 1, 0);
        printf("strict with a flag: %s\n", err(r));
        _exit(0);
    }
    ended("strict", c);
    return 0;
}
