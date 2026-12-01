/* System V's semaphores by themselves: a set of three; SETALL and GETALL; what
 * IPC_STAT says of the set (how many, whose, its mode, that an operation left its
 * time); several operations as one act; one that would wait, refused with
 * IPC_NOWAIT and timed out with semtimedop; who waits (GETNCNT, GETZCNT) and who
 * touched it last (GETPID); SEM_UNDO taken back when a process ends; IPC_INFO; and
 * the set removed while a process waits on it. */
#define _GNU_SOURCE
#include <errno.h>
#include <stdio.h>
#include <sys/ipc.h>
#include <sys/sem.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

union semun { int val; struct semid_ds *buf; unsigned short *array; struct seminfo *info; };

int main(void) {
    int set = semget(IPC_PRIVATE, 3, IPC_CREAT | 0640);
    if (set < 0) { perror("semget"); return 1; }
    unsigned short all[3] = { 5, 0, 2 }, got[3] = { 9, 9, 9 };
    union semun u = { .array = all };
    printf("SETALL %d", semctl(set, 0, SETALL, u));
    u.array = got;
    int r = semctl(set, 0, GETALL, u);
    printf(", GETALL %d: %d %d %d\n", r, got[0], got[1], got[2]);

    struct semid_ds d;
    u.buf = &d;
    r = semctl(set, 0, IPC_STAT, u);
    printf("IPC_STAT %d: %lu semaphores, mode %o, mine %d, never operated on %d, changed %d\n", r, (unsigned long)d.sem_nsems, d.sem_perm.mode & 0777,
           d.sem_perm.uid == getuid() && d.sem_perm.cuid == getuid(), d.sem_otime == 0, d.sem_ctime != 0);

    struct sembuf two[2] = { { 0, -3, 0 }, { 1, 4, 0 } };
    r = semop(set, two, 2);
    int a = semctl(set, 0, GETVAL), b = semctl(set, 1, GETVAL), c = semctl(set, 2, GETVAL);
    printf("two as one %d: %d %d %d, by me %d\n", r, a, b, c, semctl(set, 1, GETPID) == getpid());
    r = semctl(set, 0, IPC_STAT, u);
    printf("operated on now %d, still %lu\n", d.sem_otime != 0, (unsigned long)d.sem_nsems);

    struct sembuf too_much[2] = { { 1, 1, 0 }, { 0, -9, IPC_NOWAIT } };
    r = semop(set, too_much, 2);
    int again = errno == EAGAIN;
    a = semctl(set, 0, GETVAL), b = semctl(set, 1, GETVAL);
    printf("would wait: %d, EAGAIN %d, and nothing of it done: %d %d\n", r, again, a, b);
    struct sembuf wait_for = { 0, -9, 0 };
    struct timespec short_time = { 0, 20000000 };
    r = semtimedop(set, &wait_for, 1, &short_time);
    again = errno == EAGAIN;
    printf("timed out: %d, EAGAIN %d\n", r, again);

    /* A child takes 2 from the third with SEM_UNDO and ends: they come back. */
    pid_t child = fork();
    if (child == 0) {
        struct sembuf take = { 2, -2, SEM_UNDO };
        _exit(semop(set, &take, 1) ? 1 : semctl(set, 2, GETVAL));
    }
    int st;
    waitpid(child, &st, 0);
    c = semctl(set, 2, GETVAL);
    printf("the child saw %d, and after it ended %d\n", WEXITSTATUS(st), c);

    /* One child waits for the second to be zero, one for the first to have 9. */
    pid_t zero = fork();
    if (zero == 0) {
        struct sembuf z = { 1, 0, 0 };
        _exit(semop(set, &z, 1) ? 1 : 0);
    }
    pid_t more = fork();
    if (more == 0) {
        _exit(semop(set, &wait_for, 1) == -1 && (errno == EIDRM || errno == EINVAL) ? 7 : 8);
    }
    for (int i = 0; i < 2000 && (semctl(set, 1, GETZCNT) != 1 || semctl(set, 0, GETNCNT) != 1); i++) usleep(1000);
    a = semctl(set, 1, GETZCNT), b = semctl(set, 0, GETNCNT);
    printf("waiting for zero %d, for more %d\n", a, b);
    struct sembuf drain = { 1, -4, 0 };
    semop(set, &drain, 1);
    waitpid(zero, &st, 0);
    printf("the one waiting for zero ended with %d\n", WEXITSTATUS(st));

    struct seminfo info;
    u.info = &info;
    r = semctl(0, 0, IPC_INFO, u);
    printf("IPC_INFO says something: %d %d\n", r >= 0, info.semmsl > 0 && info.semopm > 0);

    r = semctl(set, 0, IPC_RMID);
    waitpid(more, &st, 0);
    a = semctl(set, 0, GETVAL);
    int gone = errno == EINVAL;
    printf("removed %d, the one waiting on it ended with %d, and it is gone: %d %d\n", r, WEXITSTATUS(st), a, gone);
    return 0;
}
