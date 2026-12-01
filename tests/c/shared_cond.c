/* A mutex and a condition variable in shared memory, between a process and its
 * child: they take turns a thousand times each, one waiting for the other. */
#include <pthread.h>
#include <stdio.h>
#include <sys/mman.h>
#include <sys/wait.h>
#include <unistd.h>

struct shared {
    pthread_mutex_t lock;
    pthread_cond_t changed;
    int turn;
    long turns;
    long out_of_turn;
};

static void take_turns(struct shared *s, int me) {
    for (int n = 0; n < 1000; n++) {
        pthread_mutex_lock(&s->lock);
        while (s->turn != me) pthread_cond_wait(&s->changed, &s->lock);
        if (s->turns % 2 != me) s->out_of_turn++;
        s->turns++;
        s->turn = !me;
        pthread_cond_signal(&s->changed);
        pthread_mutex_unlock(&s->lock);
    }
}

int main(void) {
    struct shared *s = mmap(0, sizeof *s, PROT_READ | PROT_WRITE, MAP_SHARED | MAP_ANONYMOUS, -1, 0);
    if (s == MAP_FAILED) { perror("mmap"); return 1; }
    pthread_mutexattr_t ma;
    pthread_condattr_t ca;
    pthread_mutexattr_init(&ma);
    pthread_condattr_init(&ca);
    pthread_mutexattr_setpshared(&ma, PTHREAD_PROCESS_SHARED);
    pthread_condattr_setpshared(&ca, PTHREAD_PROCESS_SHARED);
    pthread_mutex_init(&s->lock, &ma);
    pthread_cond_init(&s->changed, &ca);
    pid_t child = fork();
    if (child < 0) { perror("fork"); return 1; }
    if (child == 0) {
        take_turns(s, 1);
        _exit(0);
    }
    take_turns(s, 0);
    int st = -1;
    waitpid(child, &st, 0);
    printf("turns %ld, out of turn %ld, the child ended with %d\n", s->turns, s->out_of_turn, WIFEXITED(st) ? WEXITSTATUS(st) : -1);
    return 0;
}
