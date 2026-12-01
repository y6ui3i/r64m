/* What threads share and what they do not, without locks where x86-64 needs none.
 *  1. A value one thread writes is the value another reads next.
 *  2. Two stores are seen in the order they were made: a reader that sees the
 *     second has the first (x86-64 keeps stores in order and loads in order; a
 *     CPU that does not could show the second without the first).
 *  3. A variable of each thread's own (__thread) is each thread's own.
 *  4. Two bytes side by side, each written by its own thread: neither spoils the
 *     other.
 *  5. What is to be done once (pthread_once) is done once, by eight threads.
 *  6. A thread writes through a pointer into another's stack. */
#include <pthread.h>
#include <semaphore.h>
#include <stdio.h>

static volatile long handed;
static sem_t there, back;

static void *echo(void *a) {
    long wrong = 0;
    for (long n = 1; n <= 2000; n++) {
        sem_wait(&there);
        if (handed != n) wrong++;
        handed = -n;
        sem_post(&back);
    }
    return (void *)wrong;
}

static volatile long first, second;
static volatile int writing = 1;
#define STORES 3000000

static void *stores(void *a) {
    for (long n = 1; n <= STORES; n++) {
        first = n;
        second = n;
    }
    writing = 0;
    return 0;
}

static void *loads(void *a) {
    long broken = 0;
    while (writing) {
        long s = second;
        long f = first;
        if (f < s) broken++;
    }
    return (void *)broken;
}

static __thread long mine = 7;

static void *own(void *a) {
    long wrong = mine != 7;
    for (long n = 0; n < 100000; n++) mine += (long)a;
    wrong += mine != 7 + 100000 * (long)a;
    return (void *)wrong;
}

static struct { volatile unsigned char a, b; } beside;

static void *bump_a(void *x) { for (int n = 0; n < 1000000; n++) beside.a++; return 0; }
static void *bump_b(void *x) { for (int n = 0; n < 1000003; n++) beside.b++; return 0; }

static pthread_once_t once = PTHREAD_ONCE_INIT;
static long done_once;
static void the_once(void) { __sync_fetch_and_add(&done_once, 1); }
static void *calls_once(void *a) { pthread_once(&once, the_once); return 0; }

static void *writes_there(void *p) { *(long *)p = 0x1234567890abcdef; return 0; }

int main(void) {
    pthread_t t[8];
    void *r;

    sem_init(&there, 0, 0);
    sem_init(&back, 0, 0);
    pthread_create(&t[0], 0, echo, 0);
    long wrong = 0;
    for (long n = 1; n <= 2000; n++) {
        handed = n;
        sem_post(&there);
        sem_wait(&back);
        if (handed != -n) wrong++;
    }
    pthread_join(t[0], &r);
    printf("1. handed over 2000 times each way, wrong %ld\n", wrong + (long)r);

    pthread_create(&t[0], 0, loads, 0);
    pthread_create(&t[1], 0, stores, 0);
    pthread_join(t[1], 0);
    pthread_join(t[0], &r);
    printf("2. the second store seen without the first %ld times, and at the end %ld %ld\n", (long)r, first, second);

    wrong = 0;
    for (long i = 0; i < 4; i++) pthread_create(&t[i], 0, own, (void *)(i + 1));
    for (int i = 0; i < 4; i++) { pthread_join(t[i], &r); wrong += (long)r; }
    printf("3. each thread's own, wrong %ld, and the first thread's is still %ld\n", wrong, mine);

    pthread_create(&t[0], 0, bump_a, 0);
    pthread_create(&t[1], 0, bump_b, 0);
    pthread_join(t[0], 0);
    pthread_join(t[1], 0);
    printf("4. the two bytes %d %d\n", beside.a, beside.b);

    for (int i = 0; i < 8; i++) pthread_create(&t[i], 0, calls_once, 0);
    for (int i = 0; i < 8; i++) pthread_join(t[i], 0);
    printf("5. done once: %ld\n", done_once);

    long here = 0;
    pthread_create(&t[0], 0, writes_there, &here);
    pthread_join(t[0], 0);
    printf("6. written into this stack: %lx\n", here);
    return 0;
}
