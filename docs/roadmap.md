# Roadmap

What r64m is for ([0018](adr/0018-one-thing-well.md)): on an Arm64 Linux host, behave as
x86-64, so that software built for x86-64 keeps running when the machine under it is
Arm. Done means three things ([0020](adr/0020-what-done-means.md)): unchanged images
run, at twice QEMU's user mode or better by the clock of whoever waits, with a list of
the images that are known to run. The aim for speed past that is twice native's time
([0026](adr/0026-the-aim-is-twice-native.md)).

The aim this roadmap is laid out against: **the first generation of x86-64 software
(x86-64-v1) needs no x86 machine kept for it.** Then the next generation.

Stages, not dates. Each step is an experiment with a card in
[experiments.md](experiments.md) before it runs, and its result after.

## Where it stands (0.2, beta)

- What an Ivy Bridge runs in user mode (R101 to R120): x86-64-v2, AES-NI,
  PCLMULQDQ, AVX's first generation, F16C, MMX, each instruction held to the real
  machine, and CPUID says so. What programs choose of it is in the JIT's blocks
  (stage 3). `--cpu=v1` is the CPU r64m was.
- What a Haswell adds, where asked for (`R64M_CPU=haswell`; R233 to R306): BMI,
  FMA and AVX2, held to a rented machine and translated. The second beta,
  0.2.0-beta.2, was tagged on 2026-12-19 with the README's numbers taken again
  (R307): numpy's work 2.8 times native's time, 2.7 as a Haswell.
- Official images run unchanged under `docker run`: seventeen of them, from BusyBox
  and GCC to a JVM, PostgreSQL, and Ruby, PHP and Erlang with their own compilers on.
  About 130 cases are held to what a real x86-64 machine printed. The list:
  [images.md](images.md).
- A JIT with blocks joined, returns predicted, and translations kept from one
  process to the next (in memory shared by a process tree, or across runs in
  `R64M_CACHE`: [0021](adr/0021-translations-kept-across-processes.md)).

## 1. Trust: x86-64-v1 without surprises

What makes it safe to retire an x86 machine.

- Done (R100): R085 found and fixed, with a test that holds it. (Java's `keytool`
  failed when blocks were made at their first arrival, `--jit-hot=1`: a comparison's
  flags were lost when a store between it and its jump was refused.) Still to run
  with the fix on Graviton, where it failed most.
