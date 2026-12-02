/* mremap that is not refused (R142).
 *  1. Smaller where it is; larger where it is when there is room and when there
 *     is not; moved; moved to a place asked for; moved and the old left
 *     (MREMAP_DONTUNMAP); over two mappings.
 *  2. A shared page made larger and moved, after fork: what the child writes
 *     where it has it, the parent reads where it has it now. The page added is
 *     beyond the end of the shared memory, which mremap does not make longer:
 *     SIGBUS where it is written.
 *  3. A private mapping of a file moved: it reads the file still, and a page
 *     added beyond the file's end is SIGBUS.
 * Addresses are said as offsets, or by what is found at them. */
#define _GNU_SOURCE
#include <errno.h>
#include <setjmp.h>
#include <signal.h>
#include <stdint.h>
#include <stdio.h>
#include <fcntl.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/syscall.h>
#include <sys/wait.h>
#include <unistd.h>

#define PAGE 4096
#define RW (PROT_READ | PROT_WRITE)
#define ANON (MAP_PRIVATE | MAP_ANONYMOUS)

/* The calls themselves: the C libraries' own wrappers differ (musl's mprotect
 * takes an address within a page for the page's, and its mmap says ENOMEM where
 * the kernel said EPERM). */
static void *m_map(void *a, size_t len, int prot, int flags, int fd, long off) { return (void *)syscall(SYS_mmap, a, len, prot, flags, fd, off); }
static long m_unmap(void *a, size_t len) { return syscall(SYS_munmap, a, len); }
static void *m_remap(void *a, size_t old, size_t len, int flags, void *to) { return (void *)syscall(SYS_mremap, a, old, len, flags, to); }

static const char *said(long r) {
    static char text[32];
    if (r != -1) return "ok";
    snprintf(text, sizeof text, "%s", errno == EINVAL ? "EINVAL" : errno == ENOMEM ? "ENOMEM" : errno == EPERM ? "EPERM"
                                      : errno == EEXIST ? "EEXIST" : errno == EFAULT ? "EFAULT" : errno == EACCES ? "EACCES" : "other");
    if (!strcmp(text, "other")) snprintf(text, sizeof text, "errno %d", errno);
    return text;
}

static const char *of_mmap(void *p) { return said(p == MAP_FAILED ? -1 : 0); }

static sigjmp_buf back;
static void on_fault(int s, siginfo_t *i, void *u) { siglongjmp(back, s); }

/* What an access to `p` may be: "rw", "r", or "-" for none. */
static const char *access_of(volatile char *p) {
    static char text[4];
    int s;
    char v = 0;
    if ((s = sigsetjmp(back, 1)) != 0) return s == SIGSEGV ? "-" : "?";
    v = *p;
    if (sigsetjmp(back, 1) != 0) return "r";
    *p = v;
    strcpy(text, "rw");
    return text;
}

static void ended(const char *what, pid_t child) {
    int status;
    waitpid(child, &status, 0);
    if (WIFSIGNALED(status)) printf("%s: the child was killed by signal %d\n", what, WTERMSIG(status));
    else printf("%s: the child ended with %d\n", what, WEXITSTATUS(status));
}

