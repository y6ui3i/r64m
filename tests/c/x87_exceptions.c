/* The x87's exceptions (R163): the flags of its status word that a divide by
 * zero, an invalid operation and an inexact result raise, and an unmasked
 * divide by zero that traps at the next instruction that waits (its si_code,
 * and where it is said to be). The control and status words are set and read
 * by the instructions themselves. */
#define _GNU_SOURCE
#include <signal.h>
#include <stdint.h>
#include <stdio.h>
#include <string.h>
#include <ucontext.h>

__attribute__((unused)) static unsigned short fcw(void) { unsigned short w; asm volatile("fnstcw %0" : "=m"(w)); return w; }
__attribute__((unused)) static void set_fcw(unsigned short w) { asm volatile("fldcw %0" ::"m"(w)); }
__attribute__((unused)) static unsigned short fsw(void) { unsigned short w; asm volatile("fnstsw %0" : "=m"(w)); return w; }
__attribute__((unused)) static unsigned mxcsr(void) { unsigned m; asm volatile("stmxcsr %0" : "=m"(m)); return m; }
__attribute__((unused)) static void set_mxcsr(unsigned m) { asm volatile("ldmxcsr %0" ::"m"(m)); }

__attribute__((unused)) static void bits80(const char *what, long double x) {
    unsigned char b[16] = {0};
    memcpy(b, &x, 10);
    uint64_t mant;
    uint16_t se;
    memcpy(&mant, b, 8);
    memcpy(&se, b + 8, 2);
    printf("%s: %04x %016llx\n", what, se, (unsigned long long)mant);
}

__attribute__((unused)) static void bits64(const char *what, double x) {
    uint64_t u;
    memcpy(&u, &x, 8);
    printf("%s: %016llx\n", what, (unsigned long long)u);
}

static volatile int got, code;
static volatile uintptr_t addr;

static void on_fpe(int s, siginfo_t *i, void *u) {
    ucontext_t *uc = u;
    unsigned char *fp = (unsigned char *)uc->uc_mcontext.fpregs;
    got = s;
    code = i->si_code;
    addr = (uintptr_t)i->si_addr;
    /* All masked again, the flags cleared: the instruction is run again. */
    unsigned short cw;
    unsigned m;
    memcpy(&cw, fp, 2);
    memcpy(&m, fp + 24, 4);
    cw |= 0x3f;
    m = (m | 0x1f80) & ~0x3f;
    memcpy(fp, &cw, 2);
    memset(fp + 2, 0, 2);
    memcpy(fp + 24, &m, 4);
}

extern char x87_div_at[], x87_wait_at[];

int main(void) {
    setvbuf(stdout, 0, _IONBF, 0);
    volatile long double one = 1, three = 3;
    unsigned short cw = fcw();
    volatile long double lzero = 0, lsink;
    asm volatile("fnclex");
    lsink = one / lzero;
    printf("x87 1/0: the status word's flags %#x\n", fsw() & 0x3f);
    asm volatile("fnclex");
    lsink = lzero / lzero;
    printf("x87 0/0: %#x\n", fsw() & 0x3f);
    asm volatile("fnclex");
    lsink = one / three;
    printf("x87 1/3: %#x\n", fsw() & 0x3f);
    (void)lsink;


    struct sigaction sa = { .sa_sigaction = on_fpe, .sa_flags = SA_SIGINFO };
    sigaction(SIGFPE, &sa, 0);
    set_mxcsr(0x1f80);
    asm volatile("fnclex");
    set_fcw(cw & ~0x4);
    got = 0;
    long double lout;
    asm volatile("fld1; fldz\n.globl x87_div_at\nx87_div_at: fdivrp\n.globl x87_wait_at\nx87_wait_at: fwait; fstpt %0" : "=m"(lout)::"st");
    printf("x87 divide by zero unmasked: signal %d, FPE_FLTDIV %d, at the divide %d, at the wait %d\n", got, code == FPE_FLTDIV, addr == (uintptr_t)x87_div_at, addr == (uintptr_t)x87_wait_at);
    set_fcw(cw);
    return 0;
}
