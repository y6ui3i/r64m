/* Code a program writes and runs (R142), as a JIT does.
 *  1. Written into a page, the page made runnable (and not writable), and run;
 *     made writable again, changed, made runnable, run: the new code runs.
 *  2. Made not runnable after it ran: SIGSEGV where it is called, with what was
 *     translated of it not run; made PROT_NONE, the same.
 *  3. A page writable and runnable at once: the code changed by a store, with no
 *     mprotect between, 1000 times; the new code runs each time.
 *  4. Code that changes the instruction after it: x86 runs the changed one.
 *  5. An instruction that lies over the end of a runnable page onto one that may
 *     not be run: SIGSEGV at the second page. */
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

static void on_fault(int s, siginfo_t *i, void *u) {
    got = s;
    code = i->si_code;
    addr = i->si_addr;
    siglongjmp(back, 1);
}

/* mov eax, imm32; ret */
static void put(unsigned char *p, int value) {
    p[0] = 0xb8;
    memcpy(p + 1, &value, 4);
    p[5] = 0xc3;
}

typedef int (*fn)(void);

/* Calls `p`; says what it answered, or the fault, its offset from `base`. */
static void run(const char *what, unsigned char *base, unsigned char *p) {
    got = 0;
    if (sigsetjmp(back, 1) == 0) {
        int r = ((fn)p)();
        printf("%s: %d\n", what, r);
        return;
    }
    printf("%s: signal %d, code %d, at +%ld\n", what, got, code, (long)((unsigned char *)addr - base));
}

int main(void) {
    setvbuf(stdout, 0, _IONBF, 0);
    struct sigaction sa = { .sa_sigaction = on_fault, .sa_flags = SA_SIGINFO | SA_NODEFER };
    sigaction(SIGSEGV, &sa, 0);
    unsigned char *page = mmap(0, 2 * PAGE, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    unsigned char *at = page + 64;

    /* 1. */
    put(at, 1);
    mprotect(page, PAGE, PROT_READ | PROT_EXEC);
    long sum = 0;
    for (int n = 0; n < 1000; n++) sum += ((fn)at)();
    printf("written, made runnable, run 1000 times: %ld\n", sum);
    mprotect(page, PAGE, PROT_READ | PROT_WRITE);
    put(at, 2);
    mprotect(page, PAGE, PROT_READ | PROT_EXEC);
    sum = 0;
    for (int n = 0; n < 1000; n++) sum += ((fn)at)();
    printf("changed, made runnable again, run 1000 times: %ld\n", sum);

    /* 2. */
    mprotect(page, PAGE, PROT_READ);
    run("made read only, called", page, at);
    mprotect(page, PAGE, PROT_READ | PROT_EXEC);
    run("made runnable again, called", page, at);
    mprotect(page, PAGE, PROT_NONE);
    run("made PROT_NONE, called", page, at);
    mprotect(page, PAGE, PROT_READ | PROT_WRITE);
    run("made writable and not runnable, called", page, at);

    /* 3. */
    mprotect(page, PAGE, PROT_READ | PROT_WRITE | PROT_EXEC);
    int wrong = 0;
    for (int n = 0; n < 1000; n++) {
        put(at, n);
        if (((fn)at)() != n) wrong++;
    }
    printf("writable and runnable, changed by a store and run 1000 times: wrong %d\n", wrong);

    /* 4. mov byte [rip + 1], 5; mov eax, 1; ret: the first changes the second's
     * value to 5 before it runs. */
    static const unsigned char changes[] = { 0xc6, 0x05, 0x01, 0x00, 0x00, 0x00, 0x05, 0xb8, 0x01, 0x00, 0x00, 0x00, 0xc3 };
    unsigned char *self = page + 256;
    wrong = 0;
    int first = 0;
    for (int n = 0; n < 1000; n++) {
        memcpy(self, changes, sizeof changes);
        int r = ((fn)self)();
        if (n == 0) first = r;
        if (r != 5) wrong++;
    }
    printf("code that changes the instruction after it: %d, wrong %d of 1000\n", first, wrong);

    /* 5. mov eax, imm32 begun 2 bytes before the end of the runnable page. */
    mprotect(page + PAGE, PAGE, PROT_READ | PROT_WRITE);
    unsigned char *edge = page + PAGE - 2;
    put(edge, 9);
    run("an instruction over the end onto a page not to be run", page, edge);
    mprotect(page + PAGE, PAGE, PROT_READ | PROT_EXEC);
    run("and the second page made runnable", page, edge);
    return 0;
}
