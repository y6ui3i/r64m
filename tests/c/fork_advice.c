/* madvise of what fork does with a page (R142): MADV_DONTFORK, and the page is
 * not in the child (SIGSEGV where it was); MADV_WIPEONFORK, and it is, reading
 * as zero there; the parent's pages as they were. MADV_DOFORK undoes the first. */
#define _GNU_SOURCE
#include <stdio.h>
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
    pid_t child;
    long *kept = mmap(0, PAGE, RW, ANON, -1, 0);
    long *wiped = mmap(0, PAGE, RW, ANON, -1, 0);
    *kept = 6;
    *wiped = 7;
    printf("MADV_DONTFORK: %d; MADV_WIPEONFORK: %d\n", madvise(kept, PAGE, MADV_DONTFORK), madvise(wiped, PAGE, MADV_WIPEONFORK));
    if ((child = fork()) == 0) _exit((int)*(volatile long *)kept);
    ended("a page not given to the child, read there", child);
    if ((child = fork()) == 0) _exit((int)*(volatile long *)wiped);
    ended("a page wiped in the child, read there", child);
    printf("  the parent's: %ld %ld\n", *kept, *wiped);
    printf("MADV_DOFORK: %d\n", madvise(kept, PAGE, MADV_DOFORK));
    if ((child = fork()) == 0) _exit((int)*(volatile long *)kept);
    ended("the page given to the child again, read there", child);
    return 0;
}
