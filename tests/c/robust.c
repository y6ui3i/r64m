/* Robust mutexes: one whose owner ends while holding it is handed to the next with
 * EOWNERDEAD, who may make it consistent and go on; if it is unlocked without that
 * it is lost to everyone (ENOTRECOVERABLE). The owner here ends in each of the
 * ways a thread or a process can: a thread returning, a thread ending by
 * pthread_exit, a process by _exit, by returning from main's work with exit(), by
 * abort(), by a fault. In shared memory, so that the next owner is another
 * process. And get_robust_list, asked as a system call. (An owner killed by
 * another process is `robust_killed.c`.) */
#define _GNU_SOURCE
#include <errno.h>
#include <pthread.h>
#include <signal.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/syscall.h>
#include <sys/wait.h>
#include <unistd.h>

struct shared {
    pthread_mutex_t lock;
    volatile int held;
    long value;
};

static struct shared *s;
static volatile int *volatile nowhere = (volatile int *)8;

static const char *name_of(int e) {
    return e == 0 ? "0" : e == EOWNERDEAD ? "EOWNERDEAD" : e == ENOTRECOVERABLE ? "ENOTRECOVERABLE" : e == EBUSY ? "EBUSY" : "another error";
}

static void make(void) {
    pthread_mutexattr_t a;
    pthread_mutexattr_init(&a);
    pthread_mutexattr_setpshared(&a, PTHREAD_PROCESS_SHARED);
    if (pthread_mutexattr_setrobust(&a, PTHREAD_MUTEX_ROBUST)) puts("no robust mutexes");
    memset(s, 0, sizeof *s);
    pthread_mutex_init(&s->lock, &a);
}

static void *returns_holding(void *x) { pthread_mutex_lock(&s->lock); s->value = 1; return 0; }
static void *exits_holding(void *x) { pthread_mutex_lock(&s->lock); s->value = 2; pthread_exit(0); }

/* The next owner: what locking says, then made consistent and used. */
static void next_owner(const char *how) {
    int e = pthread_mutex_lock(&s->lock);
    printf("%s: the next lock says %s", how, name_of(e));
    if (e == EOWNERDEAD) {
        printf(", made consistent %d", pthread_mutex_consistent(&s->lock));
        printf(", unlocked %d", pthread_mutex_unlock(&s->lock));
        e = pthread_mutex_lock(&s->lock);
        printf(", then %s", name_of(e));
    }
    if (e == 0 || e == EOWNERDEAD) pthread_mutex_unlock(&s->lock);
    printf("; the owner had written %ld\n", s->value);
}

static void by_process(const char *how, int way) {
    make();
    pid_t child = fork();
    if (child == 0) {
        pthread_mutex_lock(&s->lock);
        s->value = 10 + way;
        s->held = 1;
        switch (way) {
        case 0: _exit(0);
        case 1: exit(0);
        case 2: signal(SIGABRT, SIG_DFL); abort();
        case 3: *nowhere = 1; _exit(9);
        default: _exit(8);
        }
    }
    while (!s->held) usleep(1000);
    int st;
    waitpid(child, &st, 0);
    char ended[64];
    if (WIFEXITED(st)) snprintf(ended, sizeof ended, "%s (ended with %d)", how, WEXITSTATUS(st));
    else snprintf(ended, sizeof ended, "%s (ended by signal %d)", how, WTERMSIG(st));
    next_owner(ended);
}

int main(void) {
    s = mmap(0, sizeof *s, PROT_READ | PROT_WRITE, MAP_SHARED | MAP_ANONYMOUS, -1, 0);
    if (s == MAP_FAILED) { perror("mmap"); return 1; }

    /* (Nothing waits in a buffer for a child to write again as it ends.) */
    setvbuf(stdout, 0, _IONBF, 0);

    /* The list the kernel is told of, once a robust mutex has been locked (one C
     * library tells it at once, another at the first such lock). */
    void *head = 0;
    size_t len = 0;
    make();
    pthread_mutex_lock(&s->lock);
    long r = syscall(SYS_get_robust_list, 0, &head, &len);
    pthread_mutex_unlock(&s->lock);
    printf("get_robust_list %ld: a list %d, of %zu bytes\n", r, head != 0, len);

    pthread_t t;
    make();
    pthread_create(&t, 0, returns_holding, 0);
    pthread_join(t, 0);
    next_owner("a thread returned");
    make();
    pthread_create(&t, 0, exits_holding, 0);
    pthread_join(t, 0);
    next_owner("a thread ended by pthread_exit");

    by_process("a process ended by _exit", 0);
    by_process("a process ended by exit", 1);
    by_process("a process ended by abort", 2);
    by_process("a process ended by a fault", 3);

    /* Unlocked without being made consistent: lost. */
    make();
    pid_t child = fork();
    if (child == 0) { pthread_mutex_lock(&s->lock); _exit(0); }
    waitpid(child, 0, 0);
    int e = pthread_mutex_lock(&s->lock);
    printf("not made consistent: %s", name_of(e));
    printf(", unlocked %d", pthread_mutex_unlock(&s->lock));
    printf(", and then %s\n", name_of(pthread_mutex_lock(&s->lock)));

    /* One who waits while the owner dies is woken with it. */
    make();
    int ready[2];
    pipe(ready);
    child = fork();
    if (child == 0) {
        pthread_mutex_lock(&s->lock);
        write(ready[1], "r", 1);
        usleep(100000);
        _exit(0);
    }
    char c;
    read(ready[0], &c, 1);
    e = pthread_mutex_lock(&s->lock);
    printf("waiting while the owner ended: %s\n", name_of(e));
    waitpid(child, 0, 0);
    return 0;
}
