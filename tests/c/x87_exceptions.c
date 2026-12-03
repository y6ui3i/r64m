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


    /* More flags, each from nothing (R166): the six, SF (0x40) and C1 (0x200). */
    volatile long double huge = 1e4900L, small = 1e-4900L, minus = -1, inf = 1.0L / 0.0L;
    long double out;
    asm volatile("fnclex");
    out = huge * huge;
    printf("x87 overflow: %#x\n", fsw() & 0x7f);
    asm volatile("fnclex");
    out = small * small;
    printf("x87 underflow: %#x\n", fsw() & 0x7f);
    asm volatile("fnclex");
    asm volatile("fldt %1; fsqrt; fstpt %0" : "=m"(out) : "m"(minus));
    printf("x87 square root of -1: %#x\n", fsw() & 0x7f);
    asm volatile("fnclex");
    out = inf - inf;
    printf("x87 infinity less infinity: %#x\n", fsw() & 0x7f);
    asm volatile("fnclex");
    unsigned short sw;
    asm volatile("fninit; fadd %%st(1), %%st; fnstsw %0; fninit" : "=m"(sw));
    printf("x87 a register read empty: %#x, C1 %d\n", sw & 0x7f, (sw & 0x200) != 0);
    asm volatile("fninit; fld1; fld1; fld1; fld1; fld1; fld1; fld1; fld1; fld1; fnstsw %0; fninit" : "=m"(sw));
    printf("x87 a ninth pushed: %#x, C1 %d\n", sw & 0x7f, (sw & 0x200) != 0);
    int i32;
    volatile long double toolarge = 1e20L;
    asm volatile("fnclex; fldt %1; fistpl %0" : "=m"(i32) : "m"(toolarge));
    printf("x87 FIST of 1e20 to 32 bits: %#x, it wrote %#x\n", fsw() & 0x7f, (unsigned)i32);
    volatile long double third = one / three;
    asm volatile("fnclex; fldt %1; fistpl %0" : "=m"(i32) : "m"(third));
    printf("x87 FIST of 1/3: %#x, it wrote %d\n", fsw() & 0x7f, i32);
    volatile long double qnan = __builtin_nanl("");
    asm volatile("fnclex; fldt %1; fldt %1; fcompp; fnstsw %0" : "=m"(sw) : "m"(qnan));
    printf("x87 FCOM of a quiet NaN: %#x, unordered %d\n", sw & 0x7f, (sw & 0x4500) == 0x4500);
    asm volatile("fnclex; fldt %1; fldt %1; fucompp; fnstsw %0" : "=m"(sw) : "m"(qnan));
    printf("x87 FUCOM of a quiet NaN: %#x, unordered %d\n", sw & 0x7f, (sw & 0x4500) == 0x4500);
    double d;
    asm volatile("fnclex; fldt %1; fstpl %0" : "=m"(d) : "m"(huge));
    printf("x87 FST of 1e4900 to a double: %#x\n", fsw() & 0x7f);
    asm volatile("fnclex; fldt %1; fstpl %0" : "=m"(d) : "m"(third));
    printf("x87 FST of 1/3 to a double: %#x\n", fsw() & 0x7f);
    out = one / three;
    asm volatile("fnclex");
    printf("FNCLEX: %#x\n", fsw() & 0xff);
    (void)out;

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
