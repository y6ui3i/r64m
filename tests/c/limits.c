/* Limits of resources (R158): RLIMIT_AS and what mmap may map; RLIMIT_DATA and
 * the break (brk, sbrk) and private writable mappings; RLIMIT_FSIZE and a write
 * past it; RLIMIT_NOFILE and open; RLIMIT_STACK read; prlimit of one's own; a
 * soft limit above the hard. Sizes are said as whether a call was refused, not
 * as what the machine has. */
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <signal.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <sys/mman.h>
#include <sys/resource.h>
#include <sys/syscall.h>
#include <sys/wait.h>
#include <unistd.h>

#define MB (1ul << 20)

static void say(const char *what, long r) {
    if (r < 0) printf("%s: errno %d\n", what, errno);
    else printf("%s: %ld\n", what, r);
}

static const char *mapped(size_t len, int prot, int flags) {
    void *p = mmap(0, len, prot, flags, -1, 0);
    if (p == MAP_FAILED) return errno == ENOMEM ? "ENOMEM" : "another error";
    munmap(p, len);
    return "mapped";
}

static volatile int xfsz;
static void on_xfsz(int s) { xfsz++; }

int main(void) {
    setvbuf(stdout, 0, _IONBF, 0);
    int status;

    /* RLIMIT_AS, in a child: the limit is what is mapped now and 64 MB more. */
    pid_t child = fork();
    if (child == 0) {
        FILE *f = fopen("/proc/self/statm", "r");
        unsigned long pages = 0;
        fscanf(f, "%lu", &pages);
        fclose(f);
        struct rlimit as = { pages * 4096 + 64 * MB, pages * 4096 + 64 * MB };
        printf("RLIMIT_AS set: %d\n", setrlimit(RLIMIT_AS, &as));
        printf("  mmap of 16 MB: %s\n", mapped(16 * MB, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS));
        printf("  mmap of 256 MB: %s\n", mapped(256 * MB, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS));
        printf("  mmap of 256 MB, PROT_NONE: %s\n", mapped(256 * MB, PROT_NONE, MAP_PRIVATE | MAP_ANONYMOUS | MAP_NORESERVE));
        void *big = malloc(512 * MB);
        printf("  malloc of 512 MB: %s\n", big ? "given" : "refused");
        fflush(stdout);
        _exit(0);
    }
    waitpid(child, &status, 0);

    /* RLIMIT_DATA, in a child: the break and private writable mappings. */
    child = fork();
    if (child == 0) {
        struct rlimit data = { 32 * MB, 32 * MB };
        printf("RLIMIT_DATA set: %d\n", setrlimit(RLIMIT_DATA, &data));
        char *b0 = (char *)syscall(SYS_brk, 0);
        char *b1 = (char *)syscall(SYS_brk, b0 + 4 * MB);
        printf("  brk up 4 MB: %s\n", b1 == b0 + 4 * MB ? "moved" : "stays");
        char *b2 = (char *)syscall(SYS_brk, b0 + 64 * MB);
        printf("  brk up 64 MB: %s\n", b2 == b0 + 64 * MB ? "moved" : "stays");
        syscall(SYS_brk, b0);
        printf("  mmap of 64 MB, private and writable: %s\n", mapped(64 * MB, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS));
        printf("  mmap of 64 MB, read only: %s\n", mapped(64 * MB, PROT_READ, MAP_PRIVATE | MAP_ANONYMOUS));
        printf("  mmap of 64 MB, shared: %s\n", mapped(64 * MB, PROT_READ | PROT_WRITE, MAP_SHARED | MAP_ANONYMOUS));
        fflush(stdout);
        _exit(0);
    }
    waitpid(child, &status, 0);

    /* RLIMIT_FSIZE. */
    child = fork();
    if (child == 0) {
        struct rlimit fs = { 4096, 4096 };
        setrlimit(RLIMIT_FSIZE, &fs);
        signal(SIGXFSZ, on_xfsz);
        char name[] = "/tmp/r64m-limits-XXXXXX";
        int fd = mkstemp(name);
        unlink(name);
        static char block[8192];
        long r = write(fd, block, 8192);
        printf("RLIMIT_FSIZE of 4096, a write of 8192: %ld, SIGXFSZ %d\n", r, xfsz);
        r = write(fd, block, 10);
        printf("  another write: %s, SIGXFSZ %d\n", r < 0 && errno == EFBIG ? "EFBIG" : "written", xfsz);
        fflush(stdout);
        signal(SIGXFSZ, SIG_DFL);
        write(fd, block, 10);
        _exit(0);
    }
    waitpid(child, &status, 0);
    printf("  and with SIGXFSZ's default: killed by %d\n", WIFSIGNALED(status) ? WTERMSIG(status) : 0);

    /* RLIMIT_NOFILE. */
    child = fork();
    if (child == 0) {
        struct rlimit nf = { 16, 16 };
        setrlimit(RLIMIT_NOFILE, &nf);
        int last = -1, n = 0;
        for (;;) {
            int fd = open("/dev/null", O_RDONLY);
            if (fd < 0) break;
            last = fd;
            n++;
        }
        printf("RLIMIT_NOFILE of 16: the last descriptor %d, then %s\n", last, errno == EMFILE ? "EMFILE" : "another error");
        fflush(stdout);
        _exit(0);
    }
    waitpid(child, &status, 0);

    /* RLIMIT_STACK, prlimit, and what is refused. */
    /* (Its value is whoever started the process's: GitHub's runner's is not 8 MB.) */
    struct rlimit st;
    printf("RLIMIT_STACK read: %d", getrlimit(RLIMIT_STACK, &st));
    printf(", soft no more than hard %d\n", st.rlim_cur <= st.rlim_max);
    struct rlimit old, nw = { 1000, 2000 };
    say("prlimit of its own RLIMIT_NOFILE", prlimit(0, RLIMIT_NOFILE, 0, &old));
    printf("  soft no more than hard: %d\n", old.rlim_cur <= old.rlim_max);
    struct rlimit bad = { 3000, 2000 };
    say("setrlimit with soft above hard", setrlimit(RLIMIT_NOFILE, &bad));
    say("setrlimit of a limit that is none", setrlimit(99, &nw));
    return 0;
}
