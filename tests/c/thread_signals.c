/* What a C library does to its threads by signals (R165): pthread_cancel of a
 * thread in a cancellation point, of one with asynchronous cancellation, and of
 * one that has disabled it; setgid, setgroups and setuid from one thread taken
 * by every thread; pthread_kill to one thread; a signal to the process taken by
 * the thread that does not block it; sigwait in a thread; a detached thread;
 * exit while threads run. */
#define _GNU_SOURCE
#include <errno.h>
#include <grp.h>
#include <pthread.h>
#include <signal.h>
#include <stdatomic.h>
#include <stdio.h>
#include <stdlib.h>
#include <sys/syscall.h>
#include <sys/wait.h>
#include <unistd.h>

static int p[2];
static volatile long spun;
static atomic_int past, started, go, uids_ok, gids_ok;
static volatile pid_t handled_by;

static void *in_read(void *a) {
    char c;
    atomic_fetch_add(&started, 1);
    read(p[0], &c, 1);
    return (void *)1;
}

static void *spinning(void *a) {
    pthread_setcanceltype(PTHREAD_CANCEL_ASYNCHRONOUS, 0);
    atomic_fetch_add(&started, 1);
    for (;;) spun++;
    return 0;
}

static void *not_now(void *a) {
    pthread_setcancelstate(PTHREAD_CANCEL_DISABLE, 0);
    atomic_fetch_add(&started, 1);
    usleep(200000);
    atomic_store(&past, 1);
    pthread_setcancelstate(PTHREAD_CANCEL_ENABLE, 0);
    pthread_testcancel();
    return (void *)2;
}

static void *who_am_i(void *a) {
    atomic_fetch_add(&started, 1);
    while (!atomic_load(&go)) usleep(1000);
    if (syscall(SYS_getuid) == 1000 && syscall(SYS_geteuid) == 1000) atomic_fetch_add(&uids_ok, 1);
    if (syscall(SYS_getgid) == 1000 && syscall(SYS_getegid) == 1000) atomic_fetch_add(&gids_ok, 1);
    return 0;
}

static void on_usr(int s) { handled_by = (pid_t)syscall(SYS_gettid); }

static volatile pid_t tid_of_b;
static void *blocks_nothing(void *a) {
    tid_of_b = (pid_t)syscall(SYS_gettid);
    atomic_fetch_add(&started, 1);
    while (!atomic_load(&go)) usleep(1000);
    return 0;
}

static volatile int waited_for;
static void *waits(void *a) {
    sigset_t one;
    sigemptyset(&one);
    sigaddset(&one, SIGUSR1);
    atomic_fetch_add(&started, 1);
    int s = 0;
    sigwait(&one, &s);
    waited_for = s;
    return 0;
}

static atomic_int detached_done;
static void *detached(void *a) { atomic_store(&detached_done, 1); return 0; }

static void *forever(void *a) { for (;;) spun++; return 0; }

static void wait_started(int n) {
    while (atomic_load(&started) < n) usleep(1000);
    usleep(50000);
}

int main(void) {
    setvbuf(stdout, 0, _IONBF, 0);
    pipe(p);
    pthread_t t, u, v;
    void *r;

    /* Cancellation. */
    atomic_store(&started, 0);
    pthread_create(&t, 0, in_read, 0);
    wait_started(1);
    printf("pthread_cancel in read: %d", pthread_cancel(t));
    pthread_join(t, &r);
    printf(", joined: cancelled %d\n", r == PTHREAD_CANCELED);
    atomic_store(&started, 0);
    pthread_create(&t, 0, spinning, 0);
    wait_started(1);
    printf("pthread_cancel of an asynchronous one in a loop: %d", pthread_cancel(t));
    pthread_join(t, &r);
    printf(", joined: cancelled %d\n", r == PTHREAD_CANCELED);
    atomic_store(&started, 0);
    pthread_create(&t, 0, not_now, 0);
    wait_started(1);
    pthread_cancel(t);
    pthread_join(t, &r);
    printf("pthread_cancel of one that disabled it: cancelled %d, after it went on %d\n", r == PTHREAD_CANCELED, atomic_load(&past));

    /* A signal to a thread, and to the process. */
    signal(SIGUSR1, on_usr);
    signal(SIGUSR2, on_usr);
    atomic_store(&started, 0);
    atomic_store(&go, 0);
    pthread_create(&t, 0, blocks_nothing, 0);
    wait_started(1);
    handled_by = 0;
    pthread_kill(t, SIGUSR1);
    usleep(100000);
    printf("pthread_kill: taken by that thread %d\n", handled_by == tid_of_b);
    sigset_t two;
    sigemptyset(&two);
    sigaddset(&two, SIGUSR2);
    pthread_sigmask(SIG_BLOCK, &two, 0);
    handled_by = 0;
    kill(getpid(), SIGUSR2);
    usleep(100000);
    printf("to the process, blocked by the first thread: taken by the other %d\n", handled_by == tid_of_b);
    atomic_store(&go, 1);
    pthread_join(t, 0);
    pthread_sigmask(SIG_UNBLOCK, &two, 0);

    /* sigwait in a thread. */
    sigset_t one;
    sigemptyset(&one);
    sigaddset(&one, SIGUSR1);
    pthread_sigmask(SIG_BLOCK, &one, 0);
    atomic_store(&started, 0);
    pthread_create(&t, 0, waits, 0);
    wait_started(1);
    kill(getpid(), SIGUSR1);
    pthread_join(t, 0);
    printf("sigwait in a thread: %d\n", waited_for);
    pthread_sigmask(SIG_UNBLOCK, &one, 0);

    /* A detached thread. */
    pthread_create(&t, 0, detached, 0);
    printf("pthread_detach: %d", pthread_detach(t));
    while (!atomic_load(&detached_done)) usleep(1000);
    usleep(20000);
    printf(", it ran %d\n", atomic_load(&detached_done));

    /* exit while threads run. */
    pid_t c = fork();
    if (c == 0) {
        pthread_create(&t, 0, forever, 0);
        pthread_create(&u, 0, forever, 0);
        usleep(50000);
        exit(7);
    }
    int status;
    waitpid(c, &status, 0);
    printf("exit with two threads running: ended with %d\n", WEXITSTATUS(status));

    /* Identity, taken by every thread. */
    atomic_store(&started, 0);
    atomic_store(&go, 0);
    pthread_create(&t, 0, who_am_i, 0);
    pthread_create(&u, 0, who_am_i, 0);
    pthread_create(&v, 0, who_am_i, 0);
    wait_started(3);
    gid_t groups[1] = { 1000 };
    int r1 = setgroups(1, groups);
    int r2 = setgid(1000);
    int r3 = setuid(1000);
    printf("setgroups %d, setgid %d, setuid %d\n", r1, r2, r3);
    atomic_store(&go, 1);
    pthread_join(t, 0);
    pthread_join(u, 0);
    pthread_join(v, 0);
    printf("  threads with uid 1000: %d of 3, gid 1000: %d of 3, this one %d\n", atomic_load(&uids_ok), atomic_load(&gids_ok),
           (int)(syscall(SYS_getuid) == 1000 && syscall(SYS_getgid) == 1000));
    gid_t back[4];
    int n = getgroups(4, back);
    printf("  getgroups: %d, %d\n", n, n > 0 ? (int)back[0] : -1);
    return 0;
}
