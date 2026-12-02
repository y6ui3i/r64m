/* futex, operation by operation (R156): waits that are refused or run out, wakes
 * and how many they say, bitsets, requeueing, the operation on a second word,
 * priority inheritance, a word shared by two processes. Each waiter is a
 * thread; what is said is what the calls answered and how many were woken. */
#define _GNU_SOURCE
#include <errno.h>
#include <pthread.h>
#include <stdatomic.h>
#include <stdint.h>
#include <stdio.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/syscall.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

/* What <linux/futex.h> says, written here: Alpine's image has no headers of Linux. */
#define FUTEX_WAIT 0
#define FUTEX_WAKE 1
#define FUTEX_REQUEUE 3
#define FUTEX_CMP_REQUEUE 4
#define FUTEX_WAKE_OP 5
#define FUTEX_LOCK_PI 6
#define FUTEX_UNLOCK_PI 7
#define FUTEX_TRYLOCK_PI 8
#define FUTEX_WAIT_BITSET 9
#define FUTEX_WAKE_BITSET 10
#define FUTEX_PRIVATE_FLAG 128
#define FUTEX_CLOCK_REALTIME 256
#define FUTEX_WAIT_PRIVATE (FUTEX_WAIT | FUTEX_PRIVATE_FLAG)
#define FUTEX_WAKE_PRIVATE (FUTEX_WAKE | FUTEX_PRIVATE_FLAG)
#define FUTEX_BITSET_MATCH_ANY 0xffffffff
#define FUTEX_WAITERS 0x80000000
#define FUTEX_TID_MASK 0x3fffffff
#define FUTEX_OP_SET 0
#define FUTEX_OP_CMP_EQ 0
#define FUTEX_OP(op, oparg, cmp, cmparg) ((((op) & 0xf) << 28) | (((cmp) & 0xf) << 24) | (((oparg) & 0xfff) << 12) | ((cmparg) & 0xfff))

static long futex(volatile uint32_t *word, int op, uint32_t val, const void *timeout_or_val2, volatile uint32_t *word2, uint32_t val3) {
    return syscall(SYS_futex, word, op, val, timeout_or_val2, word2, val3);
}

static void say(const char *what, long r) {
    if (r < 0) printf("%s: errno %d\n", what, errno);
    else printf("%s: %ld\n", what, r);
}

static volatile uint32_t w1, w2;
static atomic_int woke, ready;

struct wait { volatile uint32_t *word; int op; uint32_t bits; };

static void *waiter(void *a) {
    struct wait *w = a;
    atomic_fetch_add(&ready, 1);
    long r = futex(w->word, w->op, 0, 0, 0, w->bits);
    if (r == 0) atomic_fetch_add(&woke, 1);
    return 0;
}

/* Starts `n` waiters on `word` and waits until all are asleep there (the kernel's
 * count of waiters is not to be seen, so: started, and a moment given). */
static void start(pthread_t *t, struct wait *w, int n) {
    atomic_store(&ready, 0);
    for (int i = 0; i < n; i++) pthread_create(&t[i], 0, waiter, &w[i]);
    while (atomic_load(&ready) < n) usleep(1000);
    usleep(100000);
}

static volatile uint32_t pi;
static volatile int inside;
static pthread_mutex_t pim;
static long counted;

static void *pi_locker(void *a) {
    long r = futex(&pi, FUTEX_LOCK_PI, 0, 0, 0, 0);
    if (r == 0) {
        inside = 1;
        futex(&pi, FUTEX_UNLOCK_PI, 0, 0, 0, 0);
    }
    return (void *)r;
}

static void *pim_adder(void *a) {
    for (int i = 0; i < 10000; i++) {
        pthread_mutex_lock(&pim);
        counted++;
        pthread_mutex_unlock(&pim);
    }
    return 0;
}

