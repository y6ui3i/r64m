/* What /proc and uname say of the process and the machine (R155), as a program
 * of x86-64 is to be told: /proc/cpuinfo agreeing with what CPUID says (vendor,
 * family, model, the name, the flags), the kernel's architecture, uname;
 * /proc/self's stat, cmdline, comm, environ, cwd, exe, a descriptor's link, the
 * threads in task/; and /proc/self/mem read and written at an address of the
 * process's own. Nothing that differs between machines of the same kind (how
 * many processors, numbers of processes) is said as itself. */
#define _GNU_SOURCE
#include <cpuid.h>
#include <fcntl.h>
#include <limits.h>
#include <pthread.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/utsname.h>
#include <dirent.h>
#include <unistd.h>

static char *field(const char *text, const char *name) {
    static char value[512];
    const char *at = strstr(text, name);
    if (!at) return 0;
    at = strchr(at, ':');
    if (!at) return 0;
    at += 1;
    while (*at == ' ' || *at == '\t') at++;
    size_t n = strcspn(at, "\n");
    snprintf(value, sizeof value, "%.*s", (int)n, at);
    return value;
}

static char *slurp(const char *path, size_t *len) {
    static char buf[1 << 16];
    int fd = open(path, O_RDONLY);
    if (fd < 0) return 0;
    size_t n = 0;
    long r;
    while (n < sizeof buf - 1 && (r = read(fd, buf + n, sizeof buf - 1 - n)) > 0) n += r;
    close(fd);
    buf[n] = 0;
    if (len) *len = n;
    return buf;
}

static int has_flag(const char *flags, const char *f) {
    char word[64];
    snprintf(word, sizeof word, " %s ", f);
    char padded[4096];
    snprintf(padded, sizeof padded, " %s ", flags);
    return strstr(padded, word) != 0;
}

static void *sleeper(void *a) {
    sleep(2);
    return 0;
}

