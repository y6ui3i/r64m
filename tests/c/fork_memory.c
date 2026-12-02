/* Memory across fork, and madvise (R142).
 *  1. A private page written by the child after fork: the parent's is as it was.
 *  2. A page read only before fork: the child's write is SIGSEGV.
 *  3. mprotect in the child: the parent's page is as it was.
 *  4. MADV_DONTNEED: a private page reads as zero after it, a shared one keeps
 *     what it held, and a private mapping of a file reads the file again. */
#define _GNU_SOURCE
#include <fcntl.h>
#include <setjmp.h>
#include <signal.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/wait.h>
#include <unistd.h>

#define PAGE 4096
#define RW (PROT_READ | PROT_WRITE)
#define ANON (MAP_PRIVATE | MAP_ANONYMOUS)

static void ended(const char *what, pid_t child) {
    int status;
    waitpid(child, &status, 0);
    if (WIFSIGNALED(status)) printf("%s: the child was killed by signal %d\n", what, WTERMSIG(status));
    else printf("%s: the child ended with %d\n", what, WEXITSTATUS(status));
}

int main(void) {
    setvbuf(stdout, 0, _IONBF, 0);

    /* 1. */
    long *v = mmap(0, PAGE, RW, ANON, -1, 0);
    *v = 1;
    pid_t child = fork();
    if (child == 0) {
        *v = 2;
        _exit(*v);
    }
    ended("a private page written by the child", child);
    printf("  the parent's: %ld\n", *v);

    /* 2. */
    mprotect(v, PAGE, PROT_READ);
    if ((child = fork()) == 0) {
        *(volatile long *)v = 3;
        _exit(0);
    }
    ended("a page read only before fork, written", child);

    /* 3. */
    if ((child = fork()) == 0) {
        mprotect(v, PAGE, RW);
        *v = 4;
        _exit(*v);
    }
    ended("the child made it writable and wrote it", child);
    printf("  the parent's: %ld, ", *v);
    struct sigaction sa = { .sa_handler = SIG_DFL };
    sigaction(SIGSEGV, &sa, 0);
    if ((child = fork()) == 0) {
        *(volatile long *)v = 5;
        _exit(0);
    }
    ended("and still read only", child);

    /* 4. */
    long *priv = mmap(0, PAGE, RW, ANON, -1, 0);
    long *sh = mmap(0, PAGE, RW, MAP_SHARED | MAP_ANONYMOUS, -1, 0);
    *priv = 10;
    *sh = 11;
    madvise(priv, PAGE, MADV_DONTNEED);
    madvise(sh, PAGE, MADV_DONTNEED);
    printf("MADV_DONTNEED: private %ld, shared %ld\n", *priv, *sh);
    char name[] = "/tmp/r64m-fork-memory-XXXXXX";
    int fd = mkstemp(name);
    unlink(name);
    write(fd, "file", 4);
    char *f = mmap(0, PAGE, RW, MAP_PRIVATE, fd, 0);
    memcpy(f, "mine", 4);
    printf("a private mapping of a file, written: %.4s; ", f);
    madvise(f, PAGE, MADV_DONTNEED);
    printf("after MADV_DONTNEED: %.4s\n", f);
    return 0;
}
