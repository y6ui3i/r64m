"""R202: r64m beside box64, each on the same x86-64 image unpacked into a directory.

    sudo python3 beside-box64.py [WORK ...]

Both run by `chroot` into the image's root (made in the child: no process more), so
each finds the image's programs and libraries where the image has them. In each root
(~/pyroot: the bench's Python image; ~/gccroot: gcc:14-bookworm, with the bench's
apply.i in /tmp): /r64m, /box64 with the host's arm64 libraries it is linked to and
wraps (/usr/lib/aarch64-linux-gnu), and /proc and /dev mounted. No cache of
translations on either side. box64 runs the image's libcrypto, libssl, libz and
libzstd as x86-64 code (the host's lack symbols the image's programs need); libc and
the rest it wraps are the host's, its own way. A round is one run by each side, in
turn; the first round is not counted.
"""
import os, statistics, subprocess, sys, time

HOME = "/home/ubuntu"
PATH = "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin"
SIDES = {
    # R64M=/r64m,/other: more than one r64m, each a side (the first is what the others
    # and box64 are set beside).
    **{path[1:]: ([path, "--quiet"], {"R64M_CACHE": "off"}) for path in os.environ.get("R64M", "/r64m").split(",")},
    "box64": (["/box64"], {"BOX64_LOG": "0", "BOX64_NOBANNER": "1", "BOX64_DYNACACHE": "0", "BOX64_SYSINFO_CACHED": "1",
                           "BOX64_SYSINFO_NCPU": "2", "BOX64_SYSINFO_CPUNAME": "Graviton3",
                           "BOX64_EMULATED_LIBS": "libcrypto.so.3:libssl.so.3:libzstd.so.1:libz.so.1"}),
}
PY = "/usr/local/bin/python3"
JSON = ("import json, re; d = [{'a': i, 'b': str(i) * 3, 'c': [i, i + 1]} for i in range(20000)]; s = json.dumps(d); "
        "[json.loads(s) for _ in range(5)]; len(re.findall(r'\"b\": \"(\\d+)\"', s * 5))")
CC1 = "/usr/local/libexec/gcc/x86_64-linux-gnu/14.3.0/cc1"
WORKS = {
    "start": ("pyroot", 10, [PY, "-c", "pass"]),
    "sha256": ("pyroot", 3, [PY, "-c", "import hashlib; hashlib.sha256(b'x' * (64 << 20)).hexdigest()"]),
    "aes": ("pyroot", 5, ["/bin/sh", "-c", "head -c 67108864 /dev/zero | openssl enc -aes-256-ctr -K " + "0" * 64 + " -iv " + "0" * 32 + " > /dev/null"]),
    "pyloop": ("pyroot", 5, [PY, "-c", "sum(i * i for i in range(3_000_000))"]),
    "pyjson": ("pyroot", 5, [PY, "-c", JSON]),
    "compile": ("gccroot", 5, [CC1, "-quiet", "-O2", "-std=gnu17", "-w", "/tmp/apply.i", "-o", "/tmp/out.s"]),
    "hello": ("gccroot", 10, ["/bin/sh", "-c", "cd /tmp && printf 'int main(void) { return 0; }\\n' > h.c && gcc -O2 h.c -o h"]),
}


def run(side, root, command):
    front, env = SIDES[side]
    def inside():
        os.chroot(f"{HOME}/{root}")
        os.chdir("/")
    begun = time.perf_counter()
    done = subprocess.run(front + command, env=dict(env, PATH=PATH, HOME="/root"), preexec_fn=inside, stdout=subprocess.DEVNULL, stderr=subprocess.PIPE)
    took = time.perf_counter() - begun
    if done.returncode != 0:
        sys.exit(f"{side}: {command[0]}: {done.returncode}\n{done.stderr.decode(errors='replace')[-2000:]}")
    return took


for name in sys.argv[1:] or WORKS:
    root, rounds, command = WORKS[name]
    times = {side: [] for side in SIDES}
    for i in range(rounds + 1):
        for side in SIDES:
            took = run(side, root, command)
            if i:
                times[side].append(took)
    mid = {side: statistics.median(ts) for side, ts in times.items()}
    for side, ts in times.items():
        print(f"{name:<8} {side:<8} {len(ts):>3} {min(ts):>9.4f} {mid[side]:>9.4f} {max(ts):>9.4f}", flush=True)
    first = next(iter(SIDES))
    print(f"{name:<8} " + "  ".join(f"{side} / {first} {mid[side] / mid[first]:.3f}" for side in SIDES if side != first) + f"   load {open('/proc/loadavg').read().split()[0]}", flush=True)
