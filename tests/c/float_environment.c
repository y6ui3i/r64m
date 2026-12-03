/* The floating-point environment (R163): long double's bits, the x87's
 * precision control, the rounding mode of the x87 and of SSE, the flags SSE
 * raises, an unmasked exception of SSE that traps at its instruction (its
 * si_code and address, and its result not written), MXCSR's DAZ and FTZ, and
 * what each starts as. (The x87's flags and traps: x87_exceptions.) The control words are set and read by the instructions
 * themselves, not the C library's (which differ), and values are said by their
 * bits. */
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

extern char sse_div_at[], sse_mul_at[], sse_sqrt_at[];

int main(void) {
    setvbuf(stdout, 0, _IONBF, 0);
    printf("at the start: x87 control %#x, MXCSR %#x\n", fcw(), mxcsr());

    volatile long double one = 1, three = 3;
    volatile double done = 1, dthree = 3;
    bits80("1/3 as long double", one / three);
    bits80("2/3 as long double", (one + one) / three);

    /* Precision control: single, then double, then extended. */
    unsigned short cw = fcw();
    set_fcw((cw & ~0x300) | 0x000);
    bits80("1/3 with the x87 at 24 bits", one / three);
    set_fcw((cw & ~0x300) | 0x200);
    bits80("1/3 with the x87 at 53 bits", one / three);
    set_fcw(cw);

    /* Rounding, both units. */
    static const char *names[4] = { "to nearest", "down", "up", "to zero" };
    for (int r = 0; r < 4; r++) {
        set_fcw((cw & ~0xc00) | r << 10);
        set_mxcsr((mxcsr() & ~0x6000) | r << 13);
        char what[64];
        snprintf(what, sizeof what, "1/3 rounded %s, x87", names[r]);
        bits80(what, one / three);
        snprintf(what, sizeof what, "1/3 rounded %s, SSE", names[r]);
        bits64(what, done / dthree);
        double half = 2.5, out;
        asm volatile("cvtsd2si %1, %%rax; cvtsi2sd %%rax, %0" : "=x"(out) : "x"(half) : "rax");
        printf("  2.5 to an integer by MXCSR's mode: %g\n", out);
    }
    set_fcw(cw);
    set_mxcsr(0x1f80);

    /* The flags each raises. */
    volatile double zero = 0, big = 1e308, tiny = 1e-308, ten = 1e10;
    volatile double sink;
    set_mxcsr(0x1f80);
    sink = done / zero;
    printf("SSE 1/0: MXCSR's flags %#x\n", mxcsr() & 0x3f);
    set_mxcsr(0x1f80);
    sink = zero / zero;
    printf("SSE 0/0: %#x\n", mxcsr() & 0x3f);
    set_mxcsr(0x1f80);
    sink = big * ten;
    printf("SSE overflow: %#x\n", mxcsr() & 0x3f);
    set_mxcsr(0x1f80);
    sink = tiny / ten;
    printf("SSE underflow: %#x\n", mxcsr() & 0x3f);
    set_mxcsr(0x1f80);
    sink = done / dthree;
    printf("SSE 1/3: %#x\n", mxcsr() & 0x3f);
    (void)sink;
    /* DAZ and FTZ. */
    volatile double denormal = 4.9e-324, half = 0.5;
    set_mxcsr(0x1f80 | 0x40);
    bits64("a denormal times 1 with DAZ", denormal * done);
    set_mxcsr(0x1f80 | 0x8000);
    bits64("1e-308 times 0.5 with FTZ", tiny * half);
    set_mxcsr(0x1f80);
    bits64("and without", tiny * half);

    /* Traps. */
    struct sigaction sa = { .sa_sigaction = on_fpe, .sa_flags = SA_SIGINFO };
    sigaction(SIGFPE, &sa, 0);
    double x = 1, y = 0, out;
    set_mxcsr(0x1f80 & ~0x200);
    got = 0;
    asm volatile("movsd %1, %%xmm0; movsd %2, %%xmm1\n.globl sse_div_at\nsse_div_at: divsd %%xmm1, %%xmm0; movsd %%xmm0, %0" : "=m"(out) : "m"(x), "m"(y) : "xmm0", "xmm1");
    printf("SSE divide by zero unmasked: signal %d, FPE_FLTDIV %d, at the instruction %d, the result after %g\n", got, code == FPE_FLTDIV, addr == (uintptr_t)sse_div_at, out);
    double m1 = 1e308, m2 = 10;
    set_mxcsr(0x1f80 & ~0x400);
    got = 0;
    asm volatile("movsd %1, %%xmm0; movsd %2, %%xmm1\n.globl sse_mul_at\nsse_mul_at: mulsd %%xmm1, %%xmm0; movsd %%xmm0, %0" : "=m"(out) : "m"(m1), "m"(m2) : "xmm0", "xmm1");
    printf("SSE overflow unmasked: signal %d, FPE_FLTOVF %d, at the instruction %d\n", got, code == FPE_FLTOVF, addr == (uintptr_t)sse_mul_at);
    double neg = -1;
    set_mxcsr(0x1f80 & ~0x80);
    got = 0;
    asm volatile("movsd %1, %%xmm0\n.globl sse_sqrt_at\nsse_sqrt_at: sqrtsd %%xmm0, %%xmm0; movsd %%xmm0, %0" : "=m"(out) : "m"(neg) : "xmm0");
    printf("SSE invalid unmasked: signal %d, FPE_FLTINV %d, at the instruction %d\n", got, code == FPE_FLTINV, addr == (uintptr_t)sse_sqrt_at);
    set_mxcsr(0x1f80);
    set_fcw(cw);
    printf("at the end: x87 control %#x, MXCSR %#x\n", fcw(), mxcsr());
    return 0;
}
