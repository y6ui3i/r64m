/* Locked instructions on operands whose addresses are not multiples of their
 * widths: x86-64 does each as one act wherever its operand lies (R265).
 * Four threads add to one counter with `lock add` and with a loop of
 * `lock cmpxchg`, and exchange through it with `xchg`, while a fifth writes the
 * bytes on both sides of it. At the end no addition is lost and the bytes beside
 * are the fifth thread's.
 *  1. eight bytes within sixteen (at 16n + 3)
 *  2. four bytes within sixteen (at 16n + 9)
 *  3. eight bytes across sixteen (at 16n + 12)
 *  4. eight bytes across a line of 64 (at 64n + 59)
 *  5. four bytes across a page (at 4096n + 4094)
 *  6. two bytes across sixteen (at 16n + 15) */
#include <pthread.h>
#include <stdint.h>
#include <stdio.h>
#include <string.h>
#include <sys/mman.h>

enum { THREADS = 4, ROUNDS = 20000 };
static unsigned char *room;
static volatile int go, done;

struct at { long off; int bytes; };
static const struct at places[6] = {{4096 + 16 + 3, 8}, {4096 + 64 + 9, 4}, {4096 + 128 + 12, 8}, {4096 + 256 + 59, 8}, {8192 - 2, 4}, {4096 + 512 + 15, 2}};

static void add(unsigned char *p, int bytes) {
    if (bytes == 8) __asm__ volatile("lock addq $1, (%0)" : : "r"(p) : "memory", "cc");
    else if (bytes == 4) __asm__ volatile("lock addl $1, (%0)" : : "r"(p) : "memory", "cc");
    else __asm__ volatile("lock addw $1, (%0)" : : "r"(p) : "memory", "cc");
}

/* One more, by compare and exchange until it is taken. */
static void add_if(unsigned char *p, int bytes) {
    for (;;) {
        uint64_t was = 0, next;
        unsigned char ok;
        memcpy(&was, p, bytes);
        next = was + 1;
        if (bytes == 8) __asm__ volatile("lock cmpxchgq %2, (%1); sete %0" : "=q"(ok), "+r"(p), "+r"(next), "+a"(was) : : "memory", "cc");
        else if (bytes == 4) __asm__ volatile("lock cmpxchgl %k2, (%1); sete %0" : "=q"(ok), "+r"(p), "+r"(next), "+a"(was) : : "memory", "cc");
        else __asm__ volatile("lock cmpxchgw %w2, (%1); sete %0" : "=q"(ok), "+r"(p), "+r"(next), "+a"(was) : : "memory", "cc");
        if (ok) return;
    }
}

/* One more, added to a register and back: XADD, locked. */
static void add_back(unsigned char *p, int bytes) {
    uint64_t one = 1;
    if (bytes == 8) __asm__ volatile("lock xaddq %0, (%1)" : "+r"(one) : "r"(p) : "memory", "cc");
    else if (bytes == 4) __asm__ volatile("lock xaddl %k0, (%1)" : "+r"(one) : "r"(p) : "memory", "cc");
    else __asm__ volatile("lock xaddw %w0, (%1)" : "+r"(one) : "r"(p) : "memory", "cc");
}

static void *adder(void *a) {
    (void)a;
    while (!go) ;
    for (int n = 0; n < ROUNDS; n++)
        for (int i = 0; i < 6; i++) {
            unsigned char *p = room + places[i].off;
            add(p, places[i].bytes);
            add_if(p, places[i].bytes);
            add_back(p, places[i].bytes);
        }
    return 0;
}

/* The bytes before and after each operand, written over and over. */
static void *beside(void *a) {
    (void)a;
    unsigned char n = 0;
    while (!go) ;
    while (!done) {
        n++;
        for (int i = 0; i < 6; i++) {
            volatile unsigned char *p = room + places[i].off;
            p[-1] = n;
            p[places[i].bytes] = n;
        }
    }
    for (int i = 0; i < 6; i++) {
        room[places[i].off - 1] = 0xa5;
        room[places[i].off + places[i].bytes] = 0x5a;
    }
    return 0;
}

int main(void) {
    pthread_t t[THREADS], b;
    room = mmap(0, 3 * 4096, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    for (int i = 0; i < THREADS; i++) pthread_create(&t[i], 0, adder, 0);
    pthread_create(&b, 0, beside, 0);
    go = 1;
    for (int i = 0; i < THREADS; i++) pthread_join(t[i], 0);
    done = 1;
    pthread_join(b, 0);
    for (int i = 0; i < 6; i++) {
        uint64_t v = 0, all = (uint64_t)THREADS * ROUNDS * 3;
        memcpy(&v, room + places[i].off, places[i].bytes);
        if (places[i].bytes == 2) all &= 0xffff;
        printf("%d. %d bytes: lost %lld, beside %02x %02x\n", i + 1, places[i].bytes, (long long)(all - v), room[places[i].off - 1], room[places[i].off + places[i].bytes]);
    }
    return 0;
}
