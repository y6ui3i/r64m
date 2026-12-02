/* Faults, and what a handler of SIGSEGV is told of each (R142).
 *  1. A read, a write and a call where each may not be: nothing mapped,
 *     PROT_NONE, read only, not to be run. Each line says the signal, si_code
 *     and si_addr as an offset from the first of three pages.
 *  2. Loads and stores of 2, 4, 8, 16 and 32 bytes that lie half on a page that
 *     may be had and half on one that may not: where the fault is, and how many
 *     of the bytes on the first page were written.
 *  3. A handler that opens the page and returns: the store is done again, and
 *     done whole. (Addresses no program may have: far_addresses.)
 * Each access is made 300 times where it may be before it is made where it may
 * not, so that a translation of it is what meets the fault. */
#define _GNU_SOURCE
#include <setjmp.h>
#include <signal.h>
#include <stdint.h>
#include <stdio.h>
#include <string.h>
#include <sys/mman.h>
#include <unistd.h>

#define PAGE 4096

static sigjmp_buf back;
static volatile int got, code;
static char *volatile addr;
static char *base;

static void on_fault(int s, siginfo_t *i, void *u) {
    got = s;
    code = i->si_code;
    addr = i->si_addr;
    siglongjmp(back, 1);
}

/* Runs `f(p)` 300 times at `good`, then once at `bad`, and says what came of it. */
static void attempt(const char *what, void (*f)(char *), char *good, char *bad) {
    for (int n = 0; n < 300; n++) f(good);
    got = 0;
    if (sigsetjmp(back, 1) == 0) {
        f(bad);
        printf("%s: no fault\n", what);
        return;
    }
    if (addr == 0 || (uintptr_t)(addr - base) > 16 * PAGE)
        printf("%s: signal %d, code %d, at %#lx\n", what, got, code, (unsigned long)(uintptr_t)addr);
    else
        printf("%s: signal %d, code %d, at +%ld\n", what, got, code, (long)(addr - base));
}

static volatile long sink;
static void read8(char *p) { sink = *(volatile long *)p; }
static void write8(char *p) { *(volatile long *)p = 7; }
static void call(char *p) { ((void (*)(void))p)(); }

static void st2(char *p) { asm volatile("movw $-1, (%0)" ::"r"(p) : "memory"); }
static void st4(char *p) { asm volatile("movl $-1, (%0)" ::"r"(p) : "memory"); }
static void st8(char *p) { asm volatile("movq $-1, (%0)" ::"r"(p) : "memory"); }
static unsigned char ones[32] __attribute__((aligned(32)));
static void st16(char *p) { asm volatile("movdqu (%1), %%xmm0; movdqu %%xmm0, (%0)" ::"r"(p), "r"(ones) : "xmm0", "memory"); }
static void st32(char *p) { asm volatile("vmovdqu (%1), %%ymm0; vmovdqu %%ymm0, (%0); vzeroupper" ::"r"(p), "r"(ones) : "xmm0", "memory"); }
static void ld2(char *p) { unsigned short v; asm volatile("movw (%1), %0" : "=r"(v) : "r"(p) : "memory"); sink = v; }
static void ld4(char *p) { unsigned v; asm volatile("movl (%1), %0" : "=r"(v) : "r"(p) : "memory"); sink = v; }
static void ld8(char *p) { unsigned long v; asm volatile("movq (%1), %0" : "=r"(v) : "r"(p) : "memory"); sink = v; }
static void ld16(char *p) { asm volatile("movdqu (%0), %%xmm0" ::"r"(p) : "xmm0", "memory"); }
static void ld32(char *p) { asm volatile("vmovdqu (%0), %%ymm0; vzeroupper" ::"r"(p) : "xmm0", "memory"); }

/* How many of the `n` bytes before `end` are no longer 0x11. */
static int written(char *end, int n) {
    int c = 0;
    for (int i = 1; i <= n; i++) c += (unsigned char)end[-i] != 0x11;
    return c;
}