int main(int argc, char **argv) {
    setvbuf(stdout, 0, _IONBF, 0);
    /* The CPU. */
    unsigned a, b, c, d;
    __cpuid(0, a, b, c, d);
    char vendor[13];
    memcpy(vendor, &b, 4);
    memcpy(vendor + 4, &d, 4);
    memcpy(vendor + 8, &c, 4);
    vendor[12] = 0;
    __cpuid(1, a, b, c, d);
    unsigned family = (a >> 8 & 15) + ((a >> 8 & 15) == 15 ? (a >> 20 & 255) : 0);
    unsigned model = (a >> 4 & 15) | ((a >> 8 & 15) == 6 || (a >> 8 & 15) == 15 ? (a >> 16 & 15) << 4 : 0);
    char brand[49] = {0};
    for (unsigned i = 0; i < 3; i++) {
        __cpuid(0x80000002 + i, a, b, c, d);
        memcpy(brand + 16 * i, &a, 4);
        memcpy(brand + 16 * i + 4, &b, 4);
        memcpy(brand + 16 * i + 8, &c, 4);
        memcpy(brand + 16 * i + 12, &d, 4);
    }
    char *name = brand;
    while (*name == ' ') name++;
    char *info = slurp("/proc/cpuinfo", 0);
    char *v = info ? field(info, "vendor_id") : 0;
    printf("/proc/cpuinfo: vendor_id as CPUID's %s\n", v && !strcmp(v, vendor) ? "yes" : "no");
    v = info ? field(info, "cpu family") : 0;
    printf("  cpu family as CPUID's %s\n", v && (unsigned)atoi(v) == family ? "yes" : "no");
    v = info ? field(info, "model\t") : 0;
    printf("  model as CPUID's %s\n", v && (unsigned)atoi(v) == model ? "yes" : "no");
    v = info ? field(info, "model name") : 0;
    printf("  model name as CPUID's %s\n", v && !strcmp(v, name) ? "yes" : "no");
    v = info ? field(info, "flags") : 0;
    __cpuid(1, a, b, c, d);
    int agree = v != 0;
    if (v) {
        agree &= has_flag(v, "sse2") == !!(d & bit_SSE2);
        agree &= has_flag(v, "sse4_2") == !!(c & bit_SSE4_2);
        agree &= has_flag(v, "avx") == !!(c & bit_AVX);
        agree &= has_flag(v, "aes") == !!(c & bit_AES);
        agree &= has_flag(v, "pclmulqdq") == !!(c & bit_PCLMUL);
        agree &= has_flag(v, "popcnt") == !!(c & bit_POPCNT);
        __cpuid_count(7, 0, a, b, c, d);
        agree &= has_flag(v, "avx2") == !!(b & bit_AVX2);
        agree &= has_flag(v, "bmi1") == !!(b & bit_BMI);
    }
    printf("  flags as CPUID's: %s\n", agree ? "yes" : "no");
    char *arch = slurp("/proc/sys/kernel/arch", 0);
    printf("/proc/sys/kernel/arch: %s", arch ? arch : "none\n");
    struct utsname u;
    uname(&u);
    printf("uname: %s %s\n", u.sysname, u.machine);

    /* The process. */
    pid_t me = getpid();
    char *stat = slurp("/proc/self/stat", 0);
    int pid = 0, ppid = 0;
    char comm[64] = {0}, state = 0;
    if (stat) sscanf(stat, "%d (%63[^)]) %c %d", &pid, comm, &state, &ppid);
    printf("/proc/self/stat: its pid %d, its parent's %d, running %d, the name %s\n", pid == me, ppid == getppid(), state == 'R', comm);
    char *cm = slurp("/proc/self/comm", 0);
    printf("/proc/self/comm: %s", cm ? cm : "none\n");
    size_t len = 0;
    char *line = slurp("/proc/self/cmdline", &len);
    int same = line != 0;
    size_t at = 0;
    for (int i = 0; i < argc && same; i++) {
        same &= at < len && !strcmp(line + at, argv[i]);
        at += strlen(argv[i]) + 1;
    }
    printf("/proc/self/cmdline: the arguments %s\n", same && at == len ? "yes" : "no");
    setenv("R64M_PROC_TEST", "here", 1);
    char *env = slurp("/proc/self/environ", &len);
    int path_there = 0, set_after = 0;
    for (size_t i = 0; env && i < len; i += strlen(env + i) + 1) {
        path_there |= !strncmp(env + i, "PATH=", 5) && !strcmp(env + i + 5, getenv("PATH"));
        set_after |= !strncmp(env + i, "R64M_PROC_TEST=", 15);
    }
    printf("/proc/self/environ: PATH as it was started with %s, what was set after %s\n", path_there ? "yes" : "no", set_after ? "yes" : "no");
    char path[PATH_MAX], real[PATH_MAX];
    long n = readlink("/proc/self/exe", path, sizeof path - 1);
    path[n < 0 ? 0 : n] = 0;
    realpath(argv[0], real);
    printf("/proc/self/exe: the program %s\n", !strcmp(path, real) ? "yes" : "no");
    chdir("/tmp");
    n = readlink("/proc/self/cwd", path, sizeof path - 1);
    path[n < 0 ? 0 : n] = 0;
    printf("/proc/self/cwd: %s\n", path);
    int fd = open("/etc/hostname", O_RDONLY);
    char link[64];
    snprintf(link, sizeof link, "/proc/self/fd/%d", fd);
    n = readlink(link, path, sizeof path - 1);
    path[n < 0 ? 0 : n] = 0;
    printf("/proc/self/fd/N: %s\n", path);
    pthread_t t;
    pthread_create(&t, 0, sleeper, 0);
    usleep(100000);
    DIR *task = opendir("/proc/self/task");
    int threads = 0;
    struct dirent *e;
    while (task && (e = readdir(task))) threads += e->d_name[0] != '.';
    if (task) closedir(task);
    char *st = slurp("/proc/self/status", 0);
    char *th = st ? field(st, "Threads") : 0;
    printf("/proc/self/task: %d threads; status says %s\n", threads, th ? th : "nothing");

    /* /proc/self/mem: read and written at the process's own addresses. */
    static volatile long word = 0x1122334455667788;
    int mem = open("/proc/self/mem", O_RDWR);
    long got = 0;
    long r = pread(mem, &got, sizeof got, (off_t)(unsigned long)&word);
    printf("/proc/self/mem read: %ld bytes, the word %s\n", r, got == word ? "yes" : "no");
    long put = 0x55aa;
    r = pwrite(mem, &put, sizeof put, (off_t)(unsigned long)&word);
    printf("/proc/self/mem written: %ld bytes, the word now %#lx\n", r, word);
    lseek(mem, (off_t)(unsigned long)&word, SEEK_SET);
    got = 0;
    r = read(mem, &got, sizeof got);
    printf("/proc/self/mem by lseek and read: %ld bytes, %#lx\n", r, got);
    return 0;
}