int main(void) {
    setvbuf(stdout, 0, _IONBF, 0);
    struct timespec brief = { 0, 20000000 };
    w1 = 5;
    say("FUTEX_WAIT for a value not there", futex(&w1, FUTEX_WAIT, 4, 0, 0, 0));
    say("FUTEX_WAIT for 20 ms", futex(&w1, FUTEX_WAIT, 5, &brief, 0, 0));
    say("FUTEX_WAIT_PRIVATE for 20 ms", futex(&w1, FUTEX_WAIT_PRIVATE, 5, &brief, 0, 0));
    struct timespec now;
    clock_gettime(CLOCK_MONOTONIC, &now);
    now.tv_nsec += 20000000;
    if (now.tv_nsec >= 1000000000) { now.tv_sec++; now.tv_nsec -= 1000000000; }
    say("FUTEX_WAIT_BITSET until a moment of CLOCK_MONOTONIC", futex(&w1, FUTEX_WAIT_BITSET, 5, &now, 0, FUTEX_BITSET_MATCH_ANY));
    clock_gettime(CLOCK_REALTIME, &now);
    now.tv_nsec += 20000000;
    if (now.tv_nsec >= 1000000000) { now.tv_sec++; now.tv_nsec -= 1000000000; }
    say("FUTEX_WAIT_BITSET until a moment of CLOCK_REALTIME", futex(&w1, FUTEX_WAIT_BITSET | FUTEX_CLOCK_REALTIME, 5, &now, 0, FUTEX_BITSET_MATCH_ANY));
    say("FUTEX_WAIT_BITSET with no bits", futex(&w1, FUTEX_WAIT_BITSET, 5, &brief, 0, 0));
    say("FUTEX_WAKE with none waiting", futex(&w1, FUTEX_WAKE, 10, 0, 0, 0));

    pthread_t t[4];
    struct wait w[4];
    w1 = 0;
    for (int i = 0; i < 3; i++) w[i] = (struct wait){ &w1, FUTEX_WAIT, 0 };
    atomic_store(&woke, 0);
    start(t, w, 3);
    say("FUTEX_WAKE 1 of 3", futex(&w1, FUTEX_WAKE, 1, 0, 0, 0));
    say("FUTEX_WAKE all", futex(&w1, FUTEX_WAKE, 100, 0, 0, 0));
    for (int i = 0; i < 3; i++) pthread_join(t[i], 0);
    printf("  woken: %d\n", atomic_load(&woke));

    /* Bitsets. */
    w[0] = (struct wait){ &w1, FUTEX_WAIT_BITSET, 1 };
    w[1] = (struct wait){ &w1, FUTEX_WAIT_BITSET, 2 };
    atomic_store(&woke, 0);
    start(t, w, 2);
    say("FUTEX_WAKE_BITSET of bit 2", futex(&w1, FUTEX_WAKE_BITSET, 10, 0, 0, 2));
    say("FUTEX_WAKE_BITSET of bit 4", futex(&w1, FUTEX_WAKE_BITSET, 10, 0, 0, 4));
    say("FUTEX_WAKE_BITSET of bit 1", futex(&w1, FUTEX_WAKE_BITSET, 10, 0, 0, 1));
    for (int i = 0; i < 2; i++) pthread_join(t[i], 0);

    /* Requeue: four on w1; one woken, two moved to w2, one left. */
    w1 = 0;
    w2 = 0;
    for (int i = 0; i < 4; i++) w[i] = (struct wait){ &w1, FUTEX_WAIT, 0 };
    atomic_store(&woke, 0);
    start(t, w, 4);
    say("FUTEX_CMP_REQUEUE with the value not there", futex(&w1, FUTEX_CMP_REQUEUE, 1, (void *)2, &w2, 9));
    say("FUTEX_CMP_REQUEUE: woken and moved", futex(&w1, FUTEX_CMP_REQUEUE, 1, (void *)2, &w2, 0));
    usleep(50000);
    say("FUTEX_WAKE of the second word", futex(&w2, FUTEX_WAKE, 100, 0, 0, 0));
    say("FUTEX_REQUEUE of what is left", futex(&w1, FUTEX_REQUEUE, 0, (void *)100, &w2, 0));
    say("FUTEX_WAKE of the second word", futex(&w2, FUTEX_WAKE, 100, 0, 0, 0));
    for (int i = 0; i < 4; i++) pthread_join(t[i], 0);
    printf("  woken: %d\n", atomic_load(&woke));

    /* Wake-op: one waiter on each word; w2 is set to 7 by the operation, and
     * its waiter woken if what it was is 0. */
    w1 = 0;
    w2 = 0;
    w[0] = (struct wait){ &w1, FUTEX_WAIT, 0 };
    w[1] = (struct wait){ &w2, FUTEX_WAIT, 0 };
    atomic_store(&woke, 0);
    start(t, w, 2);
    say("FUTEX_WAKE_OP", futex(&w1, FUTEX_WAKE_OP, 1, (void *)1, &w2, FUTEX_OP(FUTEX_OP_SET, 7, FUTEX_OP_CMP_EQ, 0)));
    printf("  the second word: %u\n", w2);
    for (int i = 0; i < 2; i++) pthread_join(t[i], 0);
    printf("  woken: %d\n", atomic_load(&woke));

    /* Priority inheritance. */
    pid_t me = (pid_t)syscall(SYS_gettid);
    say("FUTEX_LOCK_PI", futex(&pi, FUTEX_LOCK_PI, 0, 0, 0, 0));
    printf("  the word is this thread's number: %d\n", (pi & FUTEX_TID_MASK) == (uint32_t)me);
    say("FUTEX_TRYLOCK_PI by its owner", futex(&pi, FUTEX_TRYLOCK_PI, 0, 0, 0, 0));
    pthread_t pt;
    pthread_create(&pt, 0, pi_locker, 0);
    usleep(100000);
    printf("  another thread waits: the word says so %d, it is inside %d\n", (pi & FUTEX_WAITERS) != 0, inside);
    say("FUTEX_UNLOCK_PI", futex(&pi, FUTEX_UNLOCK_PI, 0, 0, 0, 0));
    void *r;
    pthread_join(pt, &r);
    printf("  the other got it: %ld, it was inside %d, the word after %u\n", (long)r, inside, pi);
    say("FUTEX_UNLOCK_PI of a word not this thread's", futex(&pi, FUTEX_UNLOCK_PI, 0, 0, 0, 0));
    pthread_mutexattr_t ma;
    pthread_mutexattr_init(&ma);
    pthread_mutexattr_setprotocol(&ma, PTHREAD_PRIO_INHERIT);
    pthread_mutex_init(&pim, &ma);
    pthread_t adders[4];
    for (int i = 0; i < 4; i++) pthread_create(&adders[i], 0, pim_adder, 0);
    for (int i = 0; i < 4; i++) pthread_join(adders[i], 0);
    printf("a mutex of priority inheritance, four threads: %ld\n", counted);

    /* A word in memory shared by two processes. */
    volatile uint32_t *shared = mmap(0, 4096, PROT_READ | PROT_WRITE, MAP_SHARED | MAP_ANONYMOUS, -1, 0);
    *shared = 0;
    pid_t child = fork();
    if (child == 0) {
        long rr = futex(shared, FUTEX_WAIT, 0, 0, 0, 0);
        _exit(rr == 0 && *shared == 1 ? 0 : 1);
    }
    usleep(300000);
    *shared = 1;
    say("FUTEX_WAKE of a word shared with a child", futex(shared, FUTEX_WAKE, 1, 0, 0, 0));
    int status;
    waitpid(child, &status, 0);
    printf("  the child: %d\n", WEXITSTATUS(status));
    say("FUTEX_WAKE_PRIVATE of it (not the same)", futex(shared, FUTEX_WAKE_PRIVATE, 1, 0, 0, 0));
    say("futex operation 99", futex(&w1, 99, 0, 0, 0, 0));
    return 0;
}
