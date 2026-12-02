/* POSIX shared memory and a named semaphore, each opened by its name by a process
 * and again by its children (not handed down): shm_open, ftruncate, mmap;
 * sem_open. Four children add to a counter under the semaphore. */
#include <fcntl.h>
#include <semaphore.h>
#include <stdio.h>
#include <sys/mman.h>
#include <sys/stat.h>
#include <sys/wait.h>
#include <unistd.h>

#define MEMORY "/r64m-posix-shm"
#define SEMAPHORE "/r64m-posix-sem"

int main(void) {
    shm_unlink(MEMORY);
    sem_unlink(SEMAPHORE);
    int fd = shm_open(MEMORY, O_CREAT | O_EXCL | O_RDWR, 0600);
    if (fd < 0) { perror("shm_open"); return 1; }
    if (ftruncate(fd, 4096)) { perror("ftruncate"); return 1; }
    long *counter = mmap(0, 4096, PROT_READ | PROT_WRITE, MAP_SHARED, fd, 0);
    if (counter == MAP_FAILED) { perror("mmap"); return 1; }
    sem_t *one = sem_open(SEMAPHORE, O_CREAT | O_EXCL, 0600, 1);
    if (one == SEM_FAILED) { perror("sem_open"); return 1; }
    for (int i = 0; i < 4; i++) {
        if (fork() == 0) {
            int mine = shm_open(MEMORY, O_RDWR, 0);
            long *c = mmap(0, 4096, PROT_READ | PROT_WRITE, MAP_SHARED, mine, 0);
            sem_t *s = sem_open(SEMAPHORE, 0);
            if (mine < 0 || c == MAP_FAILED || s == SEM_FAILED) _exit(1);
            for (int n = 0; n < 2000; n++) {
                sem_wait(s);
                long v = *c;
                for (volatile int k = 0; k < 20; k++) {}
                *c = v + 1;
                sem_post(s);
            }
            _exit(0);
        }
    }
    int bad = 0, st;
    while (wait(&st) > 0) bad += !(WIFEXITED(st) && WEXITSTATUS(st) == 0);
    struct stat info;
    fstat(fd, &info);
    printf("counter %ld, children that did not end well %d, the memory is %ld bytes\n", *counter, bad, (long)info.st_size);
    int m1 = shm_unlink(MEMORY), s1 = sem_unlink(SEMAPHORE);
    int m2 = shm_unlink(MEMORY), s2 = sem_unlink(SEMAPHORE);
    printf("unlinked: %d %d, and again: %d %d\n", m1, s1, m2, s2);
    return 0;
}
