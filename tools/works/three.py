"""Three works that libraries do with code they pick by CPUID (R254): compression,
cryptography and numbers. Each prints a line for every thing it made: its name, a
digest of its bytes, and for numbers a rounded sum.

    python3 three.py make DIR                  # the data and the keys, once, by the host
    python3 three.py compress|crypto|numbers DIR

Compression's and cryptography's lines are the same on any processor. Numbers' digests
are the same wherever the same code is picked (r64m's translator and its interpreter);
their sums are the same to nine digits anywhere (six in single precision).
"""
import hashlib
import os
import subprocess
import sys
import time

work, d = sys.argv[1], sys.argv[2]
last = time.perf_counter()
made = None


def sha(b):
    return hashlib.sha256(b).hexdigest()[:16]


def out(name, b, more=""):
    print(f"{name:24} {sha(b)} {more}".rstrip(), flush=True)
    # With THREE_TIMES: how long since the line before, to the errors' stream (a
    # cipher's undoing, which is checked after its line, is in the next line's).
    # For numbers a second figure: how much of it was before the sum and the digest
    # were taken (the digest of eight megabytes is as long as many a line's work).
    global last, made
    if os.environ.get("THREE_TIMES"):
        now = time.perf_counter()
        before = f" {made - last:7.3f}" if made is not None else ""
        print(f"time {name:24} {now - last:7.3f}{before}", file=sys.stderr, flush=True)
        last, made = now, None


def ssl(*args, data=None):
    return subprocess.run(["openssl", *args], input=data, capture_output=True, check=True).stdout


if work == "make":
    # Text that repeats with changes, and bytes that do not repeat: what a
    # compressor finds something in and what it does not.
    words = [hashlib.sha256(bytes([i])).hexdigest()[: 3 + i % 9].encode() for i in range(256)]
    seed, text = 1, bytearray()
    while len(text) < 12 << 20:
        seed = seed * 6364136223846793005 + 1442695040888963407 & (1 << 64) - 1
        text += words[seed >> 56] + (b" " if seed >> 40 & 7 else b"\n")
    noise = hashlib.shake_256(b"r64m").digest(4 << 20)
    open(d + "/data16", "wb").write(bytes(text[: 12 << 20]) + noise)
    open(d + "/data32", "wb").write(hashlib.shake_256(b"r64m 32").digest(8 << 20) * 4)
    ssl("genpkey", "-algorithm", "RSA", "-pkeyopt", "rsa_keygen_bits:2048", "-out", d + "/rsa.pem")
    ssl("genpkey", "-algorithm", "EC", "-pkeyopt", "ec_paramgen_curve:P-256", "-out", d + "/ec.pem")
    ssl("genpkey", "-algorithm", "ED25519", "-out", d + "/ed.pem")

elif work == "compress":
    import bz2
    import lzma
    import zlib

    data = open(d + "/data16", "rb").read()
    for name, there, back in (
        ("zlib 1", lambda b: zlib.compress(b, 1), zlib.decompress),
        ("zlib 6", lambda b: zlib.compress(b, 6), zlib.decompress),
        ("zlib 9", lambda b: zlib.compress(b, 9), zlib.decompress),
        ("bz2 9", lambda b: bz2.compress(b, 9), bz2.decompress),
        ("lzma 1", lambda b: lzma.compress(b, preset=1), lzma.decompress),
        ("lzma 6", lambda b: lzma.compress(b, preset=6), lzma.decompress),
    ):
        packed = there(data)
        out(name, packed, str(len(packed)))
        assert back(packed) == data, name
    out("crc32", zlib.crc32(data).to_bytes(4, "big"))
    out("adler32", zlib.adler32(data).to_bytes(4, "big"))

elif work == "crypto":
    data = open(d + "/data32", "rb").read()
    for name in ("md5", "sha1", "sha256", "sha512", "sha3_256", "blake2b", "blake2s"):
        out(name, hashlib.new(name, data).digest())
    out("pbkdf2", hashlib.pbkdf2_hmac("sha256", b"password", b"salt", 200_000))
    out("scrypt", hashlib.scrypt(b"password", salt=b"salt", n=1 << 14, r=8, p=1))
    key, iv = "00112233445566778899aabbccddeeff" * 2, "0f0e0d0c0b0a09080706050403020100"
    for cipher in ("aes-256-ctr", "aes-256-cbc", "aes-128-ecb", "chacha20", "camellia-256-ctr", "aria-256-ctr"):
        args = ["-K", key if "128" not in cipher else key[:32]] + ([] if "ecb" in cipher else ["-iv", iv])
        made = ssl("enc", "-" + cipher, *args, "-in", d + "/data32")
        out(cipher, made)
        assert ssl("enc", "-d", "-" + cipher, *args, data=made) == data, cipher
    small = data[: 1 << 20]
    # RSA's signature with this padding is the same bytes every time; the others' are not.
    out("rsa sign", ssl("dgst", "-sha256", "-sign", d + "/rsa.pem", data=small))
    for name in ("rsa", "ec"):
        open("/tmp/sig", "wb").write(ssl("dgst", "-sha256", "-sign", f"{d}/{name}.pem", data=small))
        ssl("pkey", "-in", f"{d}/{name}.pem", "-pubout", "-out", "/tmp/pub")
        out(name + " verify", ssl("dgst", "-sha256", "-verify", "/tmp/pub", "-signature", "/tmp/sig", data=small))
    open("/tmp/msg", "wb").write(small[:4096])
    open("/tmp/sig", "wb").write(ssl("pkeyutl", "-sign", "-inkey", d + "/ed.pem", "-rawin", "-in", "/tmp/msg"))
    out("ed25519 sign", open("/tmp/sig", "rb").read())
    out("x25519", ssl("pkey", "-in", d + "/ed.pem", "-pubout", "-outform", "DER"))
    out("rsa public", ssl("pkey", "-in", d + "/rsa.pem", "-pubout", "-outform", "DER"))
    out("ec public", ssl("pkey", "-in", d + "/ec.pem", "-pubout", "-outform", "DER"))

