/* mmap, munmap, mprotect, mremap and brk at their edges (R142).
 *  1. What each refuses, and with which error.
 *  2. The places a mapping may be: one asked for without MAP_FIXED, MAP_32BIT,
 *     the lowest a program may have and below it, above the highest. (Whether
 *     the page below the highest is free is where the stack is, which is
 *     random on the real machine: it is not asked.)
 *  3. mprotect over a hole: the error, and what it did before the hole.
 *  4. What /proc/self/maps says of a mapping cut in three by mprotect, and of it
 *     made one again.
 *  5. brk: up, down, below where it began, and the page beyond it.
 * (mremap that is not refused: mremap.)
 * Addresses are said as offsets from a mapping the test made, or as the fixed
 * addresses it asked for. */
#define _GNU_SOURCE
#include <errno.h>
#include <setjmp.h>
#include <signal.h>
#include <stdint.h>
#include <stdio.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/syscall.h>
#include <unistd.h>

#define PAGE 4096
#define RW (PROT_READ | PROT_WRITE)
#define ANON (MAP_PRIVATE | MAP_ANONYMOUS)

/* The calls themselves: the C libraries' own wrappers differ (musl's mprotect
 * takes an address within a page for the page's, and its mmap says ENOMEM where
 * the kernel said EPERM). */
static void *m_map(void *a, size_t len, int prot, int flags, int fd, long off) { return (void *)syscall(SYS_mmap, a, len, prot, flags, fd, off); }
static long m_unmap(void *a, size_t len) { return syscall(SYS_munmap, a, len); }
static long m_protect(void *a, size_t len, int prot) { return syscall(SYS_mprotect, a, len, prot); }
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

static void maps_of(char *from, char *to) {
    FILE *f = fopen("/proc/self/maps", "r");
    char line[512];
    while (fgets(line, sizeof line, f)) {
        unsigned long a, b;
        char perms[8];
        if (sscanf(line, "%lx-%lx %7s", &a, &b, perms) != 3) continue;
        if (b <= (uintptr_t)from || a >= (uintptr_t)to) continue;
        printf("  +%ld to +%ld %s\n", (long)(a - (uintptr_t)from), (long)(b - (uintptr_t)from), perms);
    }
    fclose(f);
}

