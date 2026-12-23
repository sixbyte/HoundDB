"""A feed reader written from docs/feed.md alone. Receiver, feed and reader are killed at random while two
clients send and parts are merged; the reader must still end up with exactly the bytes of the store."""
import os, random, signal, socket, struct, subprocess, sys, tempfile, time
import xxhash
B = "target/release/hounddb"; rnd = random.Random(int(sys.argv[1]) if len(sys.argv) > 1 else 1)
d = tempfile.mkdtemp(dir="."); db = f"{d}/db"
MAGIC = 0x31464448; OPEN, READY, DATA, IDLE, STOP = 1, 2, 3, 4, 5; END = 2**64 - 1
def port():
    s = socket.socket(); s.bind(("127.0.0.1", 0)); p = s.getsockname()[1]; s.close(); return p
class Lost(Exception): pass
class Stopped(Exception): pass
class Reader:
    def __init__(self, port, pos, store=b""):
        try: self.s = socket.create_connection(("127.0.0.1", port), 10)
        except OSError as e: raise Lost(e)
        self.s.sendall(struct.pack("<IIQQQ", MAGIC, len(store), OPEN, pos, xxhash.xxh3_64_intdigest(store, seed=OPEN ^ pos)) + store)
        k, self.start, self.store = self.frame(); assert k == READY and len(self.store) == 8
    def exact(self, n):
        b = bytearray()
        while len(b) < n:
            try: x = self.s.recv(min(n - len(b), 1 << 20))
            except OSError as e: raise Lost(e)
            if not x: raise Lost("closed")
            b += x
        return bytes(b)
    def frame(self):
        m, n, k, pos, h = struct.unpack("<IIQQQ", self.exact(32)); b = self.exact(n)
        assert m == MAGIC and xxhash.xxh3_64_intdigest(b, seed=k ^ pos) == h
        if k == STOP: raise Stopped(struct.unpack("<QQ", b[:16]) + (pos, b[16:].decode()))
        return k, pos, b
def cut(src, n, out):
    b = open(src, "rb").read(n); b = b[:b.rfind(b"\n") + 1]; open(out, "wb").write(b); return b
def dump(): return subprocess.run([B, "dump", db], capture_output=True, check=True).stdout
def stopped(*a):
    try:
        r = Reader(*a)
        while True: r.frame()
    except Stopped as e: return e.args[0][0]
cut("data/signin.log", 40_000_000, f"{d}/a.log"); cut("data/proxy.log", 40_000_000, f"{d}/p.log"); small = cut("data/proxy.log", 3_000_000, f"{d}/s.log")
log = open(f"{d}/server.err", "w+"); rp, fp = port(), port()
receiver = lambda: subprocess.Popen([B, "serve", db, f"127.0.0.1:{rp}", "2", "0.5", "1", "3"], stdout=log, stderr=log)
feed = lambda: subprocess.Popen([B, "feed", db, f"127.0.0.1:{fp}"], stdout=log, stderr=log)
rcv = receiver()
while not any(n.startswith("MANIFEST") and not n.endswith("tmp") for n in (os.listdir(db) if os.path.exists(db) else [])): time.sleep(.01)
fd = feed()
snd = [subprocess.Popen([B, "send", f"127.0.0.1:{rp}", str(i), f, "2", "1"], stdout=subprocess.PIPE) for i, f in ((1, f"{d}/a.log"), (2, f"{d}/p.log"))]
got, store, kills = bytearray(), b"", [0, 0, 0]
def follow(until):
    """Read on from the last stored position. `until(kind)` ends the connection."""
    global store
    try:
        r = Reader(fp, len(got), store); assert r.start == len(got); store = r.store
        while True:
            k, pos, b = r.frame(); assert pos == len(got), (pos, len(got))
            if k == DATA: assert b.endswith(b"\n"); got.extend(b)
            if until(k): return
    except Lost: time.sleep(.01)
def searchable():
    """The newest sign-in line that was handed out must be found at once, sealed or not, whatever is being killed or merged."""
    e = got.rfind(b'"}\n', 0); s = got.rfind(b"\n", 0, e) + 1
    if e < 0 or got[s:s + 1] != b"{": return 0
    v = bytes(got[got.rfind(b'"', s, e) + 1:e]).decode()
    o = subprocess.run([B, "find", db, v], capture_output=True, text=True); assert f"{v}: rows=1 " in o.stdout, (v, o.stdout, o.stderr); return 1
found, nxt = 0, time.time()
while any(p.poll() is None for p in snd):
    if time.time() >= nxt:
        k = rnd.randrange(3); kills[k] += 1; nxt = time.time() + rnd.uniform(.005, .12)
        if k == 0: assert rcv.poll() is None; rcv.kill(); rcv.wait(); rcv = receiver()
        # Sometimes the feed stays away long enough for logs to be sealed and parts to be merged.
        if k == 1: assert fd.poll() is None; fd.kill(); fd.wait(); time.sleep(rnd.choice([0, 0, 1])); fd = feed()
    n = rnd.randrange(1, 6); seen = [0]
    def some(k): seen[0] += 1; return seen[0] >= n or time.time() >= nxt
    follow(some); found += searchable()
rcv.kill(); rcv.wait(); rcv = receiver()
def settle(size):
    t = time.time()
    while len(got) < size: assert time.time() - t < 30, (len(got), size); follow(lambda k: k == IDLE)
want = dump(); settle(len(want))
print(f"kills: receiver={kills[0]} feed={kills[1]} reader={kills[2]}, {len(got)} bytes, identical={got == want}, new lines searched={found}"); assert got == want
print(subprocess.run([B, "info", db], capture_output=True, text=True).stdout.split(" clients")[0])
# A reader that starts late, anywhere, sees the same stream.
for _ in range(20):
    p = want.rfind(b"\n", 0, rnd.randrange(len(want))) + 1; r = Reader(fp, p, store); k, at, b = r.frame(); assert k == DATA and at == p and want[p:p + len(b)] == b
assert Reader(fp, END).start == len(want)
assert stopped(fp, 5) == 3 and stopped(fp, len(want) + 1) == 4 and stopped(fp, 0, b"12345678") == 2
# Files added while the receiver is down follow everything that was received, also what is not sealed yet.
subprocess.run([B, "send", f"127.0.0.1:{rp}", "3", f"{d}/s.log"], check=True, capture_output=True); settle(len(want) + len(small) - 1)
rcv.kill(); rcv.wait(); open(f"{d}/open.log", "wb").write(b"no newline at the end")
for f in ("s.log", "open.log", "s.log"): subprocess.run([B, "ingest", f"{d}/{f}", db], check=True, capture_output=True)
want += small + small + b"no newline at the end\n" + small; settle(len(want)); assert got == want == dump()
# Lines are handed out soon after they were acknowledged.
rcv = receiver(); time.sleep(.3); r = Reader(fp, len(got), store); assert r.frame()[0] == IDLE; L = []
s = socket.create_connection(("127.0.0.1", rp)); line = small[:small.find(b"\n") + 1]
for q in range(1, 41):
    s.sendall(struct.pack("<IIQQQ", 0x31465352, len(line), 9, q, xxhash.xxh3_64_intdigest(line, seed=9 ^ q)) + line); s.recv(9, socket.MSG_WAITALL); t = time.time()
    while r.frame()[0] != DATA: pass
    L.append((time.time() - t) * 1e3)
L.sort(); print(f"acknowledged to handed out, single lines: median={L[20]:.0f}ms max={L[-1]:.0f}ms")
for p in (rcv, fd): p.kill(); p.wait()
print("feed: OK"); subprocess.run(["rm", "-rf", d])
