/* A mutex in memory that four processes share (PTHREAD_PROCESS_SHARED): each takes
 * it ten thousand times, reads a counter, does a little, and writes it back one
 * more. Without the exclusion the counter comes out short. */
#include <pthread.h>
#include <stdio.h>
#include <sys/mman.h>
#include <sys/wait.h>
#include <unistd.h>

struct shared {
    pthread_mutex_t lock;
    long counter;
    long in_it;
    long seen_two;
};

int main(void) {
    struct shared *s = mmap(0, sizeof *s, PROT_READ | PROT_WRITE, MAP_SHARED | MAP_ANONYMOUS, -1, 0);
    if (s == MAP_FAILED) { perror("mmap"); return 1; }
    pthread_mutexattr_t a;
    pthread_mutexattr_init(&a);
    if (pthread_mutexattr_setpshared(&a, PTHREAD_PROCESS_SHARED)) { puts("no shared mutex"); return 1; }
    pthread_mutex_init(&s->lock, &a);
    pid_t child[4];
    for (int i = 0; i < 4; i++) {
        child[i] = fork();
        if (child[i] < 0) { perror("fork"); return 1; }
        if (child[i] == 0) {
            for (int n = 0; n < 10000; n++) {
                pthread_mutex_lock(&s->lock);
                if (__sync_add_and_fetch(&s->in_it, 1) != 1) s->seen_two++;
                long v = s->counter;
                for (volatile int k = 0; k < 20; k++) {}
                s->counter = v + 1;
                __sync_sub_and_fetch(&s->in_it, 1);
                pthread_mutex_unlock(&s->lock);
            }
            _exit(i + 10);
        }
    }
    int sum = 0;
    for (int i = 0; i < 4; i++) {
        int st;
        if (waitpid(child[i], &st, 0) == child[i] && WIFEXITED(st)) sum += WEXITSTATUS(st);
    }
    printf("counter %ld, two inside at once %ld times, the children's codes add to %d\n", s->counter, s->seen_two, sum);
    return 0;
}
