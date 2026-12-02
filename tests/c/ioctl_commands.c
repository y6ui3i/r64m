/* ioctl's commands (R153): of a pipe, a file and a pair of sockets (what is
 * waiting, blocking, closing on exec); of a pseudo-terminal (its settings, its
 * size, what waits, flushing and draining, a session that takes it as its
 * terminal, the other side opened by it); of the network's devices (the
 * loopback's index, name, flags, size of frame and address); and one that is no
 * command. Numbers that differ between machines (which terminal, how much a
 * file system's block is) are not said. */
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <net/if.h>
#include <arpa/inet.h>
#include <netinet/in.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/ioctl.h>
#include <sys/socket.h>
#include <sys/wait.h>
#include <termios.h>
#include <unistd.h>

/* What <linux/sockios.h> says, written here: the C libraries' headers lack them. */
#ifndef SIOCINQ
#define SIOCINQ FIONREAD
#endif
#ifndef SIOCOUTQ
#define SIOCOUTQ TIOCOUTQ
#endif
#ifndef TIOCGPTPEER
#define TIOCGPTPEER 0x5441
#endif

static void say(const char *what, long r) {
    if (r < 0) printf("%s: errno %d\n", what, errno);
    else printf("%s: %ld\n", what, r);
}

int main(void) {
    setvbuf(stdout, 0, _IONBF, 0);
    int n;

    /* A pipe. */
    int p[2];
    pipe(p);
    write(p[1], "hello", 5);
    n = -1;
    say("FIONREAD of a pipe", ioctl(p[0], FIONREAD, &n));
    printf("  waiting: %d\n", n);
    int on = 1;
    say("FIONBIO", ioctl(p[0], FIONBIO, &on));
    printf("  O_NONBLOCK: %s\n", fcntl(p[0], F_GETFL) & O_NONBLOCK ? "yes" : "no");
    say("FIOCLEX", ioctl(p[0], FIOCLEX));
    say("  F_GETFD", fcntl(p[0], F_GETFD));
    say("FIONCLEX", ioctl(p[0], FIONCLEX));
    say("  F_GETFD", fcntl(p[0], F_GETFD));
    struct termios t;
    say("TCGETS of a pipe", ioctl(p[0], TCGETS, &t));

    /* A file. */
    char path[] = "/tmp/r64m-ioctl-XXXXXX";
    int f = mkstemp(path);
    unlink(path);
    write(f, "0123456789", 10);
    lseek(f, 3, SEEK_SET);
    n = -1;
    say("FIONREAD of a file", ioctl(f, FIONREAD, &n));
    printf("  to its end: %d\n", n);

    /* A pair of sockets. */
    int s[2];
    socketpair(AF_UNIX, SOCK_STREAM, 0, s);
    write(s[0], "abcdefg", 7);
    n = -1;
    say("SIOCINQ", ioctl(s[1], SIOCINQ, &n));
    printf("  waiting: %d\n", n);
    n = -1;
    say("SIOCOUTQ", ioctl(s[0], SIOCOUTQ, &n));
    /* (What the kernel counts is its own buffers', whose size is its own.) */
    printf("  something not yet read: %s\n", n > 0 ? "yes" : "no");

    /* A pseudo-terminal. */
    int master = posix_openpt(O_RDWR | O_NOCTTY);
    say("grantpt", grantpt(master));
    say("unlockpt", unlockpt(master));
    char *name = ptsname(master);
    printf("ptsname: %s\n", name && !strncmp(name, "/dev/pts/", 9) ? "/dev/pts/N" : "?");
    unsigned number = 1u << 30;
    say("TIOCGPTN", ioctl(master, TIOCGPTN, &number));
    printf("  its number is the name's: %s\n", name && (unsigned)atoi(name + 9) == number ? "yes" : "no");
    int slave = open(name, O_RDWR | O_NOCTTY);
    say("TCGETS", ioctl(slave, TCGETS, &t));
    printf("  ICANON %s, ECHO %s, ONLCR %s, VMIN %d, VERASE %d\n", t.c_lflag & ICANON ? "on" : "off", t.c_lflag & ECHO ? "on" : "off",
           t.c_oflag & ONLCR ? "on" : "off", t.c_cc[VMIN], t.c_cc[VERASE]);
    t.c_lflag &= ~ECHO;
    say("TCSETS without ECHO", ioctl(slave, TCSETS, &t));
    struct termios again;
    ioctl(slave, TCGETS, &again);
    printf("  ECHO %s\n", again.c_lflag & ECHO ? "on" : "off");
    struct winsize w = { .ws_row = 24, .ws_col = 80 }, back = {0};
    say("TIOCSWINSZ", ioctl(master, TIOCSWINSZ, &w));
    say("TIOCGWINSZ of the other side", ioctl(slave, TIOCGWINSZ, &back));
    printf("  %d rows, %d columns\n", back.ws_row, back.ws_col);
    write(slave, "hi\n", 3);
    usleep(100000);
    n = -1;
    say("FIONREAD of the first side", ioctl(master, FIONREAD, &n));
    printf("  waiting: %d\n", n);
    n = -1;
    say("TIOCOUTQ", ioctl(slave, TIOCOUTQ, &n));
    say("TCFLSH TCIOFLUSH", ioctl(master, TCFLSH, TCIOFLUSH));
    n = -1;
    ioctl(master, FIONREAD, &n);
    printf("  waiting after: %d\n", n);
    say("TCSBRK 1 (tcdrain)", ioctl(slave, TCSBRK, 1));
    say("tcdrain", tcdrain(slave));
    say("TCXONC TCOON", ioctl(slave, TCXONC, TCOON));
    say("TIOCEXCL", ioctl(slave, TIOCEXCL));
    int excl = -1;
    say("TIOCGEXCL", ioctl(slave, TIOCGEXCL, &excl));
    printf("  it is: %d\n", excl);
    say("TIOCNXCL", ioctl(slave, TIOCNXCL));
    pid_t sid = -1;
    say("TIOCGSID with no session's terminal", ioctl(slave, TIOCGSID, &sid));
    pid_t child = fork();
    if (child == 0) {
        setsid();
        printf("  in a new session, TIOCSCTTY: %s\n", ioctl(slave, TIOCSCTTY, 0) == 0 ? "ok" : "refused");
        pid_t got = -1;
        ioctl(slave, TIOCGSID, &got);
        printf("  TIOCGSID is the session: %s\n", got == getsid(0) ? "yes" : "no");
        printf("  tcgetpgrp is the group: %s\n", tcgetpgrp(slave) == getpgrp() ? "yes" : "no");
        printf("  TIOCNOTTY: %s\n", ioctl(slave, TIOCNOTTY) == 0 ? "ok" : "refused");
        _exit(0);
    }
    waitpid(child, 0, 0);
    int peer = ioctl(master, TIOCGPTPEER, O_RDWR | O_NOCTTY);
    printf("TIOCGPTPEER: %s\n", peer < 0 ? "refused" : "a descriptor");
    if (peer >= 0) {
        struct winsize pw = {0};
        ioctl(peer, TIOCGWINSZ, &pw);
        printf("  the same terminal: %s\n", pw.ws_row == 24 && pw.ws_col == 80 ? "yes" : "no");
    }

    /* The network's devices. */
    int u = socket(AF_INET, SOCK_DGRAM, 0);
    struct ifreq r;
    memset(&r, 0, sizeof r);
    strcpy(r.ifr_name, "lo");
    say("SIOCGIFINDEX of lo", ioctl(u, SIOCGIFINDEX, &r));
    printf("  index %d\n", r.ifr_ifindex);
    int index = r.ifr_ifindex;
    memset(&r, 0, sizeof r);
    r.ifr_ifindex = index;
    say("SIOCGIFNAME", ioctl(u, SIOCGIFNAME, &r));
    printf("  name %s\n", r.ifr_name);
    say("SIOCGIFFLAGS", ioctl(u, SIOCGIFFLAGS, &r));
    printf("  up %s, loopback %s, running %s\n", r.ifr_flags & IFF_UP ? "yes" : "no", r.ifr_flags & IFF_LOOPBACK ? "yes" : "no", r.ifr_flags & IFF_RUNNING ? "yes" : "no");
    say("SIOCGIFMTU", ioctl(u, SIOCGIFMTU, &r));
    printf("  mtu %d\n", r.ifr_mtu);
    say("SIOCGIFADDR", ioctl(u, SIOCGIFADDR, &r));
    printf("  address %s\n", inet_ntoa(((struct sockaddr_in *)&r.ifr_addr)->sin_addr));
    char space[4096];
    struct ifconf conf = { .ifc_len = sizeof space, .ifc_buf = space };
    say("SIOCGIFCONF", ioctl(u, SIOCGIFCONF, &conf));
    int lo = 0;
    for (int i = 0; i < conf.ifc_len / (int)sizeof(struct ifreq); i++) lo |= !strcmp(conf.ifc_req[i].ifr_name, "lo");
    printf("  of whole entries: %s, lo among them: %s\n", conf.ifc_len % sizeof(struct ifreq) == 0 ? "yes" : "no", lo ? "yes" : "no");
    memset(&r, 0, sizeof r);
    strcpy(r.ifr_name, "nothere0");
    say("SIOCGIFINDEX of nothing", ioctl(u, SIOCGIFINDEX, &r));
    say("ioctl 0x7777", ioctl(u, 0x7777, 0));
    return 0;
}
