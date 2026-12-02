/* Messages of sockets, with what they carry (R157): descriptors passed
 * (SCM_RIGHTS, MSG_CMSG_CLOEXEC), credentials (SCM_CREDENTIALS), what is peeked
 * and what is cut short (MSG_PEEK, MSG_TRUNC, MSG_CTRUNC), a message gathered
 * and scattered, several at once (sendmmsg, recvmmsg), SOCK_SEQPACKET's
 * boundaries, an abstract name, UDP's IP_PKTINFO, MSG_DONTWAIT. */
#define _GNU_SOURCE
#include <arpa/inet.h>
#include <errno.h>
#include <fcntl.h>
#include <netinet/in.h>
#include <stddef.h>
#include <stdio.h>
#include <string.h>
#include <sys/socket.h>
#include <sys/uio.h>
#include <sys/un.h>
#include <unistd.h>

static void say(const char *what, long r) {
    if (r < 0) printf("%s: errno %d\n", what, errno);
    else printf("%s: %ld\n", what, r);
}

static long send_fds(int s, int *fds, int n) {
    char byte = 'f';
    struct iovec io = { &byte, 1 };
    char space[CMSG_SPACE(sizeof(int) * 4)];
    memset(space, 0, sizeof space);
    struct msghdr m = { .msg_iov = &io, .msg_iovlen = 1, .msg_control = space, .msg_controllen = CMSG_SPACE(sizeof(int) * n) };
    struct cmsghdr *c = CMSG_FIRSTHDR(&m);
    c->cmsg_level = SOL_SOCKET;
    c->cmsg_type = SCM_RIGHTS;
    c->cmsg_len = CMSG_LEN(sizeof(int) * n);
    memcpy(CMSG_DATA(c), fds, sizeof(int) * n);
    return sendmsg(s, &m, 0);
}

