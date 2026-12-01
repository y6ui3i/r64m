/* Semaphores in shared memory (sem_init with its second argument not zero). Two of
 * them pass a turn between a process and its child a thousand times; a third lets
 * one of four processes at a time add to a counter. */
#include <semaphore.h>
#include <stdio.h>
#include <sys/mman.h>
#include <sys/wait.h>
#include <unistd.h>

struct shared {
    sem_t to_child, to_parent, one;
    long passes;
    long counter;
};

int main(void) {
    struct shared *s = mmap(0, sizeof *s, PROT_READ | PROT_WRITE, MAP_SHARED | MAP_ANONYMOUS, -1, 0);
    if (s == MAP_FAILED) { perror("mmap"); return 1; }
    if (sem_init(&s->to_child, 1, 0) || sem_init(&s->to_parent, 1, 0) || sem_init(&s->one, 1, 1)) { perror("sem_init"); return 1; }
    pid_t child = fork();
    if (child == 0) {
        for (int n = 0; n < 1000; n++) {
            sem_wait(&s->to_child);
            s->passes++;
            sem_post(&s->to_parent);
        }
        _exit(0);
    }
    for (int n = 0; n < 1000; n++) {
        s->passes++;
        sem_post(&s->to_child);
        sem_wait(&s->to_parent);
    }
    waitpid(child, 0, 0);
    printf("passes %ld\n", s->passes);
    pid_t children[4];
    for (int i = 0; i < 4; i++) {
        children[i] = fork();
        if (children[i] == 0) {
            for (int n = 0; n < 5000; n++) {
                sem_wait(&s->one);
                long v = s->counter;
                for (volatile int k = 0; k < 20; k++) {}
                s->counter = v + 1;
                sem_post(&s->one);
            }
            _exit(0);
        }
    }
    for (int i = 0; i < 4; i++) waitpid(children[i], 0, 0);
    int left = -1;
    sem_getvalue(&s->one, &left);
    printf("counter %ld, the semaphore is left at %d\n", s->counter, left);
    return 0;
}
