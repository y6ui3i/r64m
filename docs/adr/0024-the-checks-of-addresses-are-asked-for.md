# 0024: The checks of addresses are asked for, not given

**Status**: accepted (2026-12-07, the owner: 「規定はOFFでメモリチェック厳密化フラグ
みたいなものをオプションを追加するか」, and of what goes with it: 「まとめられる、
遅くしている例外関連の処理はstrict-memoryにまとめたいね」)

## Context

Generated code reaches the guest's memory by adding the guest's address to the base
of the reservation. Since R143 it has looked at each address first: one with a bit
set at or above the memory's size is left to the interpreter, which gives x86's
fault. That was a promise: an address outside the guest's memory is the guest's
SIGSEGV, never r64m's own memory. R208 holds RSP to it where a block goes on to
another, and R119 looks likewise at the low bits of an address that x86 wants at a
multiple of sixteen (MOVAPS and its kind fault there on the real machine).

None of the three is ever taken by a program that is right. What they cost is paid
by every program: two host instructions where the check is not known to be spare,
some 2 ×10⁹ of `cc1`'s 19 ×10⁹ (R209's count; R213). box64, which r64m is measured
against, has no such check.

What the promise protects is r64m's own memory from the program it runs. But one
r64m is one program: what a wild pointer can spoil is that program's own run, as it
spoils its own process on the real machine. Nothing outside the process is reached
either way, and the program can do what it likes by the kernel's calls already.

## Decision

1. **By default generated code does not look at an address before it uses it.** The
   checks of R143 and R208, and R119's of an address's low bits, are not written.
2. **`--strict-memory` writes them**, all three, as they were. It is r64m's own
   option and is handed on to the programs a program starts.
3. **The interpreter is as it was**: it asks the list of regions (0010) and gives
   x86's answer whatever the option. So is a division, which the host does not
   refuse and r64m must: programs take SIGFPE and go on.
4. **What a fault in generated code is stays as it was**: the instruction is the
   interpreter's, which finds what x86 makes of it. An address outside the memory
   that the host refuses is therefore still the guest's SIGSEGV. The reservation has
   4 MB before it and after it where nothing is ever mapped, so an address a little
   below zero or a little past the end is refused.
5. **Translations kept (0021) are kept apart** by whether they were made with the
   option.
6. **The tests**: the unit tests are run with the checks, and hold what the checks
   do; they hold too what is left without them (point 4). The container's suites
   run as a user runs r64m, without the option, in the CI; with it they are run
   by hand before a change to how generated code makes an address is merged.

## Consequences

- Without the option r64m differs from the real machine in two places, both only
  for a program that is already wrong:
  - an address far outside the guest's memory that falls, with the base added, on
    memory r64m itself has mapped is read or written there, and r64m may fail
    later and elsewhere;
  - Arm's Linux ignores an address's top byte, so an address that is a good one
    but for its top byte reaches the guest's page that the rest names, where x86
    faults; and an address not at a multiple of sixteen is read by MOVAPS and its
    kind as MOVUPS would read it.
- `--strict-memory` is for telling a program's wild pointer from a fault of r64m's
  own, and for testing what makes addresses.
- What is compared with box64 is r64m without the option: like with like.
- This takes back the promise R143 made as a default. R143's card, R146, R148,
  R208 and R119 stand as what the option does.
