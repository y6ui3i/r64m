# 0022: Every instruction an Ivy Bridge has, in the interpreter first; then CPUID says Ivy Bridge

**Status**: proposed (2026-11-30). The owner's decision of 2026-11-29 is the first
three points; points 5 and 6 each hold two ways and wait for the owner's word.
Nothing is built until this is accepted.

## Context

r64m is x86-64-v1 (the integer instructions, the x87, SSE, SSE2) and CPUID says no
more. The roadmap had the next generation as its third stage, to be added a few
instructions at a time, chosen by what real images run.

Adding them a few at a time touches the same places again and again: the decoder
(prefixes, the three-byte maps, then VEX), the state (XMM grows to YMM), the signal
frame, CPUID, `AT_HWCAP2`. Each addition is a new reading of the same code, and each
raises CPUID by one bit, so each is a new CPU that no real machine is: the oracle is
one machine (hal: an i7-3770K, Ivy Bridge), and a set of features between v1 and
Ivy Bridge is a processor that cannot be asked anything.

Images already meet the edge. `mongo:7`'s `mongod` uses AVX without asking (R097).
RHEL 9's generation is built for x86-64-v2 (not tried here yet: what such an image
does on a v1 processor is to be seen, not assumed).

The owner (2026-11-29): implement everything first in the interpreter, hold it to
hal, and then make fast what `--jit-why` counts as slow.

## Decision

1. **The scope is what an Ivy Bridge runs in user mode, all of it.**
   - x86-64-v2: SSE3, SSSE3, SSE4.1, SSE4.2 (with CRC32 and the string comparisons),
     POPCNT, CMPXCHG16B, LAHF/SAHF.
   - AES-NI and PCLMULQDQ, with their VEX forms.
   - AVX, the first generation: the VEX encoding, the YMM state, the 256-bit forms
     of the floating-point instructions, the 128-bit VEX forms of the integer ones,
     VZEROUPPER and VZEROALL, XGETBV, XSAVE, XSAVEOPT and XRSTOR, and the YMM halves
     in a signal's frame.
   - F16C.
   - Not in it: AVX2, BMI1, BMI2, FMA, MOVBE, LZCNT (x86-64-v3). hal has none of
     them, so nothing could say what is right. They stay under "Later" in the
     roadmap until there is a machine of Haswell's generation to ask.
   - To be settled in the first experiment, by reading hal's CPUID leaf by leaf: the
     smaller things hal has that a user's program can reach (RDRAND, RDTSCP,
     RDFSBASE and its three sisters, the fast `rep movsb` bit, MMX's own
     instructions, which are owed since R032). Each is either implemented or its
     bit is left clear, and the list of which says why.

2. **The interpreter first, all of it; the JIT after, by count.** An instruction is
   written once, in the interpreter, in its plain form (0007), and held to hal.
   Blocks end at an instruction they do not hold and leave it to the interpreter, as
   they do today (0014). When everything is in, `--jit-why` on the images of
   [images.md](../images.md) says which of the new instructions cost time, and those
   are given to blocks, each by an experiment of its own. An instruction no image
   runs often stays the interpreter's for good.

3. **The decoder and the instruction table take VEX from the start.** Not a second
   decoder beside the first.
   - One decoded form for both encodings: the map (0F, 0F38, 0F3A), the mandatory
     prefix (none, 66, F3, F2), the vector length (128 or 256), W, and the second
     source register (VEX.vvvv), which the legacy encoding leaves empty. The legacy
     prefixes fill the same fields that the two- and three-byte VEX prefixes fill.
   - One table, keyed by (map, prefix, opcode). Each row says which encodings it has
     (legacy, VEX.128, VEX.256), its operands, and the function that does it. The
     function is written over a vector length and a rule for the upper bits: a
     legacy form leaves bits 128 and above as they were, a VEX form zeroes them.
     That rule is one place, not one per instruction.
   - What the CPU refuses is in the table too: VEX with a LOCK, 66, F2, F3 or REX
     before it, VEX.L set where the form has no 256 bits, vvvv not 1111b where it is
     not used. All are an invalid opcode, and each kind has a case from hal.
   - The state: sixteen registers of 256 bits and XCR0. The blocks' rule that the
     guest's XMM live in the host's v0 to v15 (0015) stands: a block that holds
     only legacy SSE does not read or write the upper halves, which stay in the
     state. What a block does with a VEX form is decided when one is given to
     blocks (point 2).
   - The existing SSE and SSE2 instructions move into the table in the first step,
     before anything new is added, and the traces say nothing changed.

