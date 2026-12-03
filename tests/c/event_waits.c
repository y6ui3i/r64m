/* Waiting on many things at once (R162): epoll (edge-triggered, one-shot, the
 * other side's hang-up, an epoll in an epoll, what is refused, a time that runs
 * out), eventfd (counting, as a semaphore), timerfd (rung several times before
 * it is read, at an absolute time), pidfd (a child that ends, a signal sent by
 * it), poll's POLLNVAL, select and the time it writes back, pselect's mask. */
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <poll.h>
#include <signal.h>
#include <stdint.h>
#include <stdio.h>
#include <string.h>
#include <sys/epoll.h>
#include <sys/eventfd.h>
#include <sys/select.h>
#include <sys/socket.h>
#include <sys/syscall.h>
#include <sys/timerfd.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

static void say(const char *what, long r) {
    if (r < 0) printf("%s: errno %d\n", what, errno);
    else printf("%s: %ld\n", what, r);
}

static int ready(int ep, int ms, uint64_t *data, uint32_t *events) {
    struct epoll_event e[4];
    int n = epoll_wait(ep, e, 4, ms);
    if (n > 0) {
        *data = e[0].data.u64;
        *events = e[0].events;
    }
    return n;
}

int main(void) {
    setvbuf(stdout, 0, _IONBF, 0);
    uint64_t data;
    uint32_t ev;
    char buf[16];

    /* Edge-triggered. */
    int p[2];
    pipe(p);
    int ep = epoll_create1(EPOLL_CLOEXEC);
    struct epoll_event e = { .events = EPOLLIN | EPOLLET, .data.u64 = 0x1122334455667788ull };
    say("EPOLL_CTL_ADD, edge-triggered", epoll_ctl(ep, EPOLL_CTL_ADD, p[0], &e));
    say("EPOLL_CTL_ADD again", epoll_ctl(ep, EPOLL_CTL_ADD, p[0], &e));
    say("EPOLL_CTL_ADD of itself", epoll_ctl(ep, EPOLL_CTL_ADD, ep, &e));
    write(p[1], "ab", 2);
    int n = ready(ep, 0, &data, &ev);
    printf("written: %d ready, the data %s, EPOLLIN %d\n", n, data == 0x1122334455667788ull ? "as given" : "another", (ev & EPOLLIN) != 0);
    /* (Each call made before it is said: the order of a function's arguments is
     * not C's to say.) */
    n = ready(ep, 0, &data, &ev);
    printf("  not read, asked again: %d ready\n", n);
    write(p[1], "c", 1);
    n = ready(ep, 0, &data, &ev);
    printf("  more written: %d ready\n", n);
    read(p[0], buf, sizeof buf);

    /* One-shot. */
    e.events = EPOLLIN | EPOLLONESHOT;
    e.data.u64 = 7;
    say("EPOLL_CTL_MOD to one-shot", epoll_ctl(ep, EPOLL_CTL_MOD, p[0], &e));
    write(p[1], "d", 1);
    n = ready(ep, 0, &data, &ev);
    int then = ready(ep, 0, &data, &ev);
    printf("one-shot: %d ready, then %d\n", n, then);
    epoll_ctl(ep, EPOLL_CTL_MOD, p[0], &e);
    n = ready(ep, 0, &data, &ev);
    printf("  after EPOLL_CTL_MOD: %d ready\n", n);
    read(p[0], buf, sizeof buf);
    say("EPOLL_CTL_DEL", epoll_ctl(ep, EPOLL_CTL_DEL, p[0], 0));
    say("EPOLL_CTL_DEL again", epoll_ctl(ep, EPOLL_CTL_DEL, p[0], 0));

    /* The other side's hang-up; an epoll in an epoll. */
    int s[2];
    socketpair(AF_UNIX, SOCK_STREAM, 0, s);
    e.events = EPOLLIN | EPOLLRDHUP;
    e.data.u64 = 9;
    epoll_ctl(ep, EPOLL_CTL_ADD, s[0], &e);
    int outer = epoll_create1(0);
    struct epoll_event eo = { .events = EPOLLIN, .data.u64 = 99 };
    say("an epoll added to another", epoll_ctl(outer, EPOLL_CTL_ADD, ep, &eo));
    n = ready(outer, 0, &data, &ev);
    printf("  the outer before: %d ready\n", n);
    close(s[1]);
    n = ready(ep, 0, &data, &ev);
    printf("the other side closed: %d ready, EPOLLRDHUP %d, EPOLLHUP %d, EPOLLIN %d\n", n, (ev & EPOLLRDHUP) != 0, (ev & EPOLLHUP) != 0, (ev & EPOLLIN) != 0);
    n = ready(outer, 0, &data, &ev);
    printf("  the outer: %d ready, its data %lu\n", n, (unsigned long)data);
    struct timespec t0, t1;
    int empty = epoll_create1(0);
    clock_gettime(CLOCK_MONOTONIC, &t0);
    n = ready(empty, 50, &data, &ev);
    clock_gettime(CLOCK_MONOTONIC, &t1);
    long ms = (t1.tv_sec - t0.tv_sec) * 1000 + (t1.tv_nsec - t0.tv_nsec) / 1000000;
    printf("epoll_wait of nothing for 50 ms: %d, waited 50 ms or more %d\n", n, ms >= 49);

    /* eventfd. */
    int fd = eventfd(3, EFD_NONBLOCK);
    uint64_t v = 4;
    write(fd, &v, 8);
    say("eventfd read", read(fd, &v, 8));
    printf("  the count %lu\n", (unsigned long)v);
    say("eventfd read when nothing", read(fd, &v, 8));
    say("eventfd read of 4 bytes", read(fd, buf, 4));
    int sem = eventfd(2, EFD_SEMAPHORE | EFD_NONBLOCK);
    read(sem, &v, 8);
    printf("as a semaphore: %lu", (unsigned long)v);
    read(sem, &v, 8);
    printf(", %lu", (unsigned long)v);
    printf(", then %ld\n", (long)read(sem, &v, 8));
    v = 0xffffffffffffffffull;
    say("eventfd written the largest", write(fd, &v, 8));

    /* timerfd. */
    int tf = timerfd_create(CLOCK_MONOTONIC, 0);
    struct itimerspec it = { .it_value = { 0, 10000000 }, .it_interval = { 0, 10000000 } };
    say("timerfd_settime every 10 ms", timerfd_settime(tf, 0, &it, 0));
    usleep(35000);
    v = 0;
    read(tf, &v, 8);
    printf("  read after 35 ms: rang 3 or more %d\n", v >= 3);
    struct itimerspec cur;
    timerfd_gettime(tf, &cur);
    printf("  timerfd_gettime: the interval %ld ns, time left within it %d\n", cur.it_interval.tv_nsec, cur.it_value.tv_sec == 0 && cur.it_value.tv_nsec <= 10000000);
    struct timespec now;
    clock_gettime(CLOCK_MONOTONIC, &now);
    struct itimerspec at = { .it_value = { now.tv_sec, now.tv_nsec } };
    at.it_value.tv_nsec += 20000000;
    if (at.it_value.tv_nsec >= 1000000000) { at.it_value.tv_sec++; at.it_value.tv_nsec -= 1000000000; }
    say("timerfd_settime at a moment 20 ms on", timerfd_settime(tf, TFD_TIMER_ABSTIME, &at, 0));
    struct pollfd pf = { tf, POLLIN, 0 };
    n = poll(&pf, 1, 500);
    read(tf, &v, 8);
    printf("  polled: %d, rang %lu\n", n, (unsigned long)v);
    int bad = timerfd_create(99, 0);
    printf("timerfd_create of a clock that is none: %d, EINVAL %d\n", bad, errno == EINVAL);

    /* pidfd. */
    pid_t c = fork();
    if (c == 0) {
        usleep(50000);
        _exit(3);
    }
    int pfd = syscall(SYS_pidfd_open, c, 0);
    printf("pidfd_open: %s\n", pfd >= 0 ? "a descriptor" : "refused");
    struct pollfd pp = { pfd, POLLIN, 0 };
    n = poll(&pp, 1, 0);
    printf("  polled before it ends: %d\n", n);
    n = poll(&pp, 1, 2000);
    printf("  polled until it ends: %d, POLLIN %d\n", n, (pp.revents & POLLIN) != 0);
    int status;
    waitpid(c, &status, 0);
    printf("  it ended with %d\n", WEXITSTATUS(status));
    c = fork();
    if (c == 0) {
        pause();
        _exit(0);
    }
    pfd = syscall(SYS_pidfd_open, c, 0);
    say("pidfd_send_signal SIGTERM", syscall(SYS_pidfd_send_signal, pfd, SIGTERM, 0, 0));
    waitpid(c, &status, 0);
    printf("  killed by %d\n", WTERMSIG(status));

    /* poll, select, pselect. */
    struct pollfd nv[2] = { { 999, POLLIN, 0 }, { p[0], POLLIN, 0 } };
    n = poll(nv, 2, 0);
    printf("poll of a descriptor that is none: %d, POLLNVAL %d\n", n, (nv[0].revents & POLLNVAL) != 0);
    fd_set r;
    FD_ZERO(&r);
    FD_SET(p[0], &r);
    struct timeval tv = { 0, 30000 };
    /* The call itself: musl's `select` does not write the time back, glibc's
     * does, the kernel's does. */
    n = syscall(SYS_select, p[0] + 1, &r, 0, 0, &tv);
    printf("select of nothing for 30 ms: %d, the time it wrote back %ld.%06ld\n", n, (long)tv.tv_sec, (long)tv.tv_usec);
    write(p[1], "e", 1);
    FD_ZERO(&r);
    FD_SET(p[0], &r);
    tv = (struct timeval){ 5, 0 };
    n = syscall(SYS_select, p[0] + 1, &r, 0, 0, &tv);
    printf("select with something: %d, set %d, time left more than 4 s %d\n", n, FD_ISSET(p[0], &r) != 0, tv.tv_sec >= 4);
    read(p[0], buf, sizeof buf);
    sigset_t block, all;
    sigemptyset(&block);
    sigaddset(&block, SIGUSR1);
    sigprocmask(SIG_BLOCK, &block, 0);
    signal(SIGUSR1, SIG_IGN);
    kill(getpid(), SIGUSR1);
    sigemptyset(&all);
    FD_ZERO(&r);
    FD_SET(p[0], &r);
    struct timespec ts = { 0, 30000000 };
    n = pselect(p[0] + 1, &r, 0, 0, &ts, &all);
    printf("pselect with SIGUSR1 let in (ignored): %d\n", n);
    return 0;
}