- A list of images known to run, each with what was run in it, kept in the
  repository ([images.md](images.md), begun 2026-11-29) and grown from reports
  ([Discussions](https://github.com/y6ui3i/r64m/discussions)).
- The images on that list run by CI (on its arm64 runners, as the cases are now), so
  that one that stops running is seen at once.
- Every release measured on Graviton beside QEMU and the host's own code (R093), so
  that a slower release is seen before it is released.
- **Where images are really run** (planned, not tried yet). Everything so far is
  `docker run` on one host. An orchestrator adds what that does not show: limits
  on memory and processors that a program reads to size itself (a JVM's heap),
  the signal that stops a task and the time it is given, and an image of several
  architectures, of which an Arm node takes Arm's unless x86-64's is asked for
  by name.
  - ECS on EC2 and EKS, on Graviton nodes: r64m is registered with the node's
    kernel as QEMU is (`binfmt_misc`: at the instance's start, or by a privileged
    DaemonSet). One image under ECS on EC2 first.
  - Fargate gives no node to register with. What could run there is another
    thing: an Arm image that holds r64m and an x86-64 file system, with r64m as
    its first program. That is not "unchanged images", and is only noted.
- **The Arm it needs, said**: r64m's own code uses instructions that the first
  Armv8 has not (the atomics of Armv8.1 for CMPXCHG16B, the ordered loads of
  Armv8.3 on hosts without x86's order of memory). Apple's processors and
  Graviton 2 and later have them. What r64m does on a host without them is not
  tried; the least Arm it runs on is to be found and written in the README.

## 2. Breadth: everything an Ivy Bridge has, at once

([0022](adr/0022-every-instruction-of-ivy-bridge.md).) Added a few at a
time, new instructions touch the same places again and again (the decoder, the state,
the signal frame, CPUID), and each step is a processor no real machine is. So: all
of it first, in the interpreter, each instruction held to the real machine (an Ivy
Bridge); CPUID raised once, when all of it is there; then the JIT, for what is
counted as slow.

- The decoder and the instruction table take VEX from the start; what there is
  (SSE, SSE2) moves into the table first.
- x86-64-v2: SSE3, SSSE3, SSE4.1, SSE4.2, POPCNT, CMPXCHG16B, LAHF/SAHF (RHEL 9's
  generation).
- AES-NI and PCLMULQDQ.
- AVX, the first generation (VEX, the YMM state, XSAVE, the signal frame), and F16C.
- CPUID says Ivy Bridge (`--cpu=v1` says the old one, for measuring and as a way
  back). The images of [images.md](images.md) run again, and
  `mongo:7`'s `mongod`, which stopped for want of AVX (R097), is tried again.
- Done to here (R120, 2026-11-30): the cases there were pass by the three ways
  with CPUID raised, and NetHack is built as before. `mongod` starts; `mongosh`
  does not run, with either CPU (R097's next).
- `--jit-why` counts what the interpreter is left with; those go into blocks. AES
  and PCLMULQDQ have Arm's nearly one for one (`AESE`/`AESMC`, `PMULL`); SSE4.2's
  string comparisons have none and may stay the interpreter's.

### More cases, and what they are measured by (planned, not begun)

A row of the table is held to the real machine one instruction at a time, and the
images run about 130 cases. What lies between is to be filled, the rulers first.

This does not stand before the third stage. Speed begins when the cases there
were before the instructions were added, and NetHack, run as they did with CPUID
raised (the owner, 2026-11-30). What is below goes on beside it, the counting
first, since the same counts say where the time goes; and the sequences made at
random early, since work on the JIT is where faults come in.

The rulers:

- **What was run is counted**: each row of the table and each instruction outside
  it, by its form (a register or memory, legacy or VEX, 128 bits or 256) and by
  who ran it (the interpreter or a block). What no case runs is then a list, and
  what the interpreter runs often is the JIT's order of work.
- **A trace's line holds all of the state**: the x87's registers and what was
  written to memory are not in it today, so a wrong result there shows only if a
  later instruction brings it into a register.
- **Expected output is the real machine's**, for every kind of case below: a
  suite is run on the Ivy Bridge first, and what r64m prints is held to that,
  not to the suite's own word that it passed.

Then the cases:

1. Sequences of instructions made at random (prefixes, addressing, flags handed
   from one to the next), stepped on the real machine and by r64m.
2. Libraries that test their own SIMD code against a plain one (FFmpeg's, x264's
   and dav1d's `checkasm`; OpenSSL's tests).
3. glibc's own tests of its string functions, with each variant it can choose
   forced in turn.
4. The test suites of languages and databases (Python's, Perl's, PostgreSQL's
   regression tests), by the weekly job: what fails is sorted into r64m's fault
   and the environment's (time, `/proc/cpuinfo`, which is the host's), in the
   ledger.

Not measured by any of these, and needing its own: threads on a host without
x86's order of memory. A fault there is rare, so the ruler is a count over time,
and the conditions are made, not waited for.

## 3. Speed: fewer times the host's own code

Measured against the same work built for arm64 on the same host (R082, R093).

- See where the time goes: the generated code named for `perf` (a map of blocks to
  the guest's functions), so that each cut is chosen by numbers.
- Fewer host instructions for each guest one, and the code that runs often laid out
  together (R082: the front end and the instruction cache are where r64m loses most).
- Threads on hosts without x86's order of memory (Graviton): fewer ordered loads and
  stores where none is needed.
- The first run of a program cheaper (R089 to R092).
- The numbers against QEMU taken again once CPUID is raised (stage 2): libraries
  then choose other instructions, and what is slow changes.
- box64 measured beside QEMU from then on (planned): the same images on the same
  Graviton. It is the fast one of its kind, by other means (calls into the host's
  own libraries, and exactness given up where a program does not miss it), so it
  says how far r64m is from what can be had, where QEMU says only how far it is
  from the usual.

## 4. The 64-bit instructions since Ivy Bridge, all of them

Everything up to the newest generation (AVX2, BMI, FMA, MOVBE, LZCNT, AVX-512
and what came after), as stage 2 was done: the interpreter first, each
instruction held to the real machine, CPUID raised once, then the JIT for what
is counted as slow. The real machine is rented (see "A rented machine as the
oracle" below).

- A Haswell's (R233 to R239, 2026-12-09 and 10): FMA, MOVBE, LZCNT, BMI1, BMI2
  and AVX2 in the interpreter, behind `--cpu=haswell`, with a Haswell's CPUID.
  Without the option r64m is the Ivy Bridge still. What it is held to is the
  Haswell a guest of a rented machine sees (a Xeon E5-2666 v3 by its CPUID, a
  later CPU under its hypervisor: R238), not Haswell silicon. The translator
  leaves what is new to the interpreter, so a program that takes it is slower
  than as an Ivy Bridge: the translator is next.

Before it, a line is drawn: a beta, and the numbers in the README taken again.
The numbers are taken (R231, 2026-12-08: the build 2.3 times native's time and 3.5
times as fast as QEMU, where R198 two days before had 3.1 and 2.6); the beta is 0.2.0-beta.1,
tagged on 2026-12-08.

## 5. Code of 32 bits

Code of 32 bits inside a 64-bit process, held to the Ivy Bridge. Proposed: the
code only, and not Linux's 32-bit system calls, so a 32-bit Linux program is
not run. This changes [0003](adr/0003-64-bit-only.md), by an ADR of its own
when the stage begins.

Instructions come first, upward and downward both, so that when a program of
any kind fails it is not for want of an instruction.

## Later

- **A rented machine as the oracle** (tried in R232, 2026-12-09: a Granite Rapids
  under KVM steps as the Ivy Bridge does, 378 of 386 traces the same bytes and the
  rest the generation's; its CPUID is `tests/vectors/c8i.cpuid`). Everything r64m is
  held to today was taken on one machine, an Ivy Bridge on a desk. The oracle is a
  program that steps another by `ptrace` and writes what the CPU did
  (`cargo xtask vectors HOST`), and HOST is any x86-64 Linux that SSH reaches: a
  cloud instance of the generation wanted, for the hours the traces take. Then
  anyone can take the traces again without owning the processor, and a newer
  generation is a matter of renting one. Before it counts:
  - the machine says which CPU it is: its CPUID, leaf by leaf, kept beside the
    traces taken on it (one kind of instance is not always one processor);
  - the traces whose answers do not depend on the generation are taken there
    first and are the ones kept from the Ivy Bridge, byte for byte: that says
    stepping under a hypervisor is stepping;
  - what a hypervisor or its kernel changes (the CPUID bits it hides, the faults
    that depend on what the kernel has switched on) is written down and kept out
    of the cases, as VMX's two instructions were in R119;
  - speed is still measured on real machines, not rented ones.
- Long-running servers, and a boundary of security: wished for, not begun
  ([0008](adr/0008-a-programs-memory-is-the-hosts.md) says r64m is not one today).
- The cache's size kept within a limit; translations shared through memory in a
  process tree (0021's (c)).

## Not on it

A whole machine (a kernel booted, devices emulated), and other guests or hosts than
x86-64 on Arm64 Linux. If a machine is ever wanted, it comes by a fork, never grown
inside ([0018](adr/0018-one-thing-well.md)).

What stands on r64m is not in it either ([0025](adr/0025-the-translator-only.md)):
a layer that runs another system's programs, a screen, sound, a GPU. Those are
another repository's, with r64m under them unchanged.

What you would like to run, or what you wish r64m did, changes this order: tell us in
[Discussions](https://github.com/y6ui3i/r64m/discussions).