4. **How each instruction is held to hal.** Three kinds of evidence, none of them
   another emulator's.
   - **Traces** (0006), as now: a case in assembly, run on hal by an oracle that
     steps it and writes one line a step, and r64m's trace is that, byte for byte.
     The traces there are were taken by g64m's oracle, which is C; 0012 said that
     when a new trace has to be taken the oracle is written again in Rust, and this
     is when. It is the first step, and it is held to the old traces: taken again on
     hal by the new oracle, they must be the old ones byte for byte. Then the line
     grows the YMM registers and MXCSR for the new cases.
   - **Tables of operands, for the instructions whose results are data**: for each
     row of the table, a generated program runs it over the operands that break
     things (zeros, the signed and unsigned edges, NaNs quiet and signalling,
     denormals, infinities, every rounding mode, every immediate where the
     immediate selects, as in the string comparisons, the blends and the rounds)
     and over a fixed stream of random ones, with a memory operand at an aligned and
     at an unaligned address. What hal prints is kept; r64m must print the same.
     The generator is Rust, in this repository (0012). A row with no such case
     fails the build of the tests: the table is the list of what must be tested.
   - **Faults**: an aligned form given an unaligned address (and the VEX form of the
     same, which does not fault), an encoding the CPU refuses, a load across a page
     that is not there. The signal, its code and its address are hal's.
   - Then the images: the cases of `tests/container/` by the three ways, with CPUID
     raised, since a C library that sees SSE4.2 and AVX takes other paths through
     `memcpy` and `strlen` in every program there is. This is the largest test of
     all and comes last.
   - MXCSR's six sticky flags and the rounding mode in arithmetic are owed since
     0015 ("Not yet"). The tables of operands print MXCSR, so they are owed now:
     the interpreter gets them right in this work, or the tables could not be
     hal's.

5. **CPUID: when it changes, and whether there is a switch.** Two ways; the owner
   leans to (a).
   - **(a) At once, and no other.** While the work goes on CPUID says v1, as today.
     When every row of the table is held to hal, CPUID becomes hal's, in one change:
     leaf 1, leaf 7, leaf 0Dh (the XSAVE area's layout), the brand string, and
     `AT_HWCAP2` and the rest of what the kernel says. Programs become slower where
     their libraries now choose instructions that only the interpreter has; that is
     measured, and made fast after (point 2). There is one r64m and it is one
     CPU.
   - **(b) The same, with a switch that names the CPU: `--cpu=v1`** (and the
     environment's word for it, since a container's programs are started by
     `execve`). The default is Ivy Bridge, as in (a). The switch is for two things.
     Measuring: the same image by the same r64m with the old and the new answer
     says what the new paths cost, where otherwise the comparison is between two
     builds. A way back: an image that ran yesterday and does not run today runs
     again by one word while the fault is found.
     What it costs: a second set of answers to keep true (CPUID, `AT_HWCAP`,
     `/proc/cpuinfo` if it is ever given), a second way through every suite or an
     untested one, and a CPU that is not hal: "v1" is a real level but no machine
     here is one, so under the switch r64m says what it cannot be held to. (It says
     that today.) If (b), then only these two names, each a whole CPU, never single
     features: no `--cpu=ivybridge,-avx`.
   - Claude proposes (b), with `v1` run by the weekly job only, and taken out again
     when the JIT has caught up, if it has not earned its keep. The owner decides.

6. **Open: an instruction CPUID says is not there.** Today r64m ends with its own
   words (`an instruction not written yet: C5`) and the code 2 (R097). The real
   machine raises an invalid-opcode fault and the kernel sends SIGILL, which ends
   the process with the code 132 or goes to the program's handler if it has one
   (`mongod` has none; a program that tries an instruction under a handler would go
   on).
   - **(a) SIGILL to the guest**, as the real machine: `si_code` ILL_ILLOPN,
     `si_addr` the instruction. With no handler the process ends by the signal, and
     r64m still says, on its own standard error, which bytes it was: without that
     line a missing instruction is found only by guessing.
   - **(b) As today**, r64m's own end.
   - What separates them is whether r64m knows the instruction to be absent or does
     not know it at all. After this work the table says which: bytes that hal
     refuses, or that hal's CPUID says are not there, are the guest's SIGILL, as
     `ud2` is now; bytes hal runs and r64m has no row for are r64m's lack, and
     ending with r64m's words there is the honest answer, since a SIGILL would be
     r64m claiming the processor refused them. Claude proposes that split. The owner
     decides; a case from hal (a handler that catches SIGILL from an AVX2
     instruction and goes on) holds whichever is chosen.

## Consequences

- The roadmap's third stage comes first: breadth before speed, since the speed to be
  won depends on which instructions the libraries choose once CPUID is raised.
- The work is steps, each an experiment with a card and a pull request, CPUID
  unchanged until the last: the table with what exists moved into it; the trace line
  and the oracle grown; v2's instructions; AES and PCLMULQDQ; VEX, YMM, XSAVE and the
  signal frame; F16C; then CPUID, the images, and `--jit-why`.
- Until the last step a program sees v1 and uses none of it, so nothing new is
  reached by an image and everything rests on the traces and the tables. That is the
  price of raising CPUID once.
- R085, MariaDB's R096 and the measurements on Graviton go on beside this; none
  waits for it.
- The numbers of 0020's second point (twice QEMU) are taken again after CPUID is
  raised, and may be worse for a while. That is written down when it is seen, not
  hidden by leaving CPUID low.
