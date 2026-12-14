/* The flags when an instruction that reads memory, works on it and writes it
 * back faults at the write (R275). Each instruction is run 300 times on a
 * page that may be written, so that a translation of it is what meets the
 * fault, and then once on a page that may be read and not written, from all
 * six arithmetic flags set and from none. The handler of SIGSEGV notes the
 * flags it is handed, opens the page and returns, and the instruction is run
 * again. Each line says: how many faults, the flags at the fault, the flags
 * after the instruction, what memory holds and what RAX does. */
#define _GNU_SOURCE
#include <signal.h>
#include <stdint.h>
#include <stdio.h>
#include <sys/mman.h>
#include <ucontext.h>

#define PAGE 4096
#define ARITH 0x8d5UL /* OF, SF, ZF, AF, PF, CF */
#define VALUE 0x8000000180000003UL

static uint64_t *shut;
static volatile int faults;
static volatile uint64_t there;

static void on_fault(int s, siginfo_t *i, void *u) {
    ucontext_t *uc = u;
    there = uc->uc_mcontext.gregs[REG_EFL] & ARITH;
    faults++;
    mprotect(shut, PAGE, PROT_READ | PROT_WRITE);
}

/* The flags loaded, the instruction, the flags read: below the red zone, with
 * RDI the operand's address, RAX as given, RCX 3 and RDX 0x11. */
#define OP(name, text) \
    static void name(uint64_t *p, uint64_t fl, uint64_t *rax, uint64_t *after) { \
        uint64_t a = *rax, f; \
        asm volatile("leaq -128(%%rsp), %%rsp\n pushq %[fl]\n popfq\n " text "\n pushfq\n popq %[f]\n leaq 128(%%rsp), %%rsp" \
                     : "+a"(a), [f] "=&r"(f) \
                     : "D"(p), "c"((uint64_t)3), "d"((uint64_t)0x11), [fl] "r"(fl) \
                     : "cc", "memory"); \
        *rax = a; \
        *after = f & ARITH; \
    }

OP(add, "addl %%eax, (%%rdi)")
OP(or_, "orl %%eax, (%%rdi)")
OP(adc, "adcl %%eax, (%%rdi)")
OP(sbb, "sbbl %%eax, (%%rdi)")
OP(and_, "andl %%eax, (%%rdi)")
OP(sub, "subl %%eax, (%%rdi)")
OP(xor_, "xorl %%eax, (%%rdi)")
OP(add_imm, "addl $5, (%%rdi)")
OP(adc_imm, "adcl $5, (%%rdi)")
OP(add_b, "addb %%al, (%%rdi)")
OP(add_w, "addw %%ax, (%%rdi)")
OP(add_q, "addq %%rax, (%%rdi)")
OP(adc_q, "adcq %%rax, (%%rdi)")
OP(inc, "incl (%%rdi)")
OP(dec, "decl (%%rdi)")
OP(neg, "negl (%%rdi)")
OP(not_, "notl (%%rdi)")
OP(shl_1, "shll $1, (%%rdi)")
OP(shr_1, "shrl $1, (%%rdi)")
OP(sar_1, "sarl $1, (%%rdi)")
OP(shr_1q, "shrq $1, (%%rdi)")
OP(shr_1b, "shrb $1, (%%rdi)")
OP(shl_cl, "shll %%cl, (%%rdi)")
OP(rol_1, "roll $1, (%%rdi)")
OP(ror_1, "rorl $1, (%%rdi)")
OP(rcl_1, "rcll $1, (%%rdi)")
OP(rcr_1, "rcrl $1, (%%rdi)")
OP(rcr_1q, "rcrq $1, (%%rdi)")
OP(shld_1, "shldl $1, %%eax, (%%rdi)")
OP(shrd_1, "shrdl $1, %%eax, (%%rdi)")
OP(xadd, "xaddl %%eax, (%%rdi)")
OP(cmpxchg, "cmpxchgl %%edx, (%%rdi)")
OP(lock_add, "lock addl %%eax, (%%rdi)")
OP(lock_adc, "lock adcl %%eax, (%%rdi)")
OP(lock_inc, "lock incl (%%rdi)")
OP(lock_xadd, "lock xaddl %%eax, (%%rdi)")
OP(lock_cmpxchg, "lock cmpxchgl %%edx, (%%rdi)")
OP(bts, "btsl $4, (%%rdi)")
OP(btr, "btrl $1, (%%rdi)")
OP(btc, "btcl %%ecx, (%%rdi)")
OP(lock_bts, "lock btsl $4, (%%rdi)")

static uint64_t open_page[8];

static void run(const char *what, void (*f)(uint64_t *, uint64_t, uint64_t *, uint64_t *), uint64_t rax) {
    for (int k = 0; k < 2; k++) {
        uint64_t fl = k ? 0 : ARITH, a, after;
        for (int n = 0; n < 300; n++) {
            open_page[0] = VALUE;
            a = rax;
            f(open_page, 0x202 | fl, &a, &after);
        }
        mprotect(shut, PAGE, PROT_READ | PROT_WRITE);
        shut[0] = VALUE;
        mprotect(shut, PAGE, PROT_READ);
        faults = 0;
        there = 0xfff;
        a = rax;
        f(shut, 0x202 | fl, &a, &after);
        printf("%s from %03lx: %d fault, flags there %03lx, after %03lx, memory %016lx, rax %lx%s\n", what, (unsigned long)fl, faults,
               (unsigned long)there, (unsigned long)after, (unsigned long)shut[0], (unsigned long)a,
               shut[0] == open_page[0] ? "" : " (not what it makes where it may write)");
    }
}

int main(void) {
    setvbuf(stdout, 0, _IONBF, 0);
    struct sigaction sa = { .sa_sigaction = on_fault, .sa_flags = SA_SIGINFO };
    sigaction(SIGSEGV, &sa, 0);
    shut = mmap(0, PAGE, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
#define RUN(name, rax) run(#name, name, rax)
    RUN(add, 3); RUN(or_, 3); RUN(adc, 3); RUN(sbb, 3); RUN(and_, 3); RUN(sub, 3); RUN(xor_, 3);
    RUN(add_imm, 3); RUN(adc_imm, 3); RUN(add_b, 0xfd); RUN(add_w, 0xfffd); RUN(add_q, 0x7fffffff7ffffffdUL); RUN(adc_q, 0x7fffffff7ffffffcUL);
    RUN(inc, 3); RUN(dec, 3); RUN(neg, 3); RUN(not_, 3);
    RUN(shl_1, 3); RUN(shr_1, 3); RUN(sar_1, 3); RUN(shr_1q, 3); RUN(shr_1b, 3); RUN(shl_cl, 3);
    RUN(rol_1, 3); RUN(ror_1, 3); RUN(rcl_1, 3); RUN(rcr_1, 3); RUN(rcr_1q, 3);
    RUN(shld_1, 0x80000000UL); RUN(shrd_1, 1);
    RUN(xadd, 3); RUN(cmpxchg, 0x80000003UL); RUN(lock_add, 3); RUN(lock_adc, 3); RUN(lock_inc, 3); RUN(lock_xadd, 3); RUN(lock_cmpxchg, 0x80000003UL);
    RUN(bts, 3); RUN(btr, 3); RUN(btc, 3); RUN(lock_bts, 3);
    return 0;
}
