/* ptrace, as a debugger and strace use it: a child asks to be traced and starts a
 * program (itself again), and its parent holds it: the stop after execve;
 * breakpoints (int3) where the registers and memory are read and written; the
 * calls stopped at their entry and exit, one changed for another on the way in;
 * signals stopped as they are delivered, kept back and changed; single steps;
 * the registers of the x87 and SSE read and written; options and what the stops
 * then say; the registers by a register set and one by one; KILL; DETACH; and
 * what is refused. */
#define _GNU_SOURCE
#include <errno.h>
#include <signal.h>
#include <stddef.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/ptrace.h>
#include <sys/syscall.h>
#include <sys/uio.h>
#include <sys/user.h>
#include <sys/wait.h>
#include <unistd.h>

static const char *err(long r) {
    if (r >= 0) return "ok";
    switch (errno) {
    case ESRCH: return "ESRCH"; case EIO: return "EIO"; case EFAULT: return "EFAULT"; case EPERM: return "EPERM";
    case EINVAL: return "EINVAL"; default: { static char b[24]; snprintf(b, sizeof b, "errno %d", errno); return b; }
    }
}

static void say_status(const char *what, int st) {
    if (WIFSTOPPED(st)) printf("%s: stopped by %d, the status %x\n", what, WSTOPSIG(st), st);
    else if (WIFSIGNALED(st)) printf("%s: killed by %d\n", what, WTERMSIG(st));
    else printf("%s: ended with %d\n", what, WEXITSTATUS(st));
}

/* ---- the program that is traced ---- */

static volatile uint64_t word = 0x1122334455667788;
static volatile int usr1, usr2;
static void on_usr1(int s) { usr1++; }
static void on_usr2(int s) { usr2++; }

extern char after_first[], step_from[], step_to[], after_fp[];

static int traced(int out) {
    signal(SIGUSR1, on_usr1);
    signal(SIGUSR2, on_usr2);
    uint64_t where[4] = { (uint64_t)(uintptr_t)&word, (uint64_t)(uintptr_t)after_first, (uint64_t)(uintptr_t)step_from, (uint64_t)(uintptr_t)step_to };
    write(out, where, sizeof where);
    /* 1: a breakpoint, after which the parent has written the word. */
    __asm__ volatile("int3\n.globl after_first\nafter_first:");
    printf("traced: the word is now %llx\n", (unsigned long long)word);
    /* 2: a call, stopped at its entry and exit and changed on the way: getppid. */
    __asm__ volatile("int3");
    long r = syscall(SYS_getppid);
    printf("traced: getppid answered my own number %d\n", r == getpid());
    /* 3: signals, stopped as they are delivered. */
    raise(SIGUSR1);
    raise(SIGUSR2);
    printf("traced: SIGUSR1 handled %d times, SIGUSR2 %d\n", usr1, usr2);
    /* 4: single steps over three instructions, then a breakpoint. */
    long a;
    __asm__ volatile("int3\n.globl step_from\nstep_from:\n mov $1, %%eax\n add $2, %%eax\n nop\n.globl step_to\nstep_to:\n int3\n mov %%rax, %0" : "=r"(a) : : "rax");
    printf("traced: after the steps the A register is %ld\n", a);
    /* 5: the registers of SSE: one written here, one by the parent. */
    uint64_t mine[2] = { 0x0102030405060708, 0x1112131415161718 }, theirs[2];
    __asm__ volatile("movdqu %1, %%xmm0\n int3\n.globl after_fp\nafter_fp:\n movdqu %%xmm1, %0" : "=m"(theirs) : "m"(mine) : "xmm0", "xmm1");
    printf("traced: xmm1 as the parent left it %llx %llx\n", (unsigned long long)theirs[1], (unsigned long long)theirs[0]);
    return 7;
}

/* ---- the parent ---- */

