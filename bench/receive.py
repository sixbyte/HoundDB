"""Receive throughput, acknowledgement latency and resource use of the server (sync on every group)."""
import os, signal, socket, struct, subprocess, time, statistics as st
B = "target/release/hounddb"; T = "db/recv"
def sh(*a): return subprocess.run(a, capture_output=True, text=True).stdout.strip()
def serve(*o):
    sh("rm", "-rf", T); s = socket.socket(); s.bind(("127.0.0.1", 0)); a = f"127.0.0.1:{s.getsockname()[1]}"; s.close()
    p = subprocess.Popen([B, "serve", T, a, *o], stdout=subprocess.DEVNULL); 
    while True:
        try: socket.create_connection(("127.0.0.1", int(a.split(":")[1]))).close(); return p, a
        except OSError: time.sleep(.01)
def stop(p): p.send_signal(signal.SIGKILL); _, _, u = os.wait4(p.pid, 0); return u
ROWS = {n: sum(1 for _ in open(f"data/{n}.log", "rb")) for n in ("signin", "proxy")}
for name, log in (("signin", "data/signin.log"), ("proxy", "data/proxy.log")):
    p, a = serve("128", "16", "1"); t = time.time(); r = sh(B, "send", a, "1", log); acked = time.time() - t
    rows = ROWS[name]
    while f"rows={rows} " not in (i := sh(B, "info", T)): assert time.time() - t < 90; time.sleep(.02)
    sealed = time.time() - t; u = stop(p); mb = os.path.getsize(log) / 1e6
    print(f"{name}: durable {mb/acked:.0f} MB/s, sealed {mb/sealed:.0f} MB/s, cpu={u.ru_utime+u.ru_stime:.2f}s rss={u.ru_maxrss/1024:.0f}MB"); print("  ", i.split(" clients")[0]); print("  ", sh(B, "verify", log, T))
try: import xxhash
except ImportError: raise SystemExit("latency test skipped: pip install xxhash")
p, a = serve(); s = socket.create_connection(("127.0.0.1", int(a.split(":")[1]))); s.setsockopt(socket.IPPROTO_TCP, socket.TCP_NODELAY, 1)
line = open("data/signin.log", "rb").readline(); L = []
for q in range(1, 1501):
    h = xxhash.xxh3_64_intdigest(line, seed=9 ^ q); t = time.perf_counter()
    s.sendall(struct.pack("<IIQQQ", 0x31465352, len(line), 9, q, h) + line)
    r = b""
    while len(r) < 9: r += s.recv(9 - len(r))
    L.append((time.perf_counter() - t) * 1e3); assert r[0] == 0
L.sort(); print(f"one line per batch, one at a time: ack p50={L[750]:.2f}ms p99={L[1485]:.2f}ms max={L[-1]:.2f}ms"); stop(p); sh("rm", "-rf", T)
