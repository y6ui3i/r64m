# 0026: The aim is twice native's time

**Status**: accepted (2026-12-13, the owner: 「とりあえず、最適化の段になったら、実機の2倍まで
最適化ループ回せる？」, and of the aim as the documents had it: 「ドキュメントが2倍になってるから
そこ直すか」)

## Context

[0018](0018-one-thing-well.md) set the aim at twice QEMU's speed, and
[0020](0020-what-done-means.md) made that the measure of "fast" for the goal. On
2026-12-08 (R231, on Graviton3) r64m is 1.9 to 5.6 times as fast as QEMU's user mode
on the nine works of the README's table: seven are past twice, and the two that are
not are at 1.94 and 1.99. An aim that is met says nothing of what to do next. Since
2026-12-03 the work has been held to a second line, three times the time of the
same work built for arm64; one compilation is at 2.0 times, and the rest are at 2.3
to 8.1.

## Decision

**The aim is that a work takes no more than twice the time it takes built for
arm64 and run on the same machine**, by the clock of whoever waits. It is asked of
the works of the README's table and of the three in `tools/works` (compression,
cryptography, numerical computation), as the CPU r64m says it is by default and as
the others it can be asked to be.

Twice QEMU's speed is the first aim, and it is kept as a floor: no work is to fall
under it. What 0020 says done means for the goal is not changed.

The first principle of 0018 stands as it is: where it and the aim pull apart, the
principle decides what is built.

## Consequences

- The work on speed takes whichever work is farthest from twice native, counts what
  holds it there, and changes one thing; it ends when every work is within the line
  or when what is left is under 1% each.
- A work may not reach it: an instruction of 256 bits is two of the host's on a
  processor whose registers are 128 bits wide. Where that is found, it is said in
  the README with the number reached.
- The README's table keeps both columns (against QEMU, against native).
