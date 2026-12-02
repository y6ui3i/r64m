/* prctl's commands and arch_prctl's (R153): each set and read back, or read, as
 * the real machine answers them; the ones of other architectures, refused. What
 * depends on the kernel's configuration or the machine's (a value of its own) is
 * said as a comparison, not as the value. */
#define _GNU_SOURCE
#include <errno.h>
#include <signal.h>
#include <stdint.h>
#include <stdio.h>
#include <string.h>
#include <sys/auxv.h>
#include <sys/mman.h>
#include <sys/prctl.h>
#include <sys/syscall.h>
#include <unistd.h>

#ifndef PR_GET_TID_ADDRESS
#define PR_GET_TID_ADDRESS 40
#endif
#ifndef PR_SET_VMA
#define PR_SET_VMA 0x53564d41
#define PR_SET_VMA_ANON_NAME 0
#endif
#ifndef PR_GET_AUXV
#define PR_GET_AUXV 0x41555856
#endif
#define PR_SVE_GET_VL 51
#define PR_SET_TAGGED_ADDR_CTRL 55
#define PR_GET_TAGGED_ADDR_CTRL 56
#define PR_GET_FP_MODE 46
#define ARCH_SET_GS 0x1001
#define ARCH_SET_FS 0x1002
#define ARCH_GET_FS 0x1003
#define ARCH_GET_GS 0x1004
#define ARCH_GET_CPUID 0x1011
#define ARCH_GET_XCOMP_SUPP 0x1021
#define ARCH_GET_XCOMP_PERM 0x1022

static void say(const char *what, long r) {
    if (r < 0) printf("%s: errno %d\n", what, errno);
    else printf("%s: %ld\n", what, r);
}

