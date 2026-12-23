"""Search cost against the number of parts, before and after merging. Small cells stand in for a large store."""
import socket, subprocess, sys, time, os, signal
B = "target/release/hounddb"; log = sys.argv[1]; toks = sys.argv[2:]; T = "db/many"
def sh(*a): r = subprocess.run(a, capture_output=True, text=True); return (r.stdout + r.stderr).strip()
os.makedirs("db", exist_ok=True); sh("rm", "-rf", T); s = socket.socket(); s.bind(("127.0.0.1", 0)); a = f"127.0.0.1:{s.getsockname()[1]}"; s.close()
p = subprocess.Popen([B, "serve", T, a, "0.5", "0.0625", "1", "0"], stdout=subprocess.DEVNULL); time.sleep(.3)
print(sh(B, "send", a, "1", log, "256")); rows = sum(1 for _ in open(log, "rb"))
while f"rows={rows} " not in sh(B, "info", T): time.sleep(.2)
p.send_signal(signal.SIGKILL); p.wait()
def q():
    print("  ", sh(B, "info", T).split(" next_wal")[0]); print("  ", sh("ls", "-l", *[f"{T}/{f}" for f in os.listdir(T) if f.startswith("MANIFEST") and f.endswith(".a")]).split()[4], "bytes of manifest")
    for t in toks: print("  ", sh(B, "find", T, t))
    if "signin" in log: print("  ", sh(B, "count", T, "event", "New-InboxRule")); print("  ", sh(B, "hunt", T).replace("\n", "\n   "))
print("before"); q(); t = time.time(); print(sh(B, "merge", T)); print("after"); q(); print("  ", sh(B, "verify", log, T)); sh("rm", "-rf", T)
