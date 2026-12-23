"""Inputs of every length around the cell and buffer boundaries: every line must stay searchable."""
import subprocess, sys, tempfile
B = "target/release/hounddb"; d = tempfile.mkdtemp(); n = 0
cell = 65536  # the read buffer is one cell plus 65536 bytes
for total in [k * cell + e for k in (1, 2, 3, 4) for e in range(-40, 41, 8)] + [131072, 262144, 393216]:
    L = []; size = 0; i = 0
    while size < total:
        l = f"id{total}x{i} key{i % 7} {'p' * (i * 13 % 50)}"; l = l[:max(0, total - size - 1)]; L.append(l); size += len(l) + 1; i += 1
    p = f"{d}/in.log"; open(p, "w").write("\n".join(L) + "\n"); subprocess.run(["rm", "-rf", f"{d}/s"])
    subprocess.run([B, "ingest", p, f"{d}/s", "0.0625"], check=True, capture_output=True)
    subprocess.run([B, "verify", p, f"{d}/s"], check=True, capture_output=True)
    for i in (0, len(L) // 2, len(L) - 3, len(L) - 2):
        o = subprocess.run([B, "find", f"{d}/s", L[i].split()[0]], capture_output=True, text=True).stdout
        if "rows=1 " not in o: print("MISSING", total, i, o); sys.exit(1)
        n += 1
print("boundary: OK,", n, "lookups")
