"""Round-trip and search checks on damaged and hostile input."""
import random, subprocess, sys, os, tempfile
B = "target/release/hounddb"; rnd = random.Random(7)
d = tempfile.mkdtemp()
def src(p, n): 
    with open(p, "rb") as f: return [next(f).rstrip(b"\n") for _ in range(n)]
S, P = src("data/signin.log", 20000), src("data/proxy.log", 20000)
def mutate(l):
    b = bytearray(l)
    for _ in range(rnd.randint(1, 4)):
        i = rnd.randrange(len(b)); k = rnd.random()
        if k < .4: b[i] = rnd.choice([c for c in range(256) if c != 10])
        elif k < .7: del b[i:i + rnd.randint(1, 30)]
        else: b[i:i] = rnd.choice([b'"', b'\\', b'\x01', b'":', b'\xff\xfe', b'00', b'{'])
        if not b: b = bytearray(b"x")
    return bytes(b)
cases = {
 "mutated": [mutate(l) if rnd.random() < .5 else l for l in S + P],
 "random_bytes": [bytes(rnd.choice([c for c in range(256) if c != 10]) for _ in range(rnd.randint(0, 200))) for _ in range(20000)],
 "new_format_every_line": [b" ".join([b"k=" + str(rnd.randrange(9)).encode() if rnd.random() < .5 else b"[v]" for _ in range(24)]) for _ in range(60000)],
 "duplicate_timestamps": [b"%s id=%d ts=%d" % (S[i // 50][9:33], i, 1764547200000 + i) for i in range(20000)],
 "edge_ints": [b"a=%s b=%s ip=%s" % (rnd.choice([b"0", b"00", b"007", b"999999999999999999", b"18446744073709551616", b"-1"]), str(rnd.randrange(10**18)).encode(), rnd.choice([b"1.2.3.4", b"01.2.3.4", b"256.1.1.1"])) for _ in range(20000)],
 "odd_quotes": [rnd.choice([b'{"a":"x%d","b":%d}', b'{"a":"x%d,"b":%d}', b'"%d x" "%d', b'k="%d\\" z=%d', b'{"a":"%d":%d}']) % (rnd.randrange(50), rnd.randrange(50)) for _ in range(20000)],
 "long_line": [b"a=" + b"x" * 40_000_000, b"b=1"],
 "tabs": [rnd.choice([b"%d\ta b\t\t\"x\t%d.%03d\tz", b"%d\t\t\t%d\t.%d", b"\"a\tb\tc\td\te\" %d %d %d", b"%d.5\tq\t%d\t%d\t"]) % (rnd.randrange(99), rnd.randrange(99), rnd.randrange(999)) for _ in range(20000)],
 "tiny": [b""], }
for n, L in cases.items():
    p = f"{d}/{n}.log"; open(p, "wb").write(b"\n".join(L) + (b"" if n in ("odd_quotes", "edge_ints") else b"\n"))
    for mb in ("1", "16"):
        subprocess.run(["rm", "-rf", f"{d}/{n}"])
        o = subprocess.run([B, "ingest", p, f"{d}/{n}", mb], capture_output=True, text=True)
        v = subprocess.run([B, "verify", p, f"{d}/{n}"], capture_output=True, text=True)
        ok = o.returncode == 0 and "OK" in v.stdout
        print(n, mb, "OK" if ok else "FAIL " + o.stderr[-300:] + v.stderr[-300:], o.stdout.split("\n")[0])
        if not ok: sys.exit(1)

# Key counts must agree with a plain scan of the damaged log, raw fallback rows included.
import re
L = cases["odd_quotes"]
for v in (b"x7", b"x49", b"none"):
    want = sum(l.startswith(b'{"a":"' + v + b'",') for l in L)
    got = int(re.search(r": (\d+) ", subprocess.run([B, "count", f"{d}/odd_quotes", "a", v.decode()], capture_output=True, text=True).stdout).group(1))
    print("count", v.decode(), got, want); assert got == want
