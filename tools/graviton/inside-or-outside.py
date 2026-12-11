"""One work (Python summing three million squares, the hash's seed fixed) under r64m as
several CPUs in turn, each run's wall clock split by r64m's own clock (R251): the
seconds in generated code, the seconds making blocks, and the rest.

    sudo python3 inside-or-outside.py ROUNDS BIN[:NAME=VALUE] ...

BIN is a path inside ~/pyroot (as in-turn.py's). For each side and each part: the
least, the first quarter, the median, the third quarter and the most.
"""
import re
import statistics
import subprocess
import sys
import time

ROOT = "/home/ubuntu/pyroot"
runs, sides = int(sys.argv[1]), sys.argv[2:]
parts = ("wall", "generated", "making", "rest")
times = {(i, p): [] for i in range(len(sides)) for p in parts}
for _ in range(runs):
    for i, s in enumerate(sides):
        binary, _, setting = s.partition(":")
        env = {"PATH": "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin", "R64M_CACHE": "off", "PYTHONHASHSEED": "0"}
        if setting:
            env.update([setting.split("=")])
        t = time.perf_counter()
        r = subprocess.run(["chroot", ROOT, binary, "--jit-stats", "/usr/local/bin/python3", "-c", "sum(i * i for i in range(3_000_000))"], env=env, check=True, stderr=subprocess.PIPE, text=True)
        wall = time.perf_counter() - t
        m = re.search(r"([0-9.]+) s making blocks, ([0-9.]+) s in generated code", r.stderr)
        making, generated = float(m.group(1)), float(m.group(2))
        for p, v in zip(parts, (wall, generated, making, wall - generated - making)):
            times[i, p].append(v)
for p in parts:
    for i, s in enumerate(sides):
        v = sorted(times[i, p])
        print(f"{p:10} {s:28} {v[0]:.4f} {v[len(v)//4]:.4f} {statistics.median(v):.4f} {v[3*len(v)//4]:.4f} {v[-1]:.4f}", flush=True)