int main(void) {
    setvbuf(stdout, 0, _IONBF, 0);
    int u[2];
    socketpair(AF_UNIX, SOCK_STREAM, 0, u);

    /* A descriptor passed, and read through. */
    int p[2];
    pipe(p);
    write(p[1], "through the pipe", 16);
    say("sendmsg of a descriptor", send_fds(u[0], &p[0], 1));
    char byte;
    struct iovec io = { &byte, 1 };
    char space[CMSG_SPACE(sizeof(int) * 4)];
    struct msghdr m = { .msg_iov = &io, .msg_iovlen = 1, .msg_control = space, .msg_controllen = sizeof space };
    say("recvmsg", recvmsg(u[1], &m, 0));
    struct cmsghdr *c = CMSG_FIRSTHDR(&m);
    int got = -1;
    if (c) memcpy(&got, CMSG_DATA(c), sizeof got);
    printf("  level %d, type %d, length %lu, a new descriptor %d\n", c ? c->cmsg_level : -1, c ? c->cmsg_type : -1, c ? (unsigned long)c->cmsg_len : 0, got >= 0 && got != p[0]);
    char text[32] = {0};
    say("  read through it", read(got, text, sizeof text - 1));
    printf("  it says: %s; close on exec %d\n", text, fcntl(got, F_GETFD));

    /* Two at once, with MSG_CMSG_CLOEXEC. */
    int two[2] = { p[0], p[1] };
    send_fds(u[0], two, 2);
    m.msg_controllen = sizeof space;
    say("recvmsg of two with MSG_CMSG_CLOEXEC", recvmsg(u[1], &m, MSG_CMSG_CLOEXEC));
    c = CMSG_FIRSTHDR(&m);
    int pair[2] = { -1, -1 };
    if (c) memcpy(pair, CMSG_DATA(c), sizeof pair);
    printf("  length %lu, both close on exec %d %d\n", c ? (unsigned long)c->cmsg_len : 0, fcntl(pair[0], F_GETFD), fcntl(pair[1], F_GETFD));
    write(pair[1], "x", 1);
    say("  the pair is one pipe", read(pair[0], text, 1));

    /* Too little room for what is carried: MSG_CTRUNC. */
    send_fds(u[0], two, 2);
    /* (CMSG_SPACE of one int is room for two, by its padding: CMSG_LEN of one.) */
    char small[CMSG_SPACE(sizeof(int))];
    struct msghdr ms = { .msg_iov = &io, .msg_iovlen = 1, .msg_control = small, .msg_controllen = CMSG_LEN(sizeof(int)) };
    say("recvmsg with room for one", recvmsg(u[1], &ms, 0));
    printf("  MSG_CTRUNC %d, length %lu\n", (ms.msg_flags & MSG_CTRUNC) != 0, (unsigned long)CMSG_FIRSTHDR(&ms)->cmsg_len);

    /* Credentials. */
    int on = 1;
    setsockopt(u[1], SOL_SOCKET, SO_PASSCRED, &on, sizeof on);
    write(u[0], "c", 1);
    char cspace[CMSG_SPACE(sizeof(struct ucred))];
    struct msghdr mc = { .msg_iov = &io, .msg_iovlen = 1, .msg_control = cspace, .msg_controllen = sizeof cspace };
    say("recvmsg with SO_PASSCRED", recvmsg(u[1], &mc, 0));
    c = CMSG_FIRSTHDR(&mc);
    struct ucred cred = {0};
    if (c && c->cmsg_type == SCM_CREDENTIALS) memcpy(&cred, CMSG_DATA(c), sizeof cred);
    printf("  SCM_CREDENTIALS %d, this process %d, uid %d\n", c && c->cmsg_type == SCM_CREDENTIALS, cred.pid == getpid(), cred.uid);
    on = 0;
    setsockopt(u[1], SOL_SOCKET, SO_PASSCRED, &on, sizeof on);

    /* Gathered and scattered; peeked. */
    struct iovec out[3] = { { "abc", 3 }, { "defgh", 5 }, { "ij", 2 } };
    struct msghdr mo = { .msg_iov = out, .msg_iovlen = 3 };
    say("sendmsg of three pieces", sendmsg(u[0], &mo, 0));
    char a4[5] = {0}, b6[7] = {0};
    struct iovec in[2] = { { a4, 4 }, { b6, 6 } };
    struct msghdr mi = { .msg_iov = in, .msg_iovlen = 2 };
    say("recvmsg with MSG_PEEK", recvmsg(u[1], &mi, MSG_PEEK));
    printf("  %s|%s\n", a4, b6);
    memset(a4, 0, sizeof a4);
    memset(b6, 0, sizeof b6);
    say("recvmsg into two", recvmsg(u[1], &mi, 0));
    printf("  %s|%s\n", a4, b6);
    say("recv with MSG_DONTWAIT and nothing there", recv(u[1], text, 1, MSG_DONTWAIT));

    /* Datagrams: cut short, and several at once. */
    int d[2];
    socketpair(AF_UNIX, SOCK_DGRAM, 0, d);
    send(d[0], "a long datagram", 15, 0);
    char four[4];
    struct iovec i4 = { four, 4 };
    struct msghdr mt = { .msg_iov = &i4, .msg_iovlen = 1 };
    say("recvmsg of 4 bytes of 15", recvmsg(d[1], &mt, 0));
    printf("  MSG_TRUNC %d\n", (mt.msg_flags & MSG_TRUNC) != 0);
    send(d[0], "again", 5, 0);
    say("recv with MSG_TRUNC says how long", recv(d[1], four, 2, MSG_TRUNC));
    struct mmsghdr many[3];
    struct iovec pieces[3];
    char bufs[3][8];
    const char *words[3] = { "one", "two", "three" };
    for (int i = 0; i < 3; i++) {
        pieces[i] = (struct iovec){ (void *)words[i], strlen(words[i]) };
        many[i] = (struct mmsghdr){ .msg_hdr = { .msg_iov = &pieces[i], .msg_iovlen = 1 } };
    }
    say("sendmmsg of three", sendmmsg(d[0], many, 3, 0));
    for (int i = 0; i < 3; i++) {
        memset(bufs[i], 0, 8);
        pieces[i] = (struct iovec){ bufs[i], 7 };
        many[i] = (struct mmsghdr){ .msg_hdr = { .msg_iov = &pieces[i], .msg_iovlen = 1 } };
    }
    say("recvmmsg", recvmmsg(d[1], many, 3, MSG_DONTWAIT, 0));
    printf("  %s %u, %s %u, %s %u\n", bufs[0], many[0].msg_len, bufs[1], many[1].msg_len, bufs[2], many[2].msg_len);

    /* SOCK_SEQPACKET keeps the boundaries. */
    int q[2];
    socketpair(AF_UNIX, SOCK_SEQPACKET, 0, q);
    send(q[0], "first", 5, 0);
    send(q[0], "second", 6, 0);
    char r1[16] = {0}, r2[16] = {0};
    say("SOCK_SEQPACKET, the first", recv(q[1], r1, sizeof r1, 0));
    say("  the second", recv(q[1], r2, sizeof r2, 0));
    printf("  %s %s\n", r1, r2);

    /* A name in the abstract space. */
    struct sockaddr_un an = { .sun_family = AF_UNIX };
    memcpy(an.sun_path, "\0r64m-abstract-test", 19);
    socklen_t alen = offsetof(struct sockaddr_un, sun_path) + 19;
    int ls = socket(AF_UNIX, SOCK_STREAM, 0);
    say("bind of an abstract name", bind(ls, (struct sockaddr *)&an, alen));
    listen(ls, 1);
    int cs = socket(AF_UNIX, SOCK_STREAM, 0);
    say("connect to it", connect(cs, (struct sockaddr *)&an, alen));
    struct sockaddr_un back;
    socklen_t blen = sizeof back;
    getsockname(ls, (struct sockaddr *)&back, &blen);
    printf("  getsockname: %u bytes, the name %s\n", blen, blen == alen && !memcmp(back.sun_path, an.sun_path, 19) ? "the same" : "another");

    /* UDP with IP_PKTINFO and where it came from. */
    int s1 = socket(AF_INET, SOCK_DGRAM, 0), s2 = socket(AF_INET, SOCK_DGRAM, 0);
    struct sockaddr_in a1 = { .sin_family = AF_INET, .sin_addr.s_addr = htonl(INADDR_LOOPBACK) };
    socklen_t l1 = sizeof a1;
    bind(s1, (struct sockaddr *)&a1, sizeof a1);
    getsockname(s1, (struct sockaddr *)&a1, &l1);
    struct sockaddr_in a2 = a1;
    a2.sin_port = 0;
    bind(s2, (struct sockaddr *)&a2, sizeof a2);
    socklen_t l2 = sizeof a2;
    getsockname(s2, (struct sockaddr *)&a2, &l2);
    on = 1;
    setsockopt(s1, IPPROTO_IP, IP_PKTINFO, &on, sizeof on);
    sendto(s2, "udp", 3, 0, (struct sockaddr *)&a1, sizeof a1);
    char ub[8] = {0};
    struct iovec ui = { ub, 7 };
    struct sockaddr_in from;
    char pspace[CMSG_SPACE(sizeof(struct in_pktinfo))];
    struct msghdr mu = { .msg_name = &from, .msg_namelen = sizeof from, .msg_iov = &ui, .msg_iovlen = 1, .msg_control = pspace, .msg_controllen = sizeof pspace };
    say("recvmsg of UDP", recvmsg(s1, &mu, 0));
    c = CMSG_FIRSTHDR(&mu);
    struct in_pktinfo pi = {0};
    if (c && c->cmsg_type == IP_PKTINFO) memcpy(&pi, CMSG_DATA(c), sizeof pi);
    printf("  %s, from the sender %d, IP_PKTINFO %d, to %s, on device %d\n", ub, from.sin_port == a2.sin_port && mu.msg_namelen == sizeof from, c && c->cmsg_type == IP_PKTINFO,
           inet_ntoa(pi.ipi_addr), pi.ipi_ifindex);
    return 0;
}
