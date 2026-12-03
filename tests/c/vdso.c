/* The vDSO (R167, R168): the auxiliary vector's AT_SYSINFO_EHDR names an ELF
 * image the kernel puts in each process, whose functions a C library calls in
 * place of clock_gettime, gettimeofday, time and getcpu. Here: whether it is
 * given, whether it is an ELF image of x86-64 to be loaded at any address, which
 * of the functions it has (by its symbols, with their version), and what each
 * answers called as a function. */
#define _GNU_SOURCE
#include <elf.h>
#include <stdio.h>
#include <string.h>
#include <sys/auxv.h>
#include <sys/time.h>
#include <time.h>

static Elf64_Sym *symbols;
static const char *names;
static Elf64_Half *versions;
static Elf64_Verdef *defined;
static unsigned count;
static long load;

static void *found(const char *name) {
    for (unsigned i = 0; i < count; i++) {
        if (strcmp(names + symbols[i].st_name, name) != 0 || !symbols[i].st_value) continue;
        const char *version = "";
        if (versions && defined) {
            Elf64_Verdef *d = defined;
            for (;;) {
                if ((d->vd_ndx & 0x7fff) == (versions[i] & 0x7fff)) {
                    Elf64_Verdaux *x = (Elf64_Verdaux *)((char *)d + d->vd_aux);
                    version = names + x->vda_name;
                    break;
                }
                if (!d->vd_next) break;
                d = (Elf64_Verdef *)((char *)d + d->vd_next);
            }
        }
        printf("  %s: version %s\n", name, version);
        return (void *)(symbols[i].st_value + load);
    }
    printf("  %s: not there\n", name);
    return 0;
}

int main(void) {
    unsigned long base = getauxval(AT_SYSINFO_EHDR);
    printf("AT_SYSINFO_EHDR: given %d\n", base != 0);
    if (!base) return 0;
    Elf64_Ehdr *e = (Elf64_Ehdr *)base;
    printf("an ELF image %d, 64 bits %d, ET_DYN %d, x86-64 %d\n", memcmp(e->e_ident, ELFMAG, SELFMAG) == 0,
           e->e_ident[EI_CLASS] == ELFCLASS64, e->e_type == ET_DYN, e->e_machine == EM_X86_64);
    Elf64_Phdr *ph = (Elf64_Phdr *)(base + e->e_phoff);
    Elf64_Dyn *dyn = 0;
    load = -1;
    for (int i = 0; i < e->e_phnum; i++) {
        if (ph[i].p_type == PT_LOAD && load == -1) load = (long)base - (long)ph[i].p_vaddr + (long)ph[i].p_offset;
        if (ph[i].p_type == PT_DYNAMIC) dyn = (Elf64_Dyn *)(base + ph[i].p_offset);
    }
    printf("a PT_LOAD %d, a PT_DYNAMIC %d\n", load != -1, dyn != 0);
    if (!dyn || load == -1) return 0;
    Elf64_Word *hash = 0;
    for (; dyn->d_tag != DT_NULL; dyn++) {
        unsigned long at = dyn->d_un.d_ptr + load;
        switch (dyn->d_tag) {
        case DT_SYMTAB: symbols = (Elf64_Sym *)at; break;
        case DT_STRTAB: names = (const char *)at; break;
        case DT_HASH: hash = (Elf64_Word *)at; break;
        case DT_VERSYM: versions = (Elf64_Half *)at; break;
        case DT_VERDEF: defined = (Elf64_Verdef *)at; break;
        }
    }
    printf("DT_SYMTAB %d, DT_STRTAB %d, DT_HASH %d, DT_VERSYM %d, DT_VERDEF %d\n", symbols != 0, names != 0, hash != 0,
           versions != 0, defined != 0);
    if (!symbols || !names || !hash) return 0;
    count = hash[1];
    int (*cg)(clockid_t, struct timespec *) = (int (*)(clockid_t, struct timespec *))found("__vdso_clock_gettime");
    int (*gr)(clockid_t, struct timespec *) = (int (*)(clockid_t, struct timespec *))found("__vdso_clock_getres");
    int (*gt)(struct timeval *, void *) = (int (*)(struct timeval *, void *))found("__vdso_gettimeofday");
    time_t (*tm)(time_t *) = (time_t (*)(time_t *))found("__vdso_time");
    long (*gc)(unsigned *, unsigned *, void *) = (long (*)(unsigned *, unsigned *, void *))found("__vdso_getcpu");
    struct timespec now, by;
    clock_gettime(CLOCK_MONOTONIC, &now);
    if (cg) {
        int r = cg(CLOCK_MONOTONIC, &by);
        printf("clock_gettime by it: %d, within a second %d\n", r, by.tv_sec - now.tv_sec >= 0 && by.tv_sec - now.tv_sec <= 1);
        printf("  of clock 99: %d\n", cg(99, &by));
    }
    if (gr) {
        struct timespec res = {-1, -1};
        int r = gr(CLOCK_MONOTONIC, &res);
        printf("clock_getres by it: %d, %ld.%09ld\n", r, (long)res.tv_sec, res.tv_nsec);
    }
    clock_gettime(CLOCK_REALTIME, &now);
    if (gt) {
        struct timeval tv;
        int r = gt(&tv, 0);
        printf("gettimeofday by it: %d, within a second %d\n", r, tv.tv_sec - now.tv_sec >= 0 && tv.tv_sec - now.tv_sec <= 1);
    }
    if (tm) {
        time_t t = 0;
        time_t r = tm(&t);
        printf("time by it: the same as stored %d, within a second %d\n", r == t, r - now.tv_sec >= 0 && r - now.tv_sec <= 1);
    }
    if (gc) {
        unsigned cpu = 99999;
        long r = gc(&cpu, 0, 0);
        printf("getcpu by it: %ld, a cpu set %d\n", r, cpu != 99999);
    }
    return 0;
}
