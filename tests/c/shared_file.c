/* A file mapped shared by a process and by its child, each with a mapping of its
 * own: what one writes through its mapping the other reads through its own, and
 * read() reads from the file. A private mapping of the same file keeps what it
 * wrote to itself, a child's write to it is the child's alone, and a page it has
 * written no longer follows the file. */
#include <fcntl.h>
#include <stdio.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/wait.h>
#include <unistd.h>

int main(void) {
    const char *path = "/tmp/r64m-shared-file";
    int fd = open(path, O_CREAT | O_TRUNC | O_RDWR, 0600);
    if (fd < 0 || ftruncate(fd, 8192)) { perror("file"); return 1; }
    char *shared = mmap(0, 8192, PROT_READ | PROT_WRITE, MAP_SHARED, fd, 0);
    char *private = mmap(0, 8192, PROT_READ | PROT_WRITE, MAP_PRIVATE, fd, 0);
    if (shared == MAP_FAILED || private == MAP_FAILED) { perror("mmap"); return 1; }
    int ready[2], done[2];
    if (pipe(ready) || pipe(done)) return 1;
    pid_t child = fork();
    if (child == 0) {
        int mine = open(path, O_RDWR);
        char *m = mmap(0, 8192, PROT_READ | PROT_WRITE, MAP_SHARED, mine, 0);
        char c;
        read(ready[0], &c, 1);
        int saw = strcmp(m + 4090, "across the page") == 0;
        strcpy(m + 100, saw ? "the child saw it" : "the child did not see it");
        private[0] = 'x';
        write(done[1], "d", 1);
        _exit(0);
    }
    strcpy(shared + 4090, "across the page");
    strcpy(private + 200, "kept to itself");
    write(ready[1], "r", 1);
    char c;
    read(done[0], &c, 1);
    waitpid(child, 0, 0);
    char from_file[32] = {0}, at_200[32] = {0};
    pread(fd, from_file, 16, 100);
    pread(fd, at_200, 14, 200);
    printf("through the mapping: %s\nfrom the file: %s\n", shared + 100, from_file);
    printf("the private mapping: %s; the file there: %s; what the child wrote to its own copy, here: %d\n", private + 200, at_200[0] ? at_200 : "(nothing)", private[0]);
    printf("the page the private mapping wrote follows the file still: %s\n", strcmp(private + 100, "the child saw it") == 0 ? "yes" : "no");
    unlink(path);
    return 0;
}
