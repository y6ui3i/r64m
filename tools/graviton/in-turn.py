"""One work (Python summing three million squares) under several r64m in turn, every
one once in each round (R205): the least, the first quarter, the median, the third
quarter and the most of each one's times.

    sudo [PRE="setarch aarch64 -R"] python3 in-turn.py ROUNDS BIN[:NAME=VALUE] ...

BIN is a path inside ~/pyroot (as beside-box64.py's); NAME=VALUE is put in its
environment. A run varies by 4 to 7% whatever is measured, so two medians of 14
rounds are told apart only from about 1.5%.
"""
import os
import statistics
import subprocess
import sys
import time

ROOT = "/home/ubuntu/pyroot"
PRE = os.environ.get("PRE", "").split()
runs, sides = int(sys.argv[1]), sys.argv[2:]
times = {i: [] for i in range(len(sides))}
for _ in range(runs):
    for i, s in enumerate(sides):
        binary, _, setting = s.partition(":")
        env = {"PATH": "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin", "R64M_CACHE": "off"}
        if setting:
            env.update([setting.split("=")])
        t = time.perf_counter()
        subprocess.run(PRE + ["chroot", ROOT, binary, "/usr/local/bin/python3", "-c", "sum(i * i for i in range(3_000_000))"], env=env, check=True)
        times[i].append(time.perf_counter() - t)
for i, s in enumerate(sides):
    v = sorted(times[i])
    print(f"{s:28} {v[0]:.4f} {v[len(v)//4]:.4f} {statistics.median(v):.4f} {v[3*len(v)//4]:.4f} {v[-1]:.4f}", flush=True)
