"""R198: box64 beside r64m on the works it can run (start, sha256, aes).

box64 v0.4.4 built on the host as it is usually built (dynamic, ARM_DYNAREC=ON); a
static build ran nothing in the x86-64 image, not even /bin/true (SIGSEGV). It runs
on the host, over the x86-64 Python image unpacked into ~/pyroot:

    docker export $(docker create --platform linux/amd64 PYTHON) | tar -C ~/pyroot -xf -
    CACHE=0 python3 box64-time.py emulated        # (CACHE=1: box64's DynaCache)

`emulated`: the image's libcrypto (and the libraries it needs) run as x86-64 code, as
r64m runs them; `wrapped`, box64's default, puts the host's libcrypto in its place,
which lacks symbols the image's openssl and _hashlib need. libc is the host's in both,
box64's way. Each run is timed without subprocess's timeout, whose wait polls by
sleeps of up to 50 ms (the first round's times came in steps of 0.05 s).
"""
import os, subprocess, sys, time, statistics
R = os.path.expanduser("~/pyroot")
B = os.path.expanduser("~/box64-src/build/box64")
env = dict(os.environ, BOX64_LOG="0", BOX64_NOBANNER="1", BOX64_DYNACACHE=os.environ.get("CACHE", "0"),
    BOX64_LD_LIBRARY_PATH=f"{R}/usr/local/lib:{R}/lib/x86_64-linux-gnu:{R}/usr/lib/x86_64-linux-gnu",
    BOX64_PATH=f"{R}/usr/local/bin:{R}/usr/bin:{R}/bin", PYTHONHOME=f"{R}/usr/local")
if sys.argv[1] == "emulated":
    env["BOX64_EMULATED_LIBS"] = "libcrypto.so.3:libssl.so.3:libzstd.so.1:libz.so.1"
py = [B, f"{R}/usr/local/bin/python3"]
Z = "0"
# As xtask's WORKS, with head as well as openssl run by box64.
works = {
  "start": (10, py + ["-c", "pass"]),
  "sha256": (3, py + ["-c", "import hashlib; hashlib.sha256(b\"x\" * (64 << 20)).hexdigest()"]),
  "aes": (5, ["sh", "-c", f"{B} {R}/usr/bin/head -c 67108864 /dev/zero | {B} {R}/usr/bin/openssl enc -aes-256-ctr -K {Z*64} -iv {Z*32} > /dev/null"]),
}
for name, (n, cmd) in [(k, v) for k, v in works.items() if k in os.environ.get("ONLY", k)]:
    subprocess.run(cmd, env=env, check=True, timeout=300)  # first, not counted
    ts = []
    for _ in range(n):
        t = time.perf_counter(); subprocess.run(cmd, env=env, check=True); ts.append(time.perf_counter() - t)
    print(sys.argv[1], name, n, f"least {min(ts):.4f} median {statistics.median(ts):.4f} most {max(ts):.4f}", "load", open("/proc/loadavg").read().split()[0], flush=True)