elif work == "numbers":
    import numpy as np

    rng = np.random.default_rng(1)

    def num(name, a):
        global made
        made = time.perf_counter()
        a = np.ascontiguousarray(a)
        total = float(np.abs(a).astype(np.float64).sum()) if a.dtype.kind in "fc" else int(a.sum())
        digits = 6 if a.dtype in (np.float32, np.complex64) else 9
        out(name, a.tobytes(), f"{total:.{digits}g}" if isinstance(total, float) else str(total))

    n = 400
    a, b = rng.random((n, n)), rng.random((n, n))
    num("matmul f64", a @ b)
    num("matmul f32", a.astype(np.float32) @ b.astype(np.float32))
    num("matmul c128", (a + 1j * b) @ (b - 1j * a))
    well = a + n * np.eye(n)
    num("solve", np.linalg.solve(well, b))
    num("inv", np.linalg.inv(well))
    num("slogdet", np.array(np.linalg.slogdet(well)))
    num("eigvalsh", np.linalg.eigvalsh(a + a.T))
    num("svd", np.linalg.svd(a[:200, :150], compute_uv=False))
    num("qr", np.abs(np.linalg.qr(a[:200, :200])[1]))
    num("cholesky", np.linalg.cholesky(a @ a.T + n * np.eye(n)))
    x = rng.random(1 << 18)
    num("fft", np.fft.fft(x))
    num("rfft", np.fft.rfft(x))
    num("ifft back", np.fft.ifft(np.fft.fft(x)).real)
    num("fft2", np.fft.fft2(a))
    v = rng.random(1_000_000)
    w = v.astype(np.float32)
    for f in ("exp", "log", "sin", "cos", "tan", "sqrt", "tanh", "arctan", "log1p", "expm1", "cbrt", "floor", "rint"):
        num(f + " f64", getattr(np, f)(v))
        num(f + " f32", getattr(np, f)(w))
    num("power", np.power(v, 1.7))
    num("hypot", np.hypot(v, v[::-1]))
    num("divide", v / (v[::-1] + 0.5))
    num("fma-like", v * v[::-1] + v)
    num("sort f64", np.sort(v))
    num("sort f32", np.sort(w))
    i = rng.integers(0, 1 << 40, 1_000_000)
    num("argsort", np.argsort(i, kind="stable"))
    num("sort i64", np.sort(i))
    num("unique", np.unique(i >> 24))
    num("bincount", np.bincount(i & 1023))
    num("cumsum", np.cumsum(i))
    num("bits", (i ^ (i >> 7)) & (i << 3) | (i >> 11))
    num("popcount", np.bitwise_count(i))
    num("i32 mul", i.astype(np.int32) * np.int32(40503) + (i >> 9).astype(np.int32))
    num("u8 add", (i.astype(np.uint8) + np.uint8(77)) * np.uint8(3))
    num("i16 minmax", np.maximum(i.astype(np.int16), 0) - np.minimum(i.astype(np.int16)[::-1], 0))
    num("where", np.where(v > 0.5, v, -w))
    num("searchsorted", np.searchsorted(np.sort(v), w))
    num("dot", np.array(v @ v[::-1]))
    num("einsum", np.einsum("ij,jk,kl->il", a[:120, :120], b[:120, :120], a[:120, :120]))
    num("sum mean std", np.array([v.sum(), v.mean(), v.std(), w.sum(dtype=np.float32), w.var()]))
    num("convolve", np.convolve(v[:20000], v[:300]))
    num("clip round", np.round(np.clip(v * 100 - 50, -20, 20), 2))
    num("isnan cmp", ((v < w) | np.isnan(np.log(v - 0.5))).astype(np.uint8))
    num("f32 to i32", (w * 1e6).astype(np.int32))
    num("i64 to f32", i.astype(np.float32))
    num("packbits", np.packbits(v > 0.3))
    num("median", np.array([np.median(v), np.percentile(w, 37.5)]))
    num("matrix_power", np.linalg.matrix_power(a[:64, :64] / 32, 9))
