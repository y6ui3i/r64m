# The measure

`cargo xtask bench` runs a few pieces of real work under r64m, a number of times each,
and says the least, the median and the most of their times. With `--against FILE` it
runs another r64m (an arm64 Linux build of it) in turn with this tree's, round by
round, so that the two meet the same load; then it says the ratio of their medians.

```sh
cargo xtask bench                                  # every work, this tree's r64m
cargo xtask bench --against old/r64m compile build # two works, this tree's against another
cargo xtask bench --rounds 3 start                 # fewer or more rounds than the work's own
cargo xtask bench --cache --against old/r64m       # with a cache of translations, warm
cargo xtask bench --against qemu,native            # beside QEMU's user mode and the host's own code
```

`--against` takes a list. Besides another r64m's file there is this r64m as its older
CPU, and two sides that are not an r64m but the work run as it is (R093):

- `v1` (R121): this tree's r64m as the CPU it said it was until R120 (`R64M_CPU=v1`),
  in turn with it as the Ivy Bridge.
- `qemu`: in the same x86-64 container, in turn with r64m. The kernel gives an x86-64
  program to whatever is registered for it (`binfmt_misc`), so this is QEMU's user
  mode where QEMU is that (for one of a known version:
  `docker run --privileged --rm tonistiigi/binfmt:qemu-v9.2.2 --install amd64`), and
  Rosetta in a Mac's Docker VM that uses it. r64m itself must not be the one
  registered (`cargo xtask uninstall`): r64m's side names it and needs no entry.
  On an Ubuntu host, stop the timers of unattended upgrades for a long run
  (`sudo systemctl stop apt-daily.timer apt-daily-upgrade.timer unattended-upgrades`):
  an upgrade that restarts `systemd-binfmt` clears QEMU's entry, and every run after
  it fails (R198). box64 does not go in QEMU's place this way: a static box64 ran
  nothing in the image, and box64 asks `lscpu` at start, which in the container is an
  x86-64 program given back to box64, without end (`BOX64_SYSINFO_CACHED=1` stops
  that). [tools/graviton/box64-time.py](../tools/graviton/box64-time.py) times it on
  the host instead.
- `native`: the same work in the image's arm64 build (`r64m-bench:arm64`, made from
  the same Dockerfile; Python's by its arm64 digest), in a container of its own.

A line for each side, and each side's median over r64m's (`qemu / a`, `native / a`).

Before anything is timed, every r64m runs the work once, untimed and with no cache
(said as `first`): in a fresh container the first process pays for reading r64m and
the image's files into the host's memory, and that would fall on the side named first
(R087, R088).

Without `--cache`, each run is a process tree of its own, and its cache, in memory
shared through the tree (ADR 0021, R183), begins empty with it: the work as a user
meets it.

With `--cache` the container is given `R64M_CACHE` (ADR 0021, R084): each r64m then
runs the work `--cold N` times (1 if not given), each from an empty directory of its
own, said as a `cold` row with its least, median and most; the rounds are warm, on the
last of those directories. An r64m from before R084 ignores the variable, so
`--against` it compares cold and warm with no cache at all.

```sh
cargo xtask bench --cache --cold 5 --against ./r64m start   # A/A: the same r64m twice
```

| work | what is timed | image | rounds |
|---|---|---|---|
| `compile` | GCC 14.2's `cc1 -O2` on one of NetHack's files, preprocessed | `r64m-bench:amd64` | 8 |
| `hello` | a file of one line compiled and linked by `gcc -O2`: several short processes | `r64m-bench:amd64` | 10 |
| `build` | NetHack 3.6.7 built by `make all` with one job | `r64m-bench:amd64` | 3 |
| `start` | `python3 -c pass` | Python 3.13 by its digest | 10 |
| `sha256` | SHA-256 of 64 MB by Python's `hashlib` (OpenSSL's, chosen by CPUID) | Python 3.13 by its digest | 3 |
| `aes` | AES-256 in counter mode over 64 MB by `openssl enc` (AES-NI where CPUID says it) | Python 3.13 by its digest | 5 |

How it is timed. Each work runs in its x86-64 image, started by `docker run`; inside
the container a program of the host's (xtask itself, built for arm64 Linux) starts
r64m for the work and reads the clock around it. Docker's starting a container, and
any shell of the guest's around the work, are not in the time.

On a host with Docker and no Rust (R082): xtask built for arm64 Linux is copied there
with r64m, `tools/images/bench/Dockerfile` and the NetHack source, and run as
`R64M_ROOT=DIR ./xtask bench --this ./r64m [--against ./other]`; `DIR` holds `tools/`
and `target/bench/`. The host must run x86-64 programs for Docker to build the image
(r64m registered with `binfmt_misc`).

What it needs:

- Docker, and the targets `aarch64-unknown-linux-musl` for Rust.
- NetHack 3.6.7's source (`nethack-367-src.tgz`, sha256
  `98cf67df6debf9668a61745aa84c09bcab362e5d33f5b944ec5155d44d2aacb2`, from
  nethack.org) at `target/bench/nethack-367-src.tgz` or where `R64M_NETHACK_SRC`
  says. xtask does not fetch it. The image is made from `tools/images/bench` the first
  time (it builds NetHack once to have one file preprocessed: some minutes).

What it says. A line for each work and each r64m: how many runs, the least, the median
and the most in seconds, the spread ((most − least) / median), and the kernel's load
before and after as the container sees it. Each run is also added to
`target/bench/history.csv` (when, the commit, the host, the work, which r64m, the
numbers).

Reading it. A difference smaller than the spread is not a difference. On the Mac the
load the container sees is the Docker VM's, not the Mac's: other work on the Mac (R080:
its antivirus at more than one core) shows only as a wide spread. The host for numbers
that decide is one that runs nothing else (the Graviton host of R081 onwards).
