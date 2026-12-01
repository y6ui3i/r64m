/* System V's message queues: messages of three types sent and taken by type, the
 * first of any, the lowest up to a type (a negative one), and all but a type
 * (MSG_EXCEPT); one too long, refused and then cut (MSG_NOERROR); none there
 * (IPC_NOWAIT); what IPC_STAT says of the queue and IPC_SET changes; a child that
 * sends what its parent waits for; and the queue removed under one who waits. */
#define _GNU_SOURCE
#include <errno.h>
#include <stdio.h>
#include <string.h>
#include <sys/ipc.h>
#include <sys/msg.h>
#include <sys/wait.h>
#include <unistd.h>

struct message { long type; char text[32]; };

static void send(int q, long type, const char *text) {
    struct message m = { type, {0} };
    strcpy(m.text, text);
    if (msgsnd(q, &m, strlen(text) + 1, 0)) perror("msgsnd");
}

static void take(int q, long type, int flags, const char *what) {
    struct message m = { 0, {0} };
    long n = msgrcv(q, &m, sizeof m.text, type, flags);
    if (n < 0) printf("%s: nothing, ENOMSG %d\n", what, errno == ENOMSG);
    else printf("%s: type %ld, %ld bytes, \"%s\"\n", what, m.type, n, m.text);
}

int main(void) {
    int q = msgget(IPC_PRIVATE, IPC_CREAT | 0600);
    if (q < 0) { perror("msgget"); return 1; }
    send(q, 3, "three");
    send(q, 1, "one");
    send(q, 2, "two");
    send(q, 3, "three again");
    struct msqid_ds d;
    int r = msgctl(q, IPC_STAT, &d);
    printf("IPC_STAT %d: %lu messages, %lu bytes, room for more than that %d, sent by me %d, mode %o\n", r, (unsigned long)d.msg_qnum, (unsigned long)d.msg_cbytes,
           d.msg_qbytes > d.msg_cbytes, d.msg_lspid == getpid(), d.msg_perm.mode & 0777);
    take(q, 2, 0, "of type 2");
    take(q, -2, 0, "the lowest up to 2");
    take(q, 1, IPC_NOWAIT, "of type 1, which is gone");
    struct message m = { 0, {0} };
    long n = msgrcv(q, &m, 3, 0, IPC_NOWAIT);
    int too_big = errno == E2BIG;
    printf("too long for 3 bytes: %ld, E2BIG %d\n", n, too_big);
    n = msgrcv(q, &m, 3, 0, IPC_NOWAIT | MSG_NOERROR);
    printf("cut to 3: %ld, type %ld, \"%.3s\"\n", n, m.type, m.text);
    send(q, 5, "five");
    take(q, 3, MSG_EXCEPT | IPC_NOWAIT, "any but 3");
    take(q, 0, IPC_NOWAIT, "the first of any");
    take(q, 0, IPC_NOWAIT, "the queue is empty");

    d.msg_perm.mode = 0640;
    d.msg_qbytes = 4096;
    r = msgctl(q, IPC_SET, &d);
    struct msqid_ds again;
    msgctl(q, IPC_STAT, &again);
    printf("IPC_SET %d: mode %o, room %lu, received by me last %d\n", r, again.msg_perm.mode & 0777, (unsigned long)again.msg_qbytes, again.msg_lrpid == getpid());

    pid_t child = fork();
    if (child == 0) {
        usleep(20000);
        send(q, 9, "from the child");
        _exit(0);
    }
    take(q, 9, 0, "waited for");
    waitpid(child, 0, 0);

    child = fork();
    if (child == 0) {
        struct message w;
        long got = msgrcv(q, &w, sizeof w.text, 4, 0);
        _exit(got == -1 && (errno == EIDRM || errno == EINVAL) ? 7 : 8);
    }
    usleep(50000);
    int st;
    r = msgctl(q, IPC_RMID, 0);
    waitpid(child, &st, 0);
    int gone = msgctl(q, IPC_STAT, &d) == -1 && errno == EINVAL;
    printf("removed %d, the one waiting ended with %d, and it is gone: %d\n", r, WEXITSTATUS(st), gone);
    return 0;
}