int main(void) {
    setvbuf(stdout, 0, _IONBF, 0);
    struct sigaction sa = { .sa_sigaction = on_fault, .sa_flags = SA_SIGINFO | SA_NODEFER };
    sigaction(SIGSEGV, &sa, 0);
    sigaction(SIGBUS, &sa, 0);
    char *p = m_map(0, 4 * PAGE, RW, ANON, -1, 0);

    /* 1. Refused. */
    printf("mmap of 0 bytes: %s\n", of_mmap(m_map(0, 0, RW, ANON, -1, 0)));
    printf("mmap at a place not on a page, fixed: %s\n", of_mmap(m_map(p + 1, PAGE, RW, ANON | MAP_FIXED, -1, 0)));
    printf("mmap of a file at an offset not on a page: %s\n", of_mmap(m_map(0, PAGE, PROT_READ, MAP_PRIVATE, 0, 1)));
    printf("mmap of neither private nor shared: %s\n", of_mmap(m_map(0, PAGE, RW, MAP_ANONYMOUS, -1, 0)));
    printf("mmap of 2^63 bytes: %s\n", of_mmap(m_map(0, 1ul << 63, RW, ANON, -1, 0)));
    printf("mmap of 2^47 bytes: %s\n", of_mmap(m_map(0, 1ul << 47, PROT_NONE, ANON | MAP_NORESERVE, -1, 0)));
    void *big = m_map(0, 1ul << 45, PROT_NONE, ANON | MAP_NORESERVE, -1, 0);
    printf("mmap of 2^45 bytes, none of it to be had: %s\n", of_mmap(big));
    if (big != MAP_FAILED) m_unmap(big, 1ul << 45);
    printf("mmap fixed and not over anything, over something: %s\n", of_mmap(m_map(p, PAGE, RW, ANON | MAP_FIXED_NOREPLACE, -1, 0)));
    printf("munmap at a place not on a page: %s\n", said(m_unmap(p + 1, PAGE)));
    printf("munmap of 0 bytes: %s\n", said(m_unmap(p, 0)));
    printf("munmap where nothing is: %s\n", said(m_unmap((void *)0x200000000000ul, PAGE)));
    printf("mprotect at a place not on a page: %s\n", said(m_protect(p + 1, PAGE, PROT_READ)));
    printf("mprotect where nothing is: %s\n", said(m_protect((void *)0x200000000000ul, PAGE, PROT_READ)));
    printf("mprotect with a bit that is none: %s\n", said(m_protect(p, PAGE, 0x100)));
    printf("mprotect of 0 bytes: %s\n", said(m_protect(p, 0, PROT_READ)));
    printf("mremap to 0 bytes: %s\n", of_mmap(m_remap(p, PAGE, 0, MREMAP_MAYMOVE, 0)));
    printf("mremap where nothing is: %s\n", of_mmap(m_remap((void *)0x200000000000ul, PAGE, 2 * PAGE, MREMAP_MAYMOVE, 0)));
    printf("mremap with a flag that is none: %s\n", of_mmap(m_remap(p, PAGE, PAGE, 0x100, 0)));

    /* 2. Places. */
    void *asked = (void *)0x300000000000ul;
    void *q = m_map(asked, PAGE, RW, ANON, -1, 0);
    printf("a place asked for, not fixed: %s\n", q == asked ? "given" : "not given");
    m_unmap(q, PAGE);
    q = m_map(0, PAGE, RW, ANON | MAP_32BIT, -1, 0);
    printf("MAP_32BIT: %s\n", q == MAP_FAILED ? said(-1) : (uintptr_t)q + PAGE <= 1ul << 31 ? "below 2 GB" : "above 2 GB");
    if (q != MAP_FAILED) m_unmap(q, PAGE);
    static const uintptr_t places[] = { 0, 0xf000, 0x10000, 0x7ffffffff000ul, 0x800000000000ul, 0xfffffffffffff000ul };
    for (unsigned i = 0; i < sizeof places / sizeof places[0]; i++) {
        q = m_map((void *)places[i], PAGE, RW, ANON | MAP_FIXED_NOREPLACE, -1, 0);
        printf("a page fixed at %#lx: %s", (unsigned long)places[i], of_mmap(q));
        if (q != MAP_FAILED) {
            printf(", %s", access_of(q));
            m_unmap(q, PAGE);
        }
        printf("\n");
    }
    q = m_map((void *)0x7fffffffe000ul, 2 * PAGE, RW, ANON | MAP_FIXED_NOREPLACE, -1, 0);
    printf("two pages fixed at 0x7fffffffe000: %s\n", of_mmap(q));
    if (q != MAP_FAILED) m_unmap(q, 2 * PAGE);

    /* 3. mprotect over a hole: the first page is changed, the error is ENOMEM. */
    m_unmap(p + PAGE, PAGE);
    printf("mprotect over a hole: %s; the page before it %s, the page after it %s\n", said(m_protect(p, 3 * PAGE, PROT_READ)),
           access_of(p), access_of(p + 2 * PAGE));
    printf("munmap over a hole: %s; the page after it %s\n", said(m_unmap(p, 3 * PAGE)), access_of(p + 2 * PAGE));
    m_unmap(p, 4 * PAGE);

    /* 4. /proc/self/maps of a mapping cut in three, and made one again: with a
     * page of PROT_NONE each side, that it is not one with what is beside it. */
    p = (char *)m_map(0, 5 * PAGE, PROT_NONE, ANON, -1, 0) + PAGE;
    m_protect(p, 3 * PAGE, RW);
    m_protect(p + PAGE, PAGE, PROT_READ);
    printf("cut in three:\n");
    maps_of(p, p + 3 * PAGE);
    m_protect(p + PAGE, PAGE, RW);
    printf("made one again:\n");
    maps_of(p, p + 3 * PAGE);
    m_unmap(p - PAGE, 5 * PAGE);

    /* 5. brk, by the call itself. */
    char *b0 = (char *)syscall(SYS_brk, 0);
    char *b1 = (char *)syscall(SYS_brk, b0 + 3 * PAGE + 100);
    printf("brk up by 3 pages and 100: %s, the last byte %s, the page beyond %s\n", b1 == b0 + 3 * PAGE + 100 ? "moved" : "not moved",
           access_of(b1 - 1), access_of((char *)(((uintptr_t)b1 + PAGE - 1) & ~(uintptr_t)(PAGE - 1))));
    char *b2 = (char *)syscall(SYS_brk, b0 + PAGE);
    printf("brk down to 1 page: %s, the page beyond %s\n", b2 == b0 + PAGE ? "moved" : "not moved",
           access_of((char *)(((uintptr_t)b2 + PAGE - 1) & ~(uintptr_t)(PAGE - 1))));
    char *b3 = (char *)syscall(SYS_brk, 0x1000);
    printf("brk below where it began: %s\n", b3 == b2 ? "stays" : "moved");
    q = m_map((void *)(((uintptr_t)b2 + 8 * PAGE) & ~(uintptr_t)(PAGE - 1)), PAGE, RW, ANON | MAP_FIXED_NOREPLACE, -1, 0);
    char *b4 = (char *)syscall(SYS_brk, b2 + 16 * PAGE);
    printf("brk up over a mapping: %s\n", q == MAP_FAILED ? "no mapping made" : b4 == b2 ? "stays" : "moved");
    syscall(SYS_brk, b0);
    return 0;
}