static void crossing(int n, void (*st)(char *), void (*ld)(char *)) {
    char *edge = base + PAGE;
    char *at = edge - n / 2, *good = base + 64;
    char what[64];
    snprintf(what, sizeof what, "load of %d over the edge", n);
    attempt(what, ld, good, at);
    memset(base, 0x11, PAGE);
    snprintf(what, sizeof what, "store of %d over the edge", n);
    attempt(what, st, good, at);
    printf("  bytes of it written on the first page: %d of %d\n", written(edge, n / 2), n / 2);
}

static void on_fault_open(int s, siginfo_t *i, void *u) {
    char *page = (char *)((uintptr_t)i->si_addr & ~(uintptr_t)(PAGE - 1));
    got++;
    mprotect(page, PAGE, PROT_READ | PROT_WRITE);
}

int main(void) {
    setvbuf(stdout, 0, _IONBF, 0);
    memset(ones, 0xff, sizeof ones);
    struct sigaction sa = { .sa_sigaction = on_fault, .sa_flags = SA_SIGINFO | SA_NODEFER };
    sigaction(SIGSEGV, &sa, 0);
    sigaction(SIGBUS, &sa, 0);

    /* 1. Three pages: read and write, then one of each kind. */
    char *code = mmap(0, PAGE, PROT_READ | PROT_WRITE | PROT_EXEC, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    code[0] = (char)0xc3;
    base = mmap(0, 4 * PAGE, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    char *none = base + PAGE, *ro = base + 2 * PAGE, *gone = base + 3 * PAGE;
    mprotect(none, PAGE, PROT_NONE);
    mprotect(ro, PAGE, PROT_READ);
    munmap(gone, PAGE);
    base[0] = (char)0xc3; /* ret: a page that may be read and written but not run */
    attempt("read where nothing is", read8, base, gone);
    attempt("write where nothing is", write8, base + 8, gone);
    attempt("read of PROT_NONE", read8, base, none + 8);
    attempt("write of PROT_NONE", write8, base + 8, none + 8);
    attempt("read of read only", read8, base, ro + 16);
    printf("  (and it read: %ld)\n", sink);
    attempt("write of read only", write8, base + 8, ro + 16);
    attempt("call where nothing is", call, code, gone);
    attempt("call of what may not be run", call, code, base);
    attempt("call of PROT_NONE", call, code, none);
    attempt("call of read only", call, code, ro);
    attempt("read of address 0", read8, base, 0);

    /* 2. Over the edge between a page that may be had and one that may not. */
    for (int n = 2; n <= 32; n *= 2)
        crossing(n, n == 2 ? st2 : n == 4 ? st4 : n == 8 ? st8 : n == 16 ? st16 : st32,
                 n == 2 ? ld2 : n == 4 ? ld4 : n == 8 ? ld8 : n == 16 ? ld16 : ld32);
    mprotect(none, PAGE, PROT_READ);
    memset(base, 0x11, PAGE);
    attempt("store of 8 over the edge onto read only", st8, base + 64, base + PAGE - 4);
    printf("  bytes of it written on the first page: %d of 4\n", written(base + PAGE, 4));

    /* 3. The handler opens the page, and the store is done when it returns. */
    struct sigaction open = { .sa_sigaction = on_fault_open, .sa_flags = SA_SIGINFO };
    sigaction(SIGSEGV, &open, 0);
    mprotect(none, PAGE, PROT_READ);
    memset(base, 0x11, PAGE);
    got = 0;
    for (int n = 0; n < 300; n++) st8(base + 64);
    st8(base + PAGE - 4);
    printf("opened by the handler %d times; the store's first half %d of 4, second half %d of 4\n", got,
           written(base + PAGE, 4), (unsigned char)none[0] == 0xff && (unsigned char)none[3] == 0xff ? 4 : 0);
    mprotect(none, PAGE, PROT_NONE);
    got = 0;
    for (int n = 0; n < 1000; n++) {
        none[n] = 1;
        if (n == 500) mprotect(none, PAGE, PROT_NONE);
    }
    printf("a page closed again in the middle of a loop that writes it: opened %d times, last byte %d\n", got, none[999]);
    sigaction(SIGSEGV, &sa, 0);

    return 0;
}