int main(void) {
    setvbuf(stdout, 0, _IONBF, 0);
    char name[17] = {0};
    say("PR_SET_NAME", prctl(PR_SET_NAME, "r64m-a-long-name-cut"));
    say("PR_GET_NAME", prctl(PR_GET_NAME, name));
    printf("  the name: %s\n", name);
    int n = -1;
    say("PR_SET_PDEATHSIG", prctl(PR_SET_PDEATHSIG, SIGUSR1));
    say("PR_GET_PDEATHSIG", prctl(PR_GET_PDEATHSIG, &n));
    printf("  the signal: %d\n", n);
    say("PR_GET_DUMPABLE", prctl(PR_GET_DUMPABLE));
    say("PR_SET_DUMPABLE 0", prctl(PR_SET_DUMPABLE, 0));
    say("PR_GET_DUMPABLE", prctl(PR_GET_DUMPABLE));
    prctl(PR_SET_DUMPABLE, 1);
    say("PR_GET_KEEPCAPS", prctl(PR_GET_KEEPCAPS));
    say("PR_SET_KEEPCAPS 1", prctl(PR_SET_KEEPCAPS, 1));
    say("PR_GET_KEEPCAPS", prctl(PR_GET_KEEPCAPS));
    say("PR_SET_TIMERSLACK 100000", prctl(PR_SET_TIMERSLACK, 100000));
    say("PR_GET_TIMERSLACK", prctl(PR_GET_TIMERSLACK));
    say("PR_GET_NO_NEW_PRIVS", prctl(PR_GET_NO_NEW_PRIVS, 0, 0, 0, 0));
    say("PR_SET_CHILD_SUBREAPER 1", prctl(PR_SET_CHILD_SUBREAPER, 1));
    n = -1;
    say("PR_GET_CHILD_SUBREAPER", prctl(PR_GET_CHILD_SUBREAPER, &n));
    printf("  it is: %d\n", n);
    int tid_word;
    syscall(SYS_set_tid_address, &tid_word);
    int *said = 0;
    say("PR_GET_TID_ADDRESS", prctl(PR_GET_TID_ADDRESS, &said));
    printf("  the address set_tid_address was given: %s\n", said == &tid_word ? "yes" : "no");
    say("PR_GET_THP_DISABLE", prctl(PR_GET_THP_DISABLE, 0, 0, 0, 0));
    say("PR_SET_THP_DISABLE 1", prctl(PR_SET_THP_DISABLE, 1, 0, 0, 0));
    say("PR_GET_THP_DISABLE", prctl(PR_GET_THP_DISABLE, 0, 0, 0, 0));
    say("PR_CAPBSET_READ CAP_CHOWN", prctl(PR_CAPBSET_READ, 0));
    say("PR_CAPBSET_READ CAP_SYS_ADMIN", prctl(PR_CAPBSET_READ, 21));
    say("PR_CAPBSET_READ 99", prctl(PR_CAPBSET_READ, 99));
    say("PR_GET_TIMING", prctl(PR_GET_TIMING));
    n = -1;
    say("PR_GET_TSC", prctl(PR_GET_TSC, &n));
    printf("  it is: %d\n", n);
    say("PR_SET_TSC PR_TSC_ENABLE", prctl(PR_SET_TSC, PR_TSC_ENABLE));
    char *page = mmap(0, 4096, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    long named = prctl(PR_SET_VMA, PR_SET_VMA_ANON_NAME, page, 4096, "r64m-test");
    say("PR_SET_VMA anonymous name", named);
    FILE *maps = fopen("/proc/self/maps", "r");
    char line[512];
    int seen = 0;
    while (fgets(line, sizeof line, maps)) seen |= strstr(line, "[anon:r64m-test]") != 0;
    fclose(maps);
    printf("  /proc/self/maps names it: %s\n", seen ? "yes" : "no");
    unsigned long auxv[128] = {0};
    long got = prctl(PR_GET_AUXV, auxv, sizeof auxv, 0, 0);
    printf("PR_GET_AUXV: %s", got < 0 ? "refused" : "a vector");
    if (got > 0) {
        int same = 1, count = 0;
        for (int i = 0; i < 128 && auxv[i] != AT_NULL; i += 2, count++)
            if (auxv[i] == AT_PAGESZ || auxv[i] == AT_ENTRY || auxv[i] == AT_PHDR || auxv[i] == AT_UID)
                same &= auxv[i + 1] == getauxval(auxv[i]);
        printf(", its length a multiple of 16: %s, as getauxval says: %s", got % 16 == 0 ? "yes" : "no", same ? "yes" : "no");
    }
    printf("\n");
    say("PR_SVE_GET_VL (Arm's)", prctl(PR_SVE_GET_VL, 0, 0, 0, 0));
    say("PR_GET_TAGGED_ADDR_CTRL (Arm's)", prctl(PR_GET_TAGGED_ADDR_CTRL, 0, 0, 0, 0));
    say("PR_GET_FP_MODE (MIPS's)", prctl(PR_GET_FP_MODE, 0, 0, 0, 0));
    say("prctl 1000", prctl(1000, 0, 0, 0, 0));

    unsigned long fs = 0, self = 0;
    say("ARCH_GET_FS", syscall(SYS_arch_prctl, ARCH_GET_FS, &fs));
    asm volatile("movq %%fs:0, %0" : "=r"(self));
    printf("  the thread's pointer to itself there: %s\n", fs == self ? "yes" : "no");
    unsigned long gs = 1;
    say("ARCH_GET_GS", syscall(SYS_arch_prctl, ARCH_GET_GS, &gs));
    printf("  it is: %lu\n", gs);
    say("ARCH_GET_CPUID", syscall(SYS_arch_prctl, ARCH_GET_CPUID, 0));
    unsigned long features = 0;
    say("ARCH_GET_XCOMP_SUPP", syscall(SYS_arch_prctl, ARCH_GET_XCOMP_SUPP, &features));
    printf("  the features: %#lx\n", features);
    features = 0;
    say("ARCH_GET_XCOMP_PERM", syscall(SYS_arch_prctl, ARCH_GET_XCOMP_PERM, &features));
    printf("  the features: %#lx\n", features);
    say("arch_prctl 0x9999", syscall(SYS_arch_prctl, 0x9999, 0));
    return 0;
}
