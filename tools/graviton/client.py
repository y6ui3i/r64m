# The TLS race's client (R093, as R042's): one side's launch timed to its first
# answer, then 300 requests to warm, 300 on new connections, 1,000 on one kept open.
import http.client, ssl, subprocess, sys, time
side, port, cafile = sys.argv[1], int(sys.argv[2]), sys.argv[3]
run = sys.argv[4:]
ctx = ssl.create_default_context(cafile=cafile)
def get(conn):
    conn.request("GET", "/")
    r = conn.getresponse(); body = r.read()
    if r.status != 200 or body != b"Hello, world":
        raise SystemExit(f"{side}: {r.status} {body!r}")
begun = time.monotonic()
subprocess.run(run, check=True, stdout=subprocess.DEVNULL)
while True:
    try:
        c = http.client.HTTPSConnection("localhost", port, context=ctx, timeout=10)
        c.request("GET", "/"); r = c.getresponse()
        if r.status == 200 and r.read() == b"Hello, world":
            break
    except (OSError, http.client.HTTPException):
        pass
    time.sleep(0.01)
start = time.monotonic() - begun
for _ in range(300):
    get(http.client.HTTPSConnection("localhost", port, context=ctx))
t = time.monotonic()
for _ in range(300):
    c = http.client.HTTPSConnection("localhost", port, context=ctx); get(c); c.close()
new = (time.monotonic() - t) / 300
c = http.client.HTTPSConnection("localhost", port, context=ctx)
t = time.monotonic()
for _ in range(1000):
    get(c)
kept = (time.monotonic() - t) / 1000
print(f"{side} start {start*1000:.0f} ms, new {new*1000:.2f} ms, kept {kept*1000:.3f} ms", flush=True)
