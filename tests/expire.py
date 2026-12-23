"""Old parts are removed while a client sends, a reader follows, parts are merged and the server is killed at random.
What is left must be the end of the original log, at unchanged positions. Then the disk fills up and is freed again."""
import json, os, random, re, signal, socket, struct, subprocess, sys, tempfile, time
import xxhash
B = "target/release/hounddb"; rnd = random.Random(int(sys.argv[1]) if len(sys.argv) > 1 else 1)
MAGIC = 0x31464448; OPEN, READY, DATA, IDLE, STOP = 1, 2, 3, 4, 5; EXPIRED = 7
def port():
    s = socket.socket(); s.bind(("127.0.0.1", 0)); p = s.getsockname()[1]; s.close(); return p
def exact(s, n):
    b = bytearray()
    while len(b) < n:
        x = s.recv(n - len(b))
        if not x: raise EOFError
        b += x
    return bytes(b)
def read(p, pos, end):
    """Everything from `pos` until the reader has reached `end` or is stopped: (bytes, None or (code, next))."""
    s = socket.create_connection(("127.0.0.1", p), 30); got = bytearray()
    s.sendall(struct.pack("<IIQQQ", MAGIC, 0, OPEN, pos, xxhash.xxh3_64_intdigest(b"", seed=OPEN ^ pos)))
    while True:
        m, n, k, at, h = struct.unpack("<IIQQQ", exact(s, 32)); b = exact(s, n)
        if k == STOP: return bytes(got), struct.unpack("<QQ", b[:16])
        if k == DATA: assert at == pos + len(got); got += b
        if k == IDLE and pos + len(got) >= end: return bytes(got), None
def run(*a, code=0):
    p = subprocess.run([B, *map(str, a)], capture_output=True, text=True); assert p.returncode == code, (a, p.returncode, p.stderr); return p
def info(): return {k: int(v) for k, v in re.findall(r"(\w+)=(\d+)", run("info", db).stdout)}
def dump(): return subprocess.run([B, "dump", db], capture_output=True, check=True).stdout
def wait(f, what, s=30):
    t = time.time()
    while not f():
        assert time.time() - t < s, f"timeout: {what}"
        time.sleep(.02)

d = tempfile.mkdtemp(dir="."); db = f"{d}/db"; guard = f"{d}/status.json"; log = open(f"{d}/err", "w+")
A = open("data/signin.log", "rb").read(80_000_000); A = A[:A.rfind(b"\n") + 1]; open(f"{d}/a.log", "wb").write(A)
rp, fp = port(), port()
def serve(*more): return subprocess.Popen([B, "serve", db, f"127.0.0.1:{rp}", "2", "0.5", "1", "3", *map(str, more)], stdout=log, stderr=log)
LIMIT = ("--max-gb", 0.0015, "--guard", guard)

# --- 1. removal while everything else goes on. No guard file yet: nothing may go.
srv = serve(*LIMIT)
snd = subprocess.Popen([B, "send", f"127.0.0.1:{rp}", "1", f"{d}/a.log", "64", "2"], stdout=subprocess.PIPE)
time.sleep(.7); assert info()["start"] == 0
keep = kills = 0; starts = set()
while snd.poll() is None or kills < 12:
    keep = min(keep + rnd.randrange(12_000_000), 70_000_000)
    json.dump({"position": keep + 5, "keep_from": keep, "rules": {"a": 1}}, open(guard + ".tmp", "w")); os.rename(guard + ".tmp", guard)
    time.sleep(rnd.uniform(.05, .35)); assert srv.poll() is None, "server exited by itself"
    n = info(); starts.add(n["start"]); assert n["start"] <= keep, (n, keep)
    srv.send_signal(signal.SIGKILL); srv.wait(); kills += 1
    got = dump(); s = info()["start"]; assert A[s:s + len(got)] == got, "content or positions changed"
    srv = serve(*LIMIT)
keep = 70_000_000; json.dump({"keep_from": keep}, open(guard + ".tmp", "w")); os.rename(guard + ".tmp", guard)
wait(lambda: info()["stored"] < 2_500_000 and info()["next_wal"] > 0, "the limit is reached")
time.sleep(1.5); srv.kill(); srv.wait()
start = info()["start"]; assert 0 < start <= keep and len(starts) > 3 and (start == 0 or A[start - 1:start] == b"\n")
assert dump() == A[start:]
left = [x for x in os.listdir(db) if x.startswith(("part-", "merge-"))]; assert len(left) == info()["parts"], left

