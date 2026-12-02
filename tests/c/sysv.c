/* System V's shared memory and semaphores: a segment four processes attach, and a
 * semaphore set of one that lets one of them at a time add to a counter in it.
 * Both are removed at the end. */
#include <stdio.h>
#include <sys/ipc.h>
#include <sys/sem.h>
#include <sys/shm.h>
#include <sys/wait.h>
#include <unistd.h>

union semun { int val; struct semid_ds *buf; unsigned short *array; };

int main(void) {
    int shm = shmget(IPC_PRIVATE, 4096, IPC_CREAT | 0600);
    if (shm < 0) { perror("shmget"); return 1; }
    int sem = semget(IPC_PRIVATE, 1, IPC_CREAT | 0600);
    if (sem < 0) { perror("semget"); shmctl(shm, IPC_RMID, 0); return 1; }
    union semun one = { .val = 1 };
    if (semctl(sem, 0, SETVAL, one) < 0) { perror("semctl"); return 1; }
    long *counter = shmat(shm, 0, 0);
    if (counter == (void *)-1) { perror("shmat"); return 1; }
    *counter = 0;
    for (int i = 0; i < 4; i++) {
        if (fork() == 0) {
            long *mine = shmat(shm, 0, 0);
            struct sembuf take = { 0, -1, 0 }, give = { 0, 1, 0 };
            for (int n = 0; n < 2000; n++) {
                if (semop(sem, &take, 1) < 0) _exit(1);
                long v = *mine;
                for (volatile int k = 0; k < 20; k++) {}
                *mine = v + 1;
                if (semop(sem, &give, 1) < 0) _exit(2);
            }
            shmdt(mine);
            _exit(0);
        }
    }
    int bad = 0, st;
    while (wait(&st) > 0) bad += !(WIFEXITED(st) && WEXITSTATUS(st) == 0);
    struct shmid_ds d;
    shmctl(shm, IPC_STAT, &d);
    printf("counter %ld, children that did not end well %d, the semaphore is at %d, attached by %d, %d bytes\n", *counter, bad, semctl(sem, 0, GETVAL), (int)d.shm_nattch, (int)d.shm_segsz);
    printf("removed: %d %d\n", shmctl(shm, IPC_RMID, 0), semctl(sem, 0, IPC_RMID));
    return 0;
}
