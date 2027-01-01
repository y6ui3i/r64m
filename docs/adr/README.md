# Decisions

One file for each decision that shapes r64m: what was decided, why, and what follows from
it. A decision is written when it is made, numbered in order, and not rewritten
afterwards: one that is changed gets a new file that names the one it replaces.

The ledger (`../experiments.md`) says what was measured. These say what was decided. A
decision that rests on a measurement names the experiment (R-numbers are this
repository's, E-numbers are g64m's, in its `docs/experiments.md`).

Each file has: **Status** (accepted, or replaced by which), **Context**, **Decision**,
**Consequences**.

| | |
|---|---|
| [0001](0001-a-rebuild-in-rust.md) | A rebuild in Rust, not a port of g64m's code |
| [0002](0002-main-waits-for-a-version-that-works.md) | `main` is not updated until r64m does what g64m does (the bar changed by 0018) |
| [0003](0003-64-bit-only.md) | 64-bit only: no 16-bit, no 32-bit, no BIOS |
| [0004](0004-one-executable.md) | One executable |
| [0005](0005-loaders-in-host-code.md) | A program and a kernel are loaded by host code |
| [0006](0006-tests-are-data.md) | Tests of behaviour are data, run by a harness |
| [0007](0007-simple-first.md) | The simple form first; what g64m added is added again only when counted |
| [0008](0008-a-programs-memory-is-the-hosts.md) | A program's memory is the host's, with the host's protection |
| [0009](0009-two-crates.md) | Two crates from outside: `libc` in the program, `libtest-mimic` for the tests |
| [0010](0010-the-interpreter-asks-the-list.md) | The interpreter asks the list of regions; generated code does not |
| [0011](0011-the-goal.md) | The goal for 64 bits: HTTPS through nginx to FastAPI, in an x86-64 container |
| [0012](0012-rust-only-g64m-for-reference.md) | Rust only; g64m is read, not built upon |
| [0013](0013-macos-reserves-less.md) | On macOS the reservation is 2^40 bytes |
| [0014](0014-the-jit.md) | The JIT: blocks for arm64, the simple form first |
| [0015](0015-sse-in-blocks.md) | SSE in blocks: the host's vector registers, the interpreter for what is not a number |
| [0016](0016-only-writable-code-is-guarded.md) | Only code the guest may write is guarded against writes |
| [0017](0017-the-containers-way.md) | The container's way: a program's system calls are the host kernel's |
| [0018](0018-one-thing-well.md) | r64m does one thing: on Arm, it behaves as x86-64; a machine may come of it by a fork |
| [0019](0019-threads-and-signals.md) | A thread is the host's thread; a signal is the host's signal, delivered between blocks; memory ordered between threads as x86 orders it |
| [0020](0020-what-done-means.md) | What done means: it runs in unchanged images, it is twice QEMU by the client's clock, a list of images is compatible; the primitives are a tool |
| [0021](0021-translations-kept-across-processes.md) | Translations kept from one process to the next: in memory shared by a process tree, or in a directory named by `R64M_CACHE` |
| [0022](0022-every-instruction-of-ivy-bridge.md) | Every instruction an Ivy Bridge has, in the interpreter first and held to the real machine; then CPUID says Ivy Bridge (an option names another CPU), and the JIT takes what is counted as slow |
| [0024](0024-the-checks-of-addresses-are-asked-for.md) | The checks of addresses are asked for (`--strict-memory`), not given |
| [0025](0025-the-translator-only.md) | This repository is the translator, and only that: what stands on r64m (another system's programs, a screen, sound, a GPU) is another repository's |
| [0026](0026-the-aim-is-twice-native.md) | The aim is twice native's time: a work takes no more than twice what it takes built for arm64; twice QEMU's speed, the first aim, is kept as a floor |
| [0027](0027-x87-called-for-from-blocks.md) | An x87 instruction is called for from generated code: the arithmetic stays the interpreter's, the instruction is read once, and what is not finished is the interpreter's |
