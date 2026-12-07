# 0025: This repository is the translator, and only that

**Status**: accepted (2026-12-07, the owner: 「こいつはやっぱりX86_64をうまくやる
だけに集中するか ここが太って遅くなったら本末転倒だ」)

## Context

More is wanted on top of r64m than Linux programs in a container: programs of
another system, with a screen and sound. Each of those could be grown inside
r64m, and each would add code and calls to the path every program takes.
[0018](0018-one-thing-well.md) says r64m does one thing; this says where the
line is as more is built.

## Decision

1. **In this repository**: the instructions (today's, the newer 64-bit ones,
   and code of 32 bits), the bridge to Linux, and the tests that hold them.
2. **Not in it**: anything that stands on r64m. A layer that runs another
   system's programs, a screen, sound, a GPU's server and the programs
   themselves go to another repository, made when that work begins.
3. **What runs beside r64m is the host's own code.** A server that draws or
   plays runs as an Arm process, not under r64m, and is reached as any program
   reaches a server: by the system calls r64m already hands on.
4. **r64m is not changed for what stands on it**, except to run an
   instruction or a system call rightly. If something above needs r64m to know
   about it, the answer is first looked for above.

## Consequences

- What r64m does today (an unchanged x86-64 Linux image under `docker run`)
  keeps working at every step; the container's suites hold that.
- Speed stays measured on r64m alone, so a slower r64m is seen here and not
  hidden under what stands on it.
- [0003](0003-64-bit-only.md) (64 bits only) is revisited when the stage of
  32 bits begins.
