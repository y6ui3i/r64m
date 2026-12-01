# 0023: Tests in C and in Python have files of their own; r64m itself stays Rust

**Status**: accepted (2026-12-01, the owner: 「Bにしようか。Rustオンリーだと厳しいしな。
他にもテストスイートをPythonで書いたら置いてもいいよ。ただし何でも乱雑に置くのは
やめようか」)

## Context

0012 said that nothing is added to r64m in another language, and of tests that what
a compiler under test is given "stays a few lines of C inside a shell command: no
`.c` file" (R038). The fifty cases of threads and `fork` are so: one line each, a
`printf` of the program's lines into a file, the compiler, the program.

That holds a program of twenty lines. The tests wanted next do not fit it: several
processes and a mutex in memory they share, semaphores, what threads see of each
other's stores, and after them robust mutexes, `fork`'s corners and the edges of
memory. Written on one line they cannot be read, and a difference in one is hard
to see.

## Decision

1. **A test that is a program for a guest may be a file in its own language**, in
   one of two places:
   - `tests/c/NAME.c`: a C program that a case gives to the compiler of the image
     it runs in.
   - `tests/py/NAME.py`: a Python program that a case gives to the image's Python.
2. **Each file is one test**, named for what it holds, and begins with a comment
   that says what that is.
3. **Each has an answer from the real machine**: what an x86-64 Linux printed for
   it and how it ended, kept with the cases that run it (`tests/container/*.txt`).
   A file with no answer, or one no case runs, is not kept.
4. **Nothing else comes with this.** r64m itself, its tools (`xtask`) and the
   crate `guest` are Rust alone, as 0012 has it: no script beside the build, no
   helper in another language, nothing kept that was written to try something
   out. Those are made where they are used and not put in the repository.
5. **What there is stays as it is.** The cases written on one line are short and
   are read where they stand; a new one that is short may still be written so.

This replaces the one sentence of 0012 about `.c` files, and nothing else of it.

## Consequences

- The test harness holds each such file's text (it is built for the container and
  runs there, where the repository is not), writes it where the case runs, and
  the case's command compiles or runs it. A file is in the harness's list or it is
  not run: the list is the record of what is kept.
- A reader can see what a test does, and a change to one is a change of lines.
- The C compiler and the Python are the image's, run by r64m like any program of
  the image: the test holds them too, as the one-line cases do.
- There are two more languages in the repository to keep in order. The rule that
  keeps it small is point 3: no answer from the real machine, no file.
