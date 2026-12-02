/* Addresses no program may have (R142): ones that are not canonical (bits 63 to
 * 47 not all the same), which the CPU refuses by a general protection fault
 * (SIGSEGV, SI_KERNEL, no address), and the last page under 2^47 and the last
 * pages of all, which are no program's (SEGV_MAPERR at the address). A page is
 * mapped at 0x10000 and something written there, so that an address whose low
 * bits are those of the page is found out if it reaches it. Each access is made
 * 300 times where it may be before it is made where it may not, so that a
 * translation of it is what meets the address. */
#define _GNU_SOURCE
#include <setjmp.h>
#include <signal.h>
#include <stdint.h>
#include <stdio.h>
#include <sys/mman.h>

#define PAGE 4096

static sigjmp_buf back;
static volatile int got, code;
static char *volatile addr;
static volatile long sink;

static void on_fault(int s, siginfo_t *i, void *u) {
    got = s;
    code = i->si_code;
    addr = i->si_addr;
    siglongjmp(back, 1);
}

static void read8(char *p) { sink = *(volatile long *)p; }
static void write8(char *p) { *(volatile long *)p = 7; }

static void attempt(const char *what, void (*f)(char *), char *good, char *bad) {
    for (int n = 0; n < 300; n++) f(good);
    if (sigsetjmp(back, 1) == 0) {
        f(bad);
        printf("%s: no fault\n", what);
        return;
    }
    printf("%s: signal %d, code %d, at %#lx\n", what, got, code, (unsigned long)(uintptr_t)addr);
}

int main(void) {
    setvbuf(stdout, 0, _IONBF, 0);
    struct sigaction sa = { .sa_sigaction = on_fault, .sa_flags = SA_SIGINFO | SA_NODEFER };
    sigaction(SIGSEGV, &sa, 0);
    sigaction(SIGBUS, &sa, 0);
    char *base = mmap(0, PAGE, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    char *low = mmap((void *)0x10000, PAGE, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED_NOREPLACE, -1, 0);
    if (low != (void *)0x10000) {
        printf("no page at 0x10000\n");
        return 1;
    }
    *(long *)low = 0x1234;
    static const uintptr_t far[] = {
        0x8000000000010000ul, 0x0100000000010000ul, 0xff00000000010000ul,
        0x0000800000010000ul, 0x00007ffffffff000ul, 0xffffffffffffe000ul,
    };
    for (unsigned i = 0; i < sizeof far / sizeof far[0]; i++) {
        char what[64];
        snprintf(what, sizeof what, "read of %#lx", (unsigned long)far[i]);
        sink = 0;
        attempt(what, read8, base, (char *)far[i]);
        if (sink == 0x1234) printf("  and it read what is at 0x10000\n");
        snprintf(what, sizeof what, "write of %#lx", (unsigned long)far[i]);
        attempt(what, write8, base + 8, (char *)far[i]);
    }
    printf("the page at 0x10000 holds %#lx %ld\n", *(long *)low, ((long *)low)[1]);
    return 0;
}