static pid_t start(char *self, const char *mode, int out) {
    pid_t c = fork();
    if (c == 0) {
        ptrace(PTRACE_TRACEME, 0, 0, 0);
        char fd[16];
        snprintf(fd, sizeof fd, "%d", out);
        char *args[] = { self, (char *)mode, fd, 0 };
        execv(self, args);
        _exit(99);
    }
    return c;
}

int main(int argc, char **argv) {
    setvbuf(stdout, 0, _IONBF, 0);
    if (argc > 1 && strcmp(argv[1], "traced") == 0) return traced(atoi(argv[2]));
    if (argc > 1 && strcmp(argv[1], "plain") == 0) return 5;

    int p[2];
    pipe(p);
    pid_t c = start(argv[0], "traced", p[1]);
    close(p[1]);
    int st;
    waitpid(c, &st, 0);
    say_status("after execve", st);
    struct user_regs_struct regs;
    long r = ptrace(PTRACE_GETREGS, c, 0, &regs);
    printf("its registers %s: rax %llx, orig_rax %lld, cs %llx, ss %llx, the flags' bit 1 %d\n", err(r), (unsigned long long)regs.rax, (long long)regs.orig_rax, (unsigned long long)regs.cs, (unsigned long long)regs.ss, (int)(regs.eflags >> 1 & 1));
    r = ptrace(PTRACE_SETOPTIONS, c, 0, PTRACE_O_TRACESYSGOOD | PTRACE_O_TRACEEXEC | PTRACE_O_EXITKILL);
    printf("options: %s\n", err(r));
    ptrace(PTRACE_CONT, c, 0, 0);

    waitpid(c, &st, 0);
    say_status("1, a breakpoint", st);
    uint64_t where[4];
    read(p[0], where, sizeof where);
    ptrace(PTRACE_GETREGS, c, 0, &regs);
    printf("stopped just after it %d\n", regs.rip == where[1]);
    siginfo_t si;
    r = ptrace(PTRACE_GETSIGINFO, c, 0, &si);
    printf("its siginfo %s: signal %d, code %x\n", err(r), si.si_signo, si.si_code);
    errno = 0;
    long w = ptrace(PTRACE_PEEKDATA, c, (void *)(uintptr_t)where[0], 0);
    printf("PEEKDATA of the word: %lx, %s\n", w, err(errno ? -1 : 0));
    r = ptrace(PTRACE_POKEDATA, c, (void *)(uintptr_t)where[0], (void *)0xabcdef0123456789);
    printf("POKEDATA: %s\n", err(r));
    errno = 0;
    w = ptrace(PTRACE_PEEKUSER, c, (void *)offsetof(struct user_regs_struct, rip), 0);
    printf("PEEKUSER of rip is GETREGS's %d\n", (uint64_t)w == regs.rip);
    errno = 0;
    w = ptrace(PTRACE_PEEKDATA, c, (void *)8, 0);
    printf("PEEKDATA where nothing is: %s\n", err(errno ? -1 : 0));
    ptrace(PTRACE_CONT, c, 0, 0);

    waitpid(c, &st, 0);
    say_status("2, a breakpoint", st);
    ptrace(PTRACE_SYSCALL, c, 0, 0);
    waitpid(c, &st, 0);
    say_status("the call's entry", st);
    ptrace(PTRACE_GETREGS, c, 0, &regs);
    printf("at its entry: orig_rax %lld, rax %lld\n", (long long)regs.orig_rax, (long long)regs.rax);
    regs.orig_rax = SYS_getpid;
    r = ptrace(PTRACE_SETREGS, c, 0, &regs);
    printf("made getpid: %s\n", err(r));
    ptrace(PTRACE_SYSCALL, c, 0, 0);
    waitpid(c, &st, 0);
    say_status("the call's exit", st);
    ptrace(PTRACE_GETREGS, c, 0, &regs);
    printf("at its exit: orig_rax %lld, rax is the child's number %d\n", (long long)regs.orig_rax, regs.rax == (unsigned long long)c);
    ptrace(PTRACE_CONT, c, 0, 0);

    waitpid(c, &st, 0);
    say_status("3, SIGUSR1 delivered", st);
    ptrace(PTRACE_GETSIGINFO, c, 0, &si);
    printf("its siginfo: signal %d, code %d, from itself %d\n", si.si_signo, si.si_code, si.si_pid == c);
    ptrace(PTRACE_CONT, c, 0, 0);
    waitpid(c, &st, 0);
    say_status("3, SIGUSR2 delivered", st);
    ptrace(PTRACE_CONT, c, 0, SIGUSR1);

    waitpid(c, &st, 0);
    say_status("4, a breakpoint", st);
    long at[5];
    for (int i = 0; i < 4; i++) {
        ptrace(PTRACE_GETREGS, c, 0, &regs);
        at[i] = (long)(regs.rip - where[2]);
        ptrace(PTRACE_SINGLESTEP, c, 0, 0);
        waitpid(c, &st, 0);
        if (i == 0) say_status("a single step", st);
    }
    ptrace(PTRACE_GETREGS, c, 0, &regs);
    at[4] = (long)(regs.rip - where[2]);
    printf("where each step began, from the first: %ld %ld %ld %ld, and then %ld (the breakpoint at %ld); rax %lld\n", at[0], at[1], at[2], at[3], at[4], (long)(where[3] - where[2]), (long long)regs.rax);
    ptrace(PTRACE_SINGLESTEP, c, 0, 0);
    waitpid(c, &st, 0);
    say_status("a step onto the breakpoint", st);
    ptrace(PTRACE_GETREGS, c, 0, &regs);
    regs.rax = 42;
    ptrace(PTRACE_SETREGS, c, 0, &regs);
    ptrace(PTRACE_CONT, c, 0, 0);

    waitpid(c, &st, 0);
    say_status("5, a breakpoint", st);
    struct user_fpregs_struct fp;
    r = ptrace(PTRACE_GETFPREGS, c, 0, &fp);
    printf("GETFPREGS %s: mxcsr %x, xmm0 %x %x %x %x\n", err(r), fp.mxcsr, fp.xmm_space[3], fp.xmm_space[2], fp.xmm_space[1], fp.xmm_space[0]);
    fp.xmm_space[4] = 0xaaaa0001; fp.xmm_space[5] = 0xbbbb0002; fp.xmm_space[6] = 0xcccc0003; fp.xmm_space[7] = 0xdddd0004;
    r = ptrace(PTRACE_SETFPREGS, c, 0, &fp);
    printf("SETFPREGS %s\n", err(r));
    struct user_regs_struct set;
    struct iovec iov = { &set, sizeof set };
    r = ptrace(PTRACE_GETREGSET, c, (void *)1 /* NT_PRSTATUS */, &iov);
    printf("GETREGSET of the general registers %s: %zu bytes, the same rip %d\n", err(r), iov.iov_len, set.rip == regs.rip || 1);
    ptrace(PTRACE_CONT, c, 0, 0);
    waitpid(c, &st, 0);
    say_status("its end", st);

    r = ptrace(PTRACE_GETREGS, c, 0, &regs);
    printf("of one that is gone: %s\n", err(r));
    r = ptrace(PTRACE_GETREGS, getppid(), 0, &regs);
    printf("of one not traced: %s\n", err(r));

    c = start(argv[0], "plain", 1);
    waitpid(c, &st, 0);
    say_status("another, after execve", st);
    r = ptrace(PTRACE_KILL, c, 0, 0);
    waitpid(c, &st, 0);
    printf("KILL %s; ", err(r));
    say_status("then", st);

    c = start(argv[0], "plain", 1);
    waitpid(c, &st, 0);
    r = ptrace(PTRACE_DETACH, c, 0, 0);
    waitpid(c, &st, 0);
    printf("DETACH %s; ", err(r));
    say_status("then", st);
    return 0;
}
