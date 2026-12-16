/* The order of memory between threads, by the small programs it is told with
 * (R266). x86-64 keeps each thread's stores in order and its loads in order, and
 * a locked instruction or MFENCE lets no store wait behind it; a processor with a
 * weaker order shows outcomes here that x86-64 never does. Two to four threads are
 * let go together, round after round, and the outcomes x86-64 forbids are counted.
 *  1. MP: x = 1, y = 1 | y read, x read. Never y 1 and then x 0.
 *  2. SB with MFENCE: x = 1, MFENCE, y read | y = 1, MFENCE, x read. Never both 0.
 *  3. SB by XCHG: x exchanged for 1, y read | y exchanged for 1, x read. Never both 0.
 *  4. SB with a locked addition of nothing to the stack between. Never both 0.
 *  5. LB: x read, y = 1 | y read, x = 1. Never both 1.
 *  6. 2+2W: x = 1, y = 2 | y = 1, x = 2. Never x 1 and y 1 at the end.
 *  7. S: x = 2, y = 1 | y read, x = 1. Never y read as 1 and x 2 at the end.
 *  8. IRIW: x = 1 | y = 1 | x read, y read | y read, x read. Never 1 0 and 1 0.
 * (Built for another processor the fences are nothing and XCHG a store: what such
 * a processor shows by itself is seen with the same file.)
 * With ACROSS (R271) x and y each lie across a line of 16 bytes, at no multiple
 * of 8: an arm64 host refuses its ordered loads and stores there, and what r64m
 * makes of them in their stead is held to the same.
 * With STRINGS (R293) one of a thread's two stores is made by STOSQ, which r64m's
 * interpreter runs between two blocks, the second in one round and the first in
 * the next. */
#define _GNU_SOURCE
#include <pthread.h>
#include <sched.h>
#include <stdio.h>

#ifndef ROUNDS
#define ROUNDS 5000
#endif
enum { THREADS = 4, TESTS = 8 };
#ifdef ACROSS
static struct { char before[12]; volatile long v; char apart[108]; } __attribute__((packed, aligned(128))) X, Y;
static struct { volatile long v; char apart[120]; } __attribute__((aligned(128))) now, ended, got[THREADS][2];
#else
static struct { volatile long v; char apart[120]; } __attribute__((aligned(128))) X, Y, now, ended, got[THREADS][2];
#endif
#define x X.v
#define y Y.v
static int test;

#ifdef __x86_64__
static inline void fence(void) { __asm__ volatile("mfence" : : : "memory"); }
static inline void swap_in(volatile long *p) { long one = 1; __asm__ volatile("xchgq %0, (%1)" : "+r"(one) : "r"(p) : "memory"); }
static inline void locked(void) { __asm__ volatile("lock addl $0, (%%rsp)" : : : "memory", "cc"); }
#else
static inline void fence(void) {}
static inline void swap_in(volatile long *p) { *p = 1; }
static inline void locked(void) {}
#endif

#if defined(STRINGS) && defined(__x86_64__)
static inline void put(volatile long *p, long v, int by_string) {
    if (by_string) __asm__ volatile("stosq" : "+D"(p) : "a"(v) : "memory");
    else *p = v;
}
#else
static inline void put(volatile long *p, long v, int by_string) { (void)by_string; *p = v; }
#endif

static inline void body(int id, int odd) {
    long a = 0, b = 0;
    switch (test * 4 + id) {
    case 0: put(&x, 1, !odd); put(&y, 1, odd); break;
    case 1: a = y; b = x; break;
    case 4: x = 1; fence(); a = y; break;
    case 5: y = 1; fence(); a = x; break;
    case 8: swap_in(&x); a = y; break;
    case 9: swap_in(&y); a = x; break;
    case 12: x = 1; locked(); a = y; break;
    case 13: y = 1; locked(); a = x; break;
    case 16: a = x; put(&y, 1, odd); break;
    case 17: a = y; put(&x, 1, odd); break;
    case 20: put(&x, 1, !odd); put(&y, 2, odd); break;
    case 21: put(&y, 1, !odd); put(&x, 2, odd); break;
    case 24: put(&x, 2, !odd); put(&y, 1, odd); break;
    case 25: a = y; put(&x, 1, odd); break;
    case 28: x = 1; break;
    case 29: y = 1; break;
    case 30: a = x; b = y; break;
    case 31: a = y; b = x; break;
    }
    got[id][0].v = a;
    got[id][1].v = b;
}

static void wait_for(volatile long *p, long v) {
    for (long n = 0; *p != v; n++)
        if (n % 64 == 63) sched_yield();
}

static void *worker(void *arg) {
    int id = (int)(long)arg;
    for (long k = 1; k <= ROUNDS; k++) {
        wait_for(&now.v, k);
        /* A few turns of nothing, different each round and for each thread. */
        for (volatile long idle = (k * 7 + id * 13) % 24; idle > 0; idle--) ;
        body(id, k & 1);
        __sync_fetch_and_add(&ended.v, 1);
    }
    return 0;
}

int main(void) {
    static const char *name[TESTS] = {"MP", "SB with MFENCE", "SB by XCHG", "SB with a locked addition", "LB", "2+2W", "S", "IRIW"};
    for (test = 0; test < TESTS; test++) {
        pthread_t t[THREADS];
        long forbidden = 0;
        now.v = 0;
        for (long i = 0; i < THREADS; i++) pthread_create(&t[i], 0, worker, (void *)i);
        for (long k = 1; k <= ROUNDS; k++) {
            x = 0;
            y = 0;
            ended.v = 0;
            __sync_synchronize();
            now.v = k;
            wait_for(&ended.v, THREADS);
            long a0 = got[0][0].v, a1 = got[1][0].v, b1 = got[1][1].v;
            switch (test) {
            case 0: forbidden += a1 == 1 && b1 == 0; break;
            case 1: case 2: case 3: forbidden += a0 == 0 && a1 == 0; break;
            case 4: forbidden += a0 == 1 && a1 == 1; break;
            case 5: forbidden += x == 1 && y == 1; break;
            case 6: forbidden += a1 == 1 && x == 2; break;
            case 7: forbidden += got[2][0].v == 1 && got[2][1].v == 0 && got[3][0].v == 1 && got[3][1].v == 0; break;
            }
        }
        for (int i = 0; i < THREADS; i++) pthread_join(t[i], 0);
        printf("%d. %s: forbidden %ld of %d\n", test + 1, name[test], forbidden, ROUNDS);
    }
    return 0;
}
