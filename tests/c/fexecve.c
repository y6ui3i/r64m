/* A program run by its descriptor (R177): fexecve of /bin/echo by a descriptor
 * that closes on exec and by one that does not, and of a script by one that
 * closes, which the kernel refuses (its interpreter could not open it). And that
 * the descriptor that closes is closed in the program run. */
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/stat.h>
#include <sys/wait.h>
#include <unistd.h>

extern char **environ;

static void run(const char *path, int flags, char *const args[]) {
    fflush(stdout);
    pid_t child = fork();
    if (child == 0) {
        int fd = open(path, O_RDONLY | flags);
        fexecve(fd, args, environ);
        printf("fexecve: %s\n", strerror(errno));
        fflush(stdout);
        _exit(99);
    }
    int st;
    waitpid(child, &st, 0);
    printf("ended with %d\n", WEXITSTATUS(st));
}

int main(void) {
    char *echo[] = { "echo", "run by a descriptor that closes on exec", 0 };
    run("/bin/echo", O_CLOEXEC, echo);
    char *echo2[] = { "echo", "run by one that does not", 0 };
    run("/bin/echo", 0, echo2);
    /* What is open in the program run, by a shell that lists its descriptors. */
    char *sh[] = { "sh", "-c", "ls /proc/self/fd | wc -l", 0 };
    run("/bin/sh", O_CLOEXEC, sh);
    run("/bin/sh", 0, sh);
    FILE *f = fopen("/tmp/r64m-fexecve.sh", "w");
    fputs("#!/bin/sh\necho a script\n", f);
    fclose(f);
    chmod("/tmp/r64m-fexecve.sh", 0755);
    char *script[] = { "r64m-fexecve.sh", 0 };
    run("/tmp/r64m-fexecve.sh", O_CLOEXEC, script);
    run("/tmp/r64m-fexecve.sh", 0, script);
    unlink("/tmp/r64m-fexecve.sh");
    return 0;
}