int main(void) {
    setvbuf(stdout, 0, _IONBF, 0);
    struct sigaction sa = { .sa_sigaction = on_fault, .sa_flags = SA_SIGINFO | SA_NODEFER };
    sigaction(SIGSEGV, &sa, 0);
    sigaction(SIGBUS, &sa, 0);

    /* 1. A mapping of eight pages, the last seven given back: room to grow. */
    char *p = m_map(0, 8 * PAGE, RW, ANON, -1, 0);
    m_unmap(p + PAGE, 7 * PAGE);
    strcpy(p, "kept");
    void *q = m_remap(p, PAGE, 4 * PAGE, 0, 0);
    printf("larger where it is, with room: %s, %s, %s, the new end %s\n", of_mmap(q), q == p ? "in place" : "moved", q == MAP_FAILED ? "" : (char *)q,
           q == MAP_FAILED ? "" : access_of(p + 4 * PAGE - 1));
    q = m_remap(p, 4 * PAGE, 2 * PAGE, 0, 0);
    printf("smaller where it is: %s, %s, the page after it %s\n", of_mmap(q), q == p ? "in place" : "moved", access_of(p + 2 * PAGE));
    m_map(p + 2 * PAGE, PAGE, PROT_READ, ANON | MAP_FIXED, -1, 0);
    q = m_remap(p, 2 * PAGE, 3 * PAGE, 0, 0);
    printf("larger where it is, without room: %s\n", of_mmap(q));
    q = m_remap(p, 2 * PAGE, 3 * PAGE, MREMAP_MAYMOVE, 0);
    printf("larger, and it may move: %s, %s, %s, the old place %s\n", of_mmap(q), q == p ? "in place" : "moved", q == MAP_FAILED ? "" : (char *)q, access_of(p));
    m_unmap(p + 2 * PAGE, PAGE);
    char *there = m_map(0, 4 * PAGE, PROT_NONE, ANON, -1, 0);
    m_unmap(there, 4 * PAGE);
    char *r = m_remap(q, 3 * PAGE, 4 * PAGE, MREMAP_MAYMOVE | MREMAP_FIXED, there);
    printf("moved to a place asked for: %s, %s, %s, the old place %s\n", of_mmap(r), r == there ? "where asked" : "elsewhere",
           r == MAP_FAILED ? "" : (char *)r, access_of(q));
    q = m_remap(r, 4 * PAGE, 4 * PAGE, MREMAP_MAYMOVE | MREMAP_DONTUNMAP, 0);
    printf("moved, the old left: %s, %s, %s; the old place %s and holds \"%s\"\n", of_mmap(q), q == r ? "in place" : "moved",
           q == MAP_FAILED ? "" : (char *)q, access_of(r), access_of(r)[0] == 'r' ? r : "");
    if (q != MAP_FAILED) m_unmap(q, 4 * PAGE);
    q = m_map(r + 4 * PAGE, PAGE, PROT_READ, ANON | MAP_FIXED, -1, 0);
    printf("over two mappings: %s\n", of_mmap(m_remap(r, 5 * PAGE, 6 * PAGE, MREMAP_MAYMOVE, 0)));
    m_unmap(r, 5 * PAGE);

    /* 2. */
    long *shared = m_map(0, PAGE, RW, MAP_SHARED | MAP_ANONYMOUS, -1, 0);
    int go[2], done[2];
    pipe(go);
    pipe(done);
    pid_t child = fork();
    if (child == 0) {
        char c;
        read(go[0], &c, 1);
        *shared = 8;
        write(done[1], "x", 1);
        _exit(0);
    }
    /* Something just after it, so that it cannot grow where it is. */
    m_map(shared + PAGE / sizeof(long), PAGE, PROT_READ, ANON | MAP_FIXED_NOREPLACE, -1, 0);
    long *moved = m_remap(shared, PAGE, 3 * PAGE, MREMAP_MAYMOVE, 0);
    printf("a shared page made larger: %s\n", moved == MAP_FAILED ? "refused" : moved == shared ? "in place" : "moved");
    write(go[1], "x", 1);
    char c;
    read(done[0], &c, 1);
    ended("the child wrote where it has it", child);
    printf("  the parent reads where it has it now: %ld\n", moved == MAP_FAILED ? -1 : *moved);
    if (moved != MAP_FAILED) {
        if ((child = fork()) == 0) {
            sa.sa_handler = SIG_DFL;
            sa.sa_flags = 0;
            sigaction(SIGBUS, &sa, 0);
            moved[PAGE / sizeof(long)] = 9;
            _exit(0);
        }
        ended("the page added, written", child);
    }

    /* 3. */
    char name[] = "/tmp/r64m-mremap-XXXXXX";
    int fd = mkstemp(name);
    unlink(name);
    char text[PAGE + 10];
    memset(text, 'f', sizeof text);
    write(fd, text, sizeof text);
    char *file = m_map(0, 2 * PAGE, PROT_READ, MAP_PRIVATE, fd, 0);
    m_map(file + 2 * PAGE, PAGE, PROT_READ, ANON | MAP_FIXED_NOREPLACE, -1, 0);
    char *grown = m_remap(file, 2 * PAGE, 4 * PAGE, MREMAP_MAYMOVE, 0);
    printf("a private mapping of a file made larger: %s, %s\n", of_mmap(grown), grown == file ? "in place" : "moved");
    if (grown != MAP_FAILED) {
        printf("  it reads %c %c, and %d after the file's end", grown[0], grown[PAGE + 9], grown[PAGE + 10]);
        int s;
        if ((s = sigsetjmp(back, 1)) == 0) printf(", and the page added reads %d\n", grown[2 * PAGE + 1]);
        else printf(", and the page added is signal %d\n", s);
    }
    return 0;
}
