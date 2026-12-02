/* The ends of stacks (R142).
 *  1. The first thread's stack used to 7 MB of its 8.
 *  2. The first thread's stack used past its end, in a child: SIGSEGV, taken by
 *     a handler on a stack of its own (sigaltstack), at a depth past 7 MB; and
 *     with no stack of its own for the handler, the child is killed by SIGSEGV.
 *  3. A thread's stack of 256 KB, used to 200 KB; and used past its end, into
 *     the guard page below it, in a child: SIGSEGV with SEGV_ACCERR, taken on the
 *     thread's own signal stack. */
#define _GNU_SOURCE
#include <pthread.h>
#include <signal.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/wait.h>
#include <unistd.h>

#define FRAME 1024

static volatile long deepest;
static char *volatile top;

/* Uses `depth` frames of about FRAME bytes; `forever` does not stop. */
static long down(long depth, int forever) {
    volatile char frame[FRAME];
    frame[0] = (char)depth;
    frame[FRAME - 1] = (char)depth;
    char *here = (char *)frame;
    if (top - here > deepest) deepest = top - here;
    if (depth == 0 && !forever) return frame[0];
    return down(depth - 1, forever) + frame[FRAME - 1];
}

static char altstack[64 * 1024];

static void on_overflow(int s, siginfo_t *i, void *u) {
    char here;
    int on_its_own = &here >= altstack && &here < altstack + sizeof altstack;
    printf("  SIGSEGV, code %d, on a stack of its own: %s, deeper than %s\n", i->si_code, on_its_own ? "yes" : "no",
           deepest > 7l << 20 ? "7 MB" : deepest > 200l << 10 ? "200 KB" : "neither");
    _exit(0);
}

static void handle_on_own_stack(void) {
    stack_t ss = { .ss_sp = altstack, .ss_size = sizeof altstack };
    sigaltstack(&ss, 0);
    struct sigaction sa = { .sa_sigaction = on_overflow, .sa_flags = SA_SIGINFO | SA_ONSTACK };
    sigaction(SIGSEGV, &sa, 0);
}

static void ended(const char *what, pid_t child) {
    int status;
    waitpid(child, &status, 0);
    if (WIFSIGNALED(status)) printf("%s: killed by signal %d\n", what, WTERMSIG(status));
    else printf("%s: ended with %d\n", what, WEXITSTATUS(status));
}

static void *in_thread(void *forever) {
    char here;
    top = &here;
    deepest = 0;
    if (forever) handle_on_own_stack();
    long r = down(forever ? 1 : 200, forever != 0);
    return (void *)r;
}

static void thread_of(size_t size, int forever) {
    pthread_attr_t a;
    pthread_attr_init(&a);
    pthread_attr_setstacksize(&a, size);
    pthread_t t;
    pthread_create(&t, &a, in_thread, (void *)(long)forever);
    void *r;
    pthread_join(t, &r);
    printf("a thread's stack of %zu KB used to %s: %s\n", size >> 10, deepest > 200l << 10 ? "200 KB" : "less", "ok");
}

int main(void) {
    setvbuf(stdout, 0, _IONBF, 0);
    char here;
    top = &here;

    /* 1. */
    down(7200, 0);
    printf("the first thread's stack used to %s\n", deepest > 7l << 20 ? "7 MB" : "less than 7 MB");

    /* 2. */
    pid_t child = fork();
    if (child == 0) {
        handle_on_own_stack();
        deepest = 0;
        down(1, 1);
        _exit(1);
    }
    ended("past the first thread's end, with a handler", child);
    child = fork();
    if (child == 0) {
        struct sigaction sa = { .sa_sigaction = on_overflow, .sa_flags = SA_SIGINFO };
        sigaction(SIGSEGV, &sa, 0);
        down(1, 1);
        _exit(1);
    }
    ended("past the first thread's end, with a handler on that stack", child);

    /* 3. */
    thread_of(256 << 10, 0);
    child = fork();
    if (child == 0) {
        thread_of(256 << 10, 1);
        _exit(1);
    }
    ended("past a thread's end, with a handler", child);
    return 0;
}
