/* Options of sockets (R153): set and read back, or read, at their levels (the
 * socket's, TCP's, IP's), of a socket listening, one connected, a pair of a
 * Unix domain, and one of datagrams. A size the kernel doubles is said by
 * whether it was doubled; the values a kernel is configured with, not said. */
#define _GNU_SOURCE
#include <errno.h>
#include <netinet/in.h>
#include <netinet/ip.h>
#include <netinet/tcp.h>
#include <arpa/inet.h>
#include <stdio.h>
#include <string.h>
#include <sys/socket.h>
#include <sys/time.h>
#include <unistd.h>

static void say(const char *what, long r) {
    if (r < 0) printf("%s: errno %d\n", what, errno);
    else printf("%s: %ld\n", what, r);
}

static int get_int(int s, int level, int name) {
    int v = -12345;
    socklen_t len = sizeof v;
    if (getsockopt(s, level, name, &v, &len) < 0) return -errno;
    return v;
}

static void set_get(const char *what, int s, int level, int name, int value) {
    long r = setsockopt(s, level, name, &value, sizeof value);
    if (r < 0) printf("%s %d: errno %d\n", what, value, errno);
    else printf("%s %d: then %d\n", what, value, get_int(s, level, name));
}

int main(void) {
    setvbuf(stdout, 0, _IONBF, 0);
    int t = socket(AF_INET, SOCK_STREAM, 0);
    printf("SO_TYPE %d, SO_DOMAIN %d, SO_PROTOCOL %d, SO_ACCEPTCONN %d, SO_ERROR %d\n", get_int(t, SOL_SOCKET, SO_TYPE),
           get_int(t, SOL_SOCKET, SO_DOMAIN), get_int(t, SOL_SOCKET, SO_PROTOCOL), get_int(t, SOL_SOCKET, SO_ACCEPTCONN), get_int(t, SOL_SOCKET, SO_ERROR));
    set_get("SO_REUSEADDR", t, SOL_SOCKET, SO_REUSEADDR, 1);
    set_get("SO_REUSEPORT", t, SOL_SOCKET, SO_REUSEPORT, 1);
    set_get("SO_KEEPALIVE", t, SOL_SOCKET, SO_KEEPALIVE, 1);
    set_get("SO_PRIORITY", t, SOL_SOCKET, SO_PRIORITY, 3);
    set_get("SO_RCVLOWAT", t, SOL_SOCKET, SO_RCVLOWAT, 10);
    set_get("SO_MARK", t, SOL_SOCKET, SO_MARK, 7);
    set_get("TCP_NODELAY", t, IPPROTO_TCP, TCP_NODELAY, 1);
    set_get("TCP_KEEPIDLE", t, IPPROTO_TCP, TCP_KEEPIDLE, 30);
    set_get("TCP_KEEPINTVL", t, IPPROTO_TCP, TCP_KEEPINTVL, 5);
    set_get("TCP_KEEPCNT", t, IPPROTO_TCP, TCP_KEEPCNT, 4);
    set_get("IP_TTL", t, IPPROTO_IP, IP_TTL, 10);
    set_get("IP_TOS", t, IPPROTO_IP, IP_TOS, 0x10);
    int rcv = 8192;
    setsockopt(t, SOL_SOCKET, SO_RCVBUF, &rcv, sizeof rcv);
    printf("SO_RCVBUF 8192: doubled %s\n", get_int(t, SOL_SOCKET, SO_RCVBUF) == 16384 ? "yes" : "no");
    setsockopt(t, SOL_SOCKET, SO_SNDBUF, &rcv, sizeof rcv);
    printf("SO_SNDBUF 8192: doubled %s\n", get_int(t, SOL_SOCKET, SO_SNDBUF) == 16384 ? "yes" : "no");
    struct linger lg = { 1, 5 }, lb = {0};
    socklen_t len = sizeof lb;
    say("SO_LINGER", setsockopt(t, SOL_SOCKET, SO_LINGER, &lg, sizeof lg));
    getsockopt(t, SOL_SOCKET, SO_LINGER, &lb, &len);
    printf("  then on %d for %d, %u bytes\n", lb.l_onoff, lb.l_linger, len);
    struct timeval tv = { 1, 500000 }, tb = {0};
    len = sizeof tb;
    say("SO_RCVTIMEO", setsockopt(t, SOL_SOCKET, SO_RCVTIMEO, &tv, sizeof tv));
    getsockopt(t, SOL_SOCKET, SO_RCVTIMEO, &tb, &len);
    printf("  then %ld.%06ld, %u bytes\n", (long)tb.tv_sec, (long)tb.tv_usec, len);
    char cc[16] = {0};
    len = sizeof cc;
    say("TCP_CONGESTION", getsockopt(t, IPPROTO_TCP, TCP_CONGESTION, cc, &len));
    printf("  a name: %s\n", cc[0] ? "yes" : "no");
    say("SO_BINDTODEVICE lo", setsockopt(t, SOL_SOCKET, SO_BINDTODEVICE, "lo", 3));
    char dev[16] = {0};
    len = sizeof dev;
    getsockopt(t, SOL_SOCKET, SO_BINDTODEVICE, dev, &len);
    printf("  then %s\n", dev);
    say("an option of a level that is none", setsockopt(t, 9999, 1, &rcv, sizeof rcv));
    say("an option that is none", setsockopt(t, SOL_SOCKET, 9999, &rcv, sizeof rcv));
    int small = 1;
    say("SO_LINGER too short", setsockopt(t, SOL_SOCKET, SO_LINGER, &small, 1));

    struct sockaddr_in a = { .sin_family = AF_INET, .sin_addr.s_addr = htonl(INADDR_LOOPBACK) };
    socklen_t alen = sizeof a;
    bind(t, (struct sockaddr *)&a, sizeof a);
    getsockname(t, (struct sockaddr *)&a, &alen);
    listen(t, 4);
    printf("listening: SO_ACCEPTCONN %d\n", get_int(t, SOL_SOCKET, SO_ACCEPTCONN));
    struct tcp_info info;
    len = sizeof info;
    getsockopt(t, IPPROTO_TCP, TCP_INFO, &info, &len);
    printf("  TCP_INFO state %d\n", info.tcpi_state);
    int c = socket(AF_INET, SOCK_STREAM, 0);
    say("connect", connect(c, (struct sockaddr *)&a, sizeof a));
    int in = accept(t, 0, 0);
    len = sizeof info;
    getsockopt(c, IPPROTO_TCP, TCP_INFO, &info, &len);
    printf("connected: TCP_INFO state %d, SO_ERROR %d\n", info.tcpi_state, get_int(c, SOL_SOCKET, SO_ERROR));
    printf("  the accepted one inherits TCP_NODELAY %d, SO_KEEPALIVE %d\n", get_int(in, IPPROTO_TCP, TCP_NODELAY), get_int(in, SOL_SOCKET, SO_KEEPALIVE));

    int u[2];
    socketpair(AF_UNIX, SOCK_STREAM, 0, u);
    struct ucred cred;
    len = sizeof cred;
    say("SO_PEERCRED", getsockopt(u[0], SOL_SOCKET, SO_PEERCRED, &cred, &len));
    printf("  this process: %s, uid %d, %u bytes\n", cred.pid == getpid() ? "yes" : "no", cred.uid, len);
    set_get("SO_PASSCRED", u[0], SOL_SOCKET, SO_PASSCRED, 1);

    int d = socket(AF_INET, SOCK_DGRAM, 0);
    set_get("IP_MULTICAST_TTL", d, IPPROTO_IP, IP_MULTICAST_TTL, 5);
    set_get("IP_MULTICAST_LOOP", d, IPPROTO_IP, IP_MULTICAST_LOOP, 0);
    set_get("SO_BROADCAST", d, SOL_SOCKET, SO_BROADCAST, 1);
    set_get("IP_RECVTTL", d, IPPROTO_IP, IP_RECVTTL, 1);
    struct ip_mreq m = { .imr_multiaddr.s_addr = inet_addr("239.1.2.3"), .imr_interface.s_addr = htonl(INADDR_LOOPBACK) };
    say("IP_ADD_MEMBERSHIP", setsockopt(d, IPPROTO_IP, IP_ADD_MEMBERSHIP, &m, sizeof m));
    say("IP_DROP_MEMBERSHIP", setsockopt(d, IPPROTO_IP, IP_DROP_MEMBERSHIP, &m, sizeof m));
    say("TCP_NODELAY of datagrams", setsockopt(d, IPPROTO_TCP, TCP_NODELAY, &rcv, sizeof rcv));
    return 0;
}
