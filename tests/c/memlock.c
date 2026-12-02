/* Memory kept in, and asked about: mlock and munlock of pages, of a range not
 * mapped, and of nothing; mlock2; mlockall and munlockall; mincore, which says for
 * each page whether it is in memory (a page just written is; the answer has one
 * byte a page), of a range not mapped and of an address that is no page's start;
 * the memory policy read and set; and a protection key asked for where the
 * processor has none. */
#define _GNU_SOURCE
#include <errno.h>
#include <stdio.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/syscall.h>
#include <unistd.h>

static const char *err(long r) { return r >= 0 ? "ok" : errno == EPERM ? "EPERM" : errno == EINVAL ? "EINVAL" : errno == ENOMEM ? "ENOMEM" : errno == ENOSYS ? "ENOSYS" : errno == EFAULT ? "EFAULT" : errno == ENOSPC ? "ENOSPC" : "another error"; }

int main(void) {
    setvbuf(stdout, 0, _IONBF, 0);
    long page = sysconf(_SC_PAGESIZE);
    char *m = mmap(0, 8 * page, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    if (m == MAP_FAILED) { perror("mmap"); return 1; }
    memset(m, 1, 3 * page);
    long r = syscall(SYS_mlock, m, 2 * page);
    printf("mlock of two pages: %s", err(r));
    r = syscall(SYS_munlock, m, 2 * page);
    printf(", munlock: %s", err(r));
    r = syscall(SYS_mlock, m + 1, 10);
    printf(", of ten bytes inside a page: %s", err(r));
    r = syscall(SYS_mlock, m, 0);
    printf(", of nothing: %s\n", err(r));
    munmap(m + 6 * page, 2 * page);
    r = syscall(SYS_mlock, m + 5 * page, 2 * page);
    printf("mlock into what is not mapped: %s", err(r));
    r = syscall(SYS_munlock, m + 6 * page, page);
    printf(", munlock of it: %s\n", err(r));
    r = syscall(SYS_mlock2, m, page, 1);
    printf("mlock2 on fault: %s", err(r));
    r = syscall(SYS_mlock2, m, page, 99);
    printf(", with a flag there is not: %s\n", err(r));
    r = syscall(SYS_mlockall, MCL_CURRENT);
    printf("mlockall of what there is: %s", err(r));
    r = syscall(SYS_munlockall);
    printf(", munlockall: %s", err(r));
    r = syscall(SYS_mlockall, 0);
    printf(", mlockall of nothing: %s\n", err(r));

    unsigned char in[8];
    memset(in, 0xaa, sizeof in);
    r = syscall(SYS_mincore, m, 5 * page, in);
    printf("mincore %s: the three written are in %d %d %d, and the answer is a byte a page %d\n", err(r), in[0] & 1, in[1] & 1, in[2] & 1, in[5] == 0xaa);
    r = syscall(SYS_mincore, m + 1, page, in);
    printf("mincore from inside a page: %s", err(r));
    r = syscall(SYS_mincore, m + 6 * page, page, in);
    printf(", of what is not mapped: %s", err(r));
    r = syscall(SYS_mincore, m, page, (void *)8);
    printf(", into nowhere: %s\n", err(r));

    int mode = -1;
    unsigned long nodes = 0;
    r = syscall(SYS_get_mempolicy, &mode, &nodes, 8 * sizeof nodes, 0, 0);
    printf("get_mempolicy %s: the default %d\n", err(r), mode == 0);
    r = syscall(SYS_set_mempolicy, 0, 0, 0);
    printf("set_mempolicy to the default: %s", err(r));
    r = syscall(SYS_set_mempolicy, 77, 0, 0);
    printf(", to none there is: %s", err(r));
    r = syscall(SYS_mbind, m, page, 0, 0, 0, 0);
    printf("; mbind to the default: %s", err(r));
    r = syscall(SYS_mbind, m + 1, page, 0, 0, 0, 0);
    printf(", from inside a page: %s\n", err(r));

    r = syscall(SYS_pkey_mprotect, m, page, PROT_READ | PROT_WRITE, -1);
    printf("pkey_mprotect with no key: %s", err(r));
    r = syscall(SYS_pkey_mprotect, m, page, PROT_READ | PROT_WRITE, 1);
    printf(", with a key that was not given: %s", err(r));
    r = syscall(SYS_pkey_alloc, 0, 0);
    printf("; a key asked for: %s\n", err(r));
    m[0] = 2;
    return 0;
}
