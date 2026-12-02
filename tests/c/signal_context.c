/* What a handler is told and may change (R154): the faults of the CPU as
 * signals (SIGFPE of a division by zero and of the one division that does not
 * fit, SIGILL of UD2, SIGTRAP of INT3, SIGSEGV of HLT, which a program may not
 * run) with si_code and si_addr; the registers in the ucontext, changed by the
 * handler and taken back on return (RIP moved past the faulting instruction, RAX
 * given a value, the flags); a handler on its own stack (SS_ONSTACK said there);
 * and what a handler leaves of the floating-point state. */
#define _GNU_SOURCE
#include <signal.h>
#include <stdint.h>
#include <stdio.h>
#include <string.h>
#include <ucontext.h>
#include <unistd.h>

static volatile int got, code;
static volatile uintptr_t addr, rip;
static volatile int skip;
static volatile long long given = -1;

static void handler(int s, siginfo_t *i, void *u) {
    ucontext_t *uc = u;
    got = s;
    code = i->si_code;
    addr = (uintptr_t)i->si_addr;
    rip = uc->uc_mcontext.gregs[REG_RIP];
    uc->uc_mcontext.gregs[REG_RIP] += skip;
    if (given >= 0) uc->uc_mcontext.gregs[REG_RAX] = given;
}

static char altstack[65536];
static volatile int on_its_own, flags_there;
static void on_stack(int s, siginfo_t *i, void *u) {
    char here;
    stack_t now;
    sigaltstack(0, &now);
    on_its_own = &here >= altstack && &here < altstack + sizeof altstack;
    flags_there = now.ss_flags;
}

static volatile double kept;
static void uses_fp(int s) {
    volatile double x = 3.0;
    kept = x * x;
    asm volatile("fninit; pxor %%xmm0, %%xmm0; pxor %%xmm1, %%xmm1" ::: "xmm0", "xmm1");
}

/* Each instruction is labelled so that its address is known. */
extern char div0_at[], divmin_at[], ud2_at[], int3_at[], int3_after[], hlt_at[];

int main(void) {
    setvbuf(stdout, 0, _IONBF, 0);
    struct sigaction sa = { .sa_sigaction = handler, .sa_flags = SA_SIGINFO };
    sigaction(SIGFPE, &sa, 0);
    sigaction(SIGILL, &sa, 0);
    sigaction(SIGTRAP, &sa, 0);
    sigaction(SIGSEGV, &sa, 0);

    long long out;
    skip = 3; /* idiv %rcx: 48 f7 f9 */
    asm volatile("xor %%edx, %%edx; mov $7, %%eax; xor %%ecx, %%ecx\n"
                 ".globl div0_at\ndiv0_at: idiv %%rcx" ::: "rax", "rcx", "rdx", "memory");
    printf("a division by zero: signal %d, FPE_INTDIV %d, at the instruction %d %d\n", got, code == FPE_INTDIV, addr == (uintptr_t)div0_at, rip == (uintptr_t)div0_at);
    got = 0;
    asm volatile("mov $0x8000000000000000, %%rax; cqo; mov $-1, %%rcx\n"
                 ".globl divmin_at\ndivmin_at: idiv %%rcx" ::: "rax", "rcx", "rdx", "memory");
    printf("the least by -1: signal %d, FPE_INTDIV %d, at the instruction %d\n", got, code == FPE_INTDIV, addr == (uintptr_t)divmin_at);
    got = 0;
    skip = 2;
    asm volatile(".globl ud2_at\nud2_at: ud2" ::: "memory");
    printf("UD2: signal %d, ILL_ILLOPN %d, at the instruction %d\n", got, code == ILL_ILLOPN, addr == (uintptr_t)ud2_at);
    got = 0;
    skip = 0;
    asm volatile(".globl int3_at\nint3_at: int3\n.globl int3_after\nint3_after: nop" ::: "memory");
    printf("INT3: signal %d, SI_KERNEL %d, RIP after it %d\n", got, code == SI_KERNEL, rip == (uintptr_t)int3_after);
    got = 0;
    skip = 1;
    asm volatile(".globl hlt_at\nhlt_at: hlt" ::: "memory");
    printf("HLT: signal %d, SI_KERNEL %d, at the instruction %d, the address said %lu\n", got, code == SI_KERNEL, rip == (uintptr_t)hlt_at, (unsigned long)addr);

    /* RAX given by the handler. */
    given = 12345;
    skip = 2;
    asm volatile("xor %%eax, %%eax; ud2; mov %%rax, %0" : "=r"(out) :: "rax", "memory");
    printf("RAX after the handler gave it: %lld\n", out);
    given = -1;

    /* The flags as the handler changed them. */
    unsigned char carry;
    skip = 2;
    asm volatile("stc; ud2; setc %0" : "=r"(carry) :: "memory", "cc");
    printf("the carry kept across the handler: %d\n", carry);

    /* Its own stack. */
    stack_t ss = { .ss_sp = altstack, .ss_size = sizeof altstack };
    sigaltstack(&ss, 0);
    struct sigaction alt = { .sa_sigaction = on_stack, .sa_flags = SA_SIGINFO | SA_ONSTACK };
    sigaction(SIGUSR1, &alt, 0);
    raise(SIGUSR1);
    stack_t after;
    sigaltstack(0, &after);
    printf("on its own stack: %d, SS_ONSTACK there %d, after %d\n", on_its_own, (flags_there & SS_ONSTACK) != 0, after.ss_flags);
    stack_t off = { .ss_flags = SS_DISABLE };
    sigaltstack(&off, 0);
    sigaltstack(0, &after);
    printf("SS_DISABLE: %d\n", (after.ss_flags & SS_DISABLE) != 0);

    /* The floating-point state is the interrupted code's again after a handler
     * that changes it. */
    signal(SIGUSR2, uses_fp);
    volatile double a = 1.5, b = 2.25;
    double before = a * b;
    asm volatile("" ::: "memory");
    raise(SIGUSR2);
    double after_fp = a * b;
    unsigned short cw;
    asm volatile("fnstcw %0" : "=m"(cw));
    printf("the floating point after a handler: %s, the x87 control word %#x\n", before == after_fp ? "the same" : "changed", cw);
    return 0;
}
