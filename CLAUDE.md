# r64m

The Rust port of g64m (https://github.com/y6ui3i/g64m, a checkout is usually beside this
one at `../g64m`).

Everything kept in this repository is written in English: source comments, documentation,
the experiment ledger, commit messages, branch names, and pull request titles and
descriptions.

Conversation with the owner stays in Japanese.

The real CPU is the oracle for behaviour (expected output taken on an x86 host under KVM
or by ptrace, never from another emulator's own emulation). g64m is the oracle for what
r64m is to do and how fast.

An experiment gets a card in the ledger before it runs (hypothesis, what changed, the
next move for each result, the cut-off) and its result in the same place, whether it
worked or not. The ledger is `docs/experiments/`, fifty cards to a file by number: a new
card goes at the end of the last file, with a line for it in the index,
`docs/experiments.md`.

## `main` changes by pull request, merged by the owner

Work is done on a branch of its own, cut from `main` and named by its kind
(`fix/...`, `perf/...`, `feat/...`, `docs/...`), and reaches `main` by a pull request.
`main` is protected on GitHub (since 2026-11-27, when the repository was made public):
no push straight to it, no forced push, no deletion; a pull request is merged only when
the CI's jobs `tests` and `cases` have passed on it. A pull request is opened when a step is committed
and verified; merging it is the owner's to do or to say. A branch whose pull request is
merged is deleted.

(Until 2026-11-26 `main` held the skeleton alone and waited for a version that works:
[ADR 0002](docs/adr/0002-main-waits-for-a-version-that-works.md). What "works" came to
mean is [ADR 0020](docs/adr/0020-what-done-means.md). Until 2026-11-27 all work was on
one branch, `port`; it was merged by the first pull request and is gone.)
