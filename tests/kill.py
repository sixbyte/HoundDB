"""kill -9 a receiving server again and again while two clients send, then compare every byte."""
import os, random, signal, subprocess, sys, time, tempfile, socket
B = "target/release/hounddb"; rnd = random.Random(int(sys.argv[1]) if len(sys.argv) > 1 else 1)
d = tempfile.mkdtemp(dir="."); db = f"{d}/db"
s = socket.socket(); s.bind(("127.0.0.1", 0)); addr = f"127.0.0.1:{s.getsockname()[1]}"; s.close()
def cut(src, n, out):
    b = open(src, "rb").read(n); b = b[:b.rfind(b"\n") + 1]; open(out, "wb").write(b); return b
A = cut("data/signin.log", 60_000_000, f"{d}/a.log"); P = cut("data/proxy.log", 60_000_000, f"{d}/p.log")
log = open(f"{d}/server.err", "w+")
start = lambda: subprocess.Popen([B, "serve", db, addr, "4", "1", "1", "3"], stdout=log, stderr=log)
srv = start()
snd = [subprocess.Popen([B, "send", addr, str(i), f, "64", "2"], stdout=subprocess.PIPE, text=True) for i, f in ((1, f"{d}/a.log"), (2, f"{d}/p.log"))]
kills = 0
while any(p.poll() is None for p in snd):
    time.sleep(rnd.uniform(0.005, 0.12))
    assert srv.poll() is None, "server exited by itself"
    srv.send_signal(signal.SIGKILL); srv.wait(); kills += 1
    srv = start()
for p in snd: print("sender", p.stdout.read().strip())
srv.kill(); srv.wait()
o = subprocess.run([B, "dump", db], capture_output=True)
got = o.stdout.splitlines(keepends=True)
a = b"".join(l for l in got if l[:1] == b"{"); p = b"".join(l for l in got if l[:1] != b"{")
print(f"kills={kills} raw={len(A)+len(P)} identical: signin={a == A} proxy={p == P} exit={o.returncode} {o.stderr.decode()[:200]}")
print(subprocess.run([B, "info", db], capture_output=True, text=True).stdout.strip()[:200])
print("log tail repairs:", open(f"{d}/server.err").read().count("unfinished tail"))
ok = a == A and p == P
subprocess.run(["rm", "-rf", d]); sys.exit(not ok)