# --- 2. every kind of reader knows about the new start
fd = subprocess.Popen([B, "feed", db, f"127.0.0.1:{fp}"], stdout=log, stderr=log)
def up():
    try: socket.create_connection(("127.0.0.1", fp)).close(); return True
    except OSError: return False
wait(up, "feed")
for pos in (0, start - 1, A.rfind(b"\n", 0, start - 1) + 1): assert read(fp, pos, 0) == (b"", (EXPIRED, start)), pos
assert read(fp, start, len(A)) == (A[start:], None)
mid = A.find(b"\n", (start + len(A)) // 2) + 1; assert read(fp, mid, len(A)) == (A[mid:], None)
lines = A[start:].splitlines(); want = sum(b'"event":"SignIn"' in l for l in lines)
r = json.loads(run("search", db, "event=SignIn | stats count min(_pos) as a max(_pos) as b", "--json").stdout)
first = start; i = next(i for i, l in enumerate(lines) if b'"event":"SignIn"' in l); first += sum(len(l) + 1 for l in lines[:i])
last = A.rfind(b'"event":"SignIn"'); last = A.rfind(b"\n", 0, last) + 1
assert r["complete"] and r["rows"] == [[want, first, last]], (r, want, first, last)
assert f"count event=SignIn: {want} " in run("count", db, "event", "SignIn").stdout
fd.kill(); fd.wait()

# --- 3. by hand: a dry run changes nothing, too young parts stay, and a guard that cannot be read keeps everything
assert "parts=0" in run("expire", db, "--keep-days", 1).stdout
open(guard, "w").write("{}"); run("expire", db, "--keep-days", 1e-9, "--guard", guard, code=1); run("expire", db, "--keep-days", 1e-9, "--guard", guard + "x", code=1)
run("expire", db, code=1); run("expire", f"{d}/none", "--max-gb", 1, code=1); assert not os.path.exists(f"{d}/none")
assert "would remove" in run("expire", db, "--keep-days", 1e-9, "--dry-run").stdout and info()["start"] == start
open(guard, "w").write(f"{mid}\n"); run("expire", db, "--keep-days", 1e-9, "--guard", guard); s = info()["start"]; assert start <= s <= mid and dump() == A[s:]
run("merge", db, 2); assert any(x.startswith("merge-") for x in os.listdir(db)) and dump() == A[s:]
run("expire", db, "--keep-days", 1e-9); assert info()["parts"] == 0 and dump() == A[info()["start"]:]
assert not [x for x in os.listdir(db) if x.startswith(("part-", "merge-"))]
print(f"expire: OK, kills={kills} starts={len(starts)} final start={start} of {len(A)}")
subprocess.run(["rm", "-rf", d])

# --- 4. the disk fills up, and is freed again. `--min-free-gb` moves the limit so that a small file crosses it.
d = tempfile.mkdtemp(dir="/dev/shm"); db = f"{d}/db"; fill = f"{d}/fill"; A = A[:30_000_000]; A = A[:A.rfind(b"\n") + 1]; open(f"{d}/a.log", "wb").write(A)
v = os.statvfs(d); srv = serve("--min-free-gb", (v.f_bavail * v.f_frsize - 200_000_000) / 1e9)
wait(lambda: os.path.exists(db) and any(n.startswith("wal-") for n in os.listdir(db)), "server")
snd = subprocess.Popen([B, "send", f"127.0.0.1:{rp}", "1", f"{d}/a.log", "1", "1"], stdout=subprocess.PIPE)
wait(lambda: len(dump()) > 2_000_000, "first data"); open(fill, "wb").write(bytes(300_000_000))
time.sleep(.5); a = dump(); time.sleep(1.5); b = dump()
assert a == b and len(a) < len(A) and A.startswith(a) and snd.poll() is None and srv.poll() is None, (len(a), len(b))
srv.send_signal(signal.SIGKILL); srv.wait(); srv = serve("--min-free-gb", (v.f_bavail * v.f_frsize - 200_000_000) / 1e9); time.sleep(1); assert dump() == a and srv.poll() is None
os.remove(fill); snd.wait(60); assert dump() == A
srv.kill(); srv.wait(); subprocess.run(["rm", "-rf", d]); print(f"disk full: OK, refused after {len(a)} bytes, complete after space was freed")
