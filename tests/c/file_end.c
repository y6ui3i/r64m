/* A file mapped beyond its end (R142): the rest of the page that holds the last
 * byte reads as zero, and a page wholly beyond the end is SIGBUS (BUS_ADRERR),
 * privately mapped or shared, read or written. The file made longer, the page
 * may be had; made shorter, it may not, even a page the private mapping wrote
 * and so has a copy of its own. A mapping at an offset wholly beyond the
 * end is made, and SIGBUS where it is touched. */
#define _GNU_SOURCE
#include <fcntl.h>
#include <setjmp.h>
#include <signal.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <unistd.h>

#define PAGE 4096

static sigjmp_buf back;
static volatile int got, code;
static char *volatile addr;

static void on_fault(int s, siginfo_t *i, void *u) {
    got = s;
    code = i->si_code;
    addr = i->si_addr;
    siglongjmp(back, 1);
}

/* Reads (or writes) the byte at `p` 300 times at `good` first; says what came. */
static void touch(const char *what, char *base, long good, long at, int write) {
    volatile char *g = base + good, *p = base + at;
    long sum = 0;
    for (int n = 0; n < 300; n++) {
        if (write) *g = 'w'; else sum += *g;
    }
    if (sigsetjmp(back, 1) == 0) {
        if (write) { *p = 'w'; printf("%s: written\n", what); }
        else printf("%s: read %d\n", what, *p);
        return;
    }
    printf("%s: signal %d, code %d, at +%ld\n", what, got, code, (long)(addr - base));
}

int main(void) {
    setvbuf(stdout, 0, _IONBF, 0);
    struct sigaction sa = { .sa_sigaction = on_fault, .sa_flags = SA_SIGINFO | SA_NODEFER };
    sigaction(SIGSEGV, &sa, 0);
    sigaction(SIGBUS, &sa, 0);
    char name[] = "/tmp/r64m-file-end-XXXXXX";
    int fd = mkstemp(name);
    unlink(name);
    char text[5000];
    memset(text, 'a', sizeof text);
    write(fd, text, sizeof text);

    char *priv = mmap(0, 3 * PAGE, PROT_READ | PROT_WRITE, MAP_PRIVATE, fd, 0);
    char *shared = mmap(0, 3 * PAGE, PROT_READ | PROT_WRITE, MAP_SHARED, fd, 0);
    char *maps[2] = { priv, shared };
    for (int i = 0; i < 2; i++) {
        const char *kind = i ? "shared" : "private";
        char what[80];
        snprintf(what, sizeof what, "%s, the last byte of the file", kind);
        touch(what, maps[i], 0, 4999, 0);
        snprintf(what, sizeof what, "%s, the byte after it", kind);
        touch(what, maps[i], 0, 5000, 0);
        snprintf(what, sizeof what, "%s, the last byte of its page", kind);
        touch(what, maps[i], 0, 2 * PAGE - 1, 0);
        snprintf(what, sizeof what, "%s, the page beyond, read", kind);
        touch(what, maps[i], 0, 2 * PAGE + 10, 0);
        snprintf(what, sizeof what, "%s, the page beyond, written", kind);
        touch(what, maps[i], 1, 2 * PAGE + 10, 1);
    }
    shared[5000] = 'z';
    char after[2] = { 0 };
    pread(fd, after, 1, 5000);
    printf("written after the end through the shared mapping: the file is %ld bytes, and the byte read as '%s'\n",
           (long)lseek(fd, 0, SEEK_END), after[0] ? after : "");

    ftruncate(fd, 2 * PAGE + 100);
    touch("the file made longer, shared, the page beyond", shared, 0, 2 * PAGE + 10, 0);
    touch("the file made longer, private, the page beyond, written", priv, 1, 2 * PAGE + 20, 1);
    ftruncate(fd, 100);
    touch("the file made shorter, shared, the second page", shared, 0, PAGE + 10, 0);
    touch("the file made shorter, private, the second page", priv, 0, PAGE + 30, 0);
    touch("the file made shorter, private, a page it wrote", priv, 0, 2 * PAGE + 20, 0);

    char *beyond = mmap(0, PAGE, PROT_READ, MAP_PRIVATE, fd, 4 * PAGE);
    printf("a mapping wholly beyond the end: %s\n", beyond == MAP_FAILED ? "refused" : "made");
    if (beyond != MAP_FAILED) touch("  read", beyond, (long)(priv - beyond), 0, 0);
    return 0;
}
