# 0027: An x87 instruction is called for from generated code

**Status**: accepted (2027-01-02, the owner: the design as it was explained on
2027-01-01, then the trials R317 and R320, then 「つづきやろうか」)

## Context

[0015](0015-sse-in-blocks.md), point 8, keeps the x87 out of blocks: it is 80 bits
by soft arithmetic, the host has nothing like it, and x86-64 code uses it for
`long double` only. That last is true of code built against glibc. musl's `printf`
formats every float as a `long double`: awk formatting 600,000 floats ran 84
million x87 instructions, one or two at a time between blocks, and took 12.8 times
native's seconds (R315).

A block ended before each of them; r64m was gone out to, the place looked for, the
instruction read again by the interpreter and run, a block looked for and gone
into. R316 made that way shorter and took 2%. R317 called the interpreter's `step`
from generated code instead: 7%, 10% once the other instructions of that work were
in blocks. R320 read the instruction once, when the block is made: 20%.

## Decision

1. **Generated code calls Rust for an x87 instruction and goes on.** The arithmetic
   stays the interpreter's, the same code: no result can differ from what the
   interpreter gives, and the interpreter is what is held to the real CPU's traces.
   Nothing of the x87 is translated to the host's floats (80 bits against 64).

2. **The call is through one piece of assembly**, whose address generated code
   takes from the `Cpu` (a block kept for another process, 0021, holds no address
   of r64m's own). It stores the guest's sixteen registers in the `Cpu` as the way
   out does, and the XMM registers and the host's flags of exceptions if a block
   has loaded them (0015, A; R116); calls; loads them all again; and looks for a
   signal that came meanwhile as the way in does (the host's handler knows the
   stretch after the look as it knows the way in's).

3. **The instruction is read when the block is made**: the prefixes, the opcode,
   how long it is. What is called is given its address and those, and goes
   straight to the interpreter's x87 piece.

4. **What is not finished has changed nothing, and is the interpreter's**: a fault
   of its memory operand, an exception raised before and unmasked, an opcode not
   written. The block leaves at that instruction by the way out it has for a
   division (`LEFT_FOR_THE_INTERPRETER`), and the interpreter does what it does
   today, the signal included.

5. **The instructions that read or write RFLAGS are called for too, with the
   blocks' record of the flags across the call** (since R322; at first they
   stayed the interpreter's). The call stores the record in the `Cpu` and loads
   it after. FCMOVcc has the record settled into RFLAGS before it runs, and the
   record after is "as RFLAGS has them". FCOMI, FUCOMI and their popping forms,
   when finished, leave a record of two doubles compared that has their ZF, PF
   and CF, which a jump in a block is answered from. (FNSTSW AX is called for:
   AX is in the `Cpu` across the call.)

6. **`--jit-check` compares the x87's registers, its control and status words and
   which parts of the state are in use**, as it compares the rest.

## What it costs and what it leaves

- A call is some forty host instructions around the Rust code when no block has
  loaded the XMM registers, and thirty-odd more when one has.
- The first step puts x87 instructions in blocks of their own (those in a row,
  eight at most), joined to the blocks before and after. Inside ordinary blocks is
  a card of its own.
- The arithmetic itself is untouched, and is what is left: 80 bits in integers.
