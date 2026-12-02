/* A robust mutex whose owner is killed by another process (SIGKILL), and one whose
 * owner is ended by a signal from another that it does nothing about (SIGTERM):
 * the owner runs nothing more, and the kernel hands the lock on with EOWNERDEAD.
 * (The owner ending by its own doing is `robust.c`.) */
#define _GNU_SOURCE
#include <errno.h>
#include <pthread.h>
#include <signal.h>
#include <stdio.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

struct shared {
    pthread_mutex_t lock;
    volatile int held;
};

int main(void) {
    setvbuf(stdout, 0, _IONBF, 0);
    struct shared *s = mmap(0, sizeof *s, PROT_READ | PROT_WRITE, MAP_SHARED | MAP_ANONYMOUS, -1, 0);
    if (s == MAP_FAILED) { perror("mmap"); return 1; }
    int signals[2] = { SIGKILL, SIGTERM };
    for (int i = 0; i < 2; i++) {
        pthread_mutexattr_t a;
        pthread_mutexattr_init(&a);
        pthread_mutexattr_setpshared(&a, PTHREAD_PROCESS_SHARED);
        pthread_mutexattr_setrobust(&a, PTHREAD_MUTEX_ROBUST);
        memset(s, 0, sizeof *s);
        pthread_mutex_init(&s->lock, &a);
        pid_t child = fork();
        if (child == 0) {
            pthread_mutex_lock(&s->lock);
            s->held = 1;
            for (;;) pause();
        }
        while (!s->held) usleep(1000);
        kill(child, signals[i]);
        int st;
        waitpid(child, &st, 0);
        /* Not for ever: where the lock is not handed on, say so and go on. */
        struct timespec until;
        clock_gettime(CLOCK_REALTIME, &until);
        until.tv_sec += 3;
        int e = pthread_mutex_timedlock(&s->lock, &until);
        printf("the owner ended by signal %d: the next lock says %s\n", WIFSIGNALED(st) ? WTERMSIG(st) : -1,
               e == EOWNERDEAD ? "EOWNERDEAD" : e == ETIMEDOUT ? "nothing in three seconds" : e == 0 ? "0" : "another error");
        if (e == EOWNERDEAD) { pthread_mutex_consistent(&s->lock); pthread_mutex_unlock(&s->lock); }
    }
    return 0;
}
