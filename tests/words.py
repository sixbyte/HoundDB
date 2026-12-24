"""Words next to backslashes and in either case: random lines compared with a plain Python search.
With the binary of an earlier build as second argument, also stores that it wrote, alone, continued and merged."""
import json, os, random, re, shutil, subprocess, sys, tempfile
from concurrent.futures import ThreadPoolExecutor
B = "target/release/hounddb"; r = random.Random(int(sys.argv[1]) if len(sys.argv) > 1 else 1); OLD = sys.argv[2] if len(sys.argv) > 2 else None
d = tempfile.mkdtemp(); WORDS = ["Windows", "windows", "cmd.exe", "CMD.EXE", "new", "Next", "ext", "temp", "Temp", "u003cx", "user7", "7", "0.5", "-3", "10.0.0.7", "né", "n", "t", "aa", "a+b", "it's", "2016-08-10T21", "550e8400-e29b-41d4-a716-446655440000", "550E8400-E29B-41D4-A716-446655440001", "2016-08-10T21:36:00.123Z"]
def text(k=6):
    t = "".join(r.choice(WORDS) + r.choice(["\\", "\\", "\n", "\t", " ", "<", '"', "/", ":", "\\\\", "\r\n", ""]) for _ in range(r.randrange(1, k)))
    return re.sub(r"(\.\d{3}Z)(?=[\w+-])", r"\1 ", t)  # a time is a value of its own, whatever follows
def line(i):
    k = r.random(); rare = f"Rare{i}X"; t = text() + r.choice(["\\", "\n", " ", "/"]) + rare + r.choice(["", "\\", "\n", ".exe"])
    if k < .6:
        s = json.dumps({"time": f"2025-12-01T00:{i // 60 % 60:02d}:{i % 60:02d}.000Z", "path": t, "id": r.choice(WORDS)}, ensure_ascii=r.random() < .5)
        if r.random() < .3: s = s.replace("<", "\\u003c" if r.random() < .5 else "\\u003C")
        return s, t
    return re.sub(r"[\r\n]", " ", f"host{i % 9} {r.choice(WORDS)} C:\\{t}" if k < .9 else f"{'\\' * r.randrange(9)}{t}"), None
L = [line(i) for i in range(12000)]; pos = 0; P = []
for s, _ in L: P.append(pos); pos += len(s.encode()) + 1
half = len(L) // 2
for n, x in (("all", L), ("a", L[:half]), ("b", L[half:])): open(f"{d}/{n}", "w", encoding="utf-8", newline="").write("".join(s + "\n" for s, _ in x))
def run(*a): return subprocess.run(a, check=True, capture_output=True)
S = ["new", "parts", "merged"]
run(B, "ingest", f"{d}/all", f"{d}/new", "0.0625"); run(B, "ingest", f"{d}/a", f"{d}/parts", "0.0625"); run(B, "ingest", f"{d}/b", f"{d}/parts", "0.0625")
shutil.copytree(f"{d}/parts", f"{d}/merged"); run(B, "merge", f"{d}/merged")
if OLD:
    S += ["old", "both", "joined"]; run(OLD, "ingest", f"{d}/all", f"{d}/old", "0.0625"); run(OLD, "ingest", f"{d}/a", f"{d}/both", "0.0625"); run(B, "ingest", f"{d}/b", f"{d}/both", "0.0625")
    shutil.copytree(f"{d}/both", f"{d}/joined"); run(B, "merge", f"{d}/joined")
    x = subprocess.run([OLD, "find", f"{d}/both", "Windows"], capture_output=True, text=True); assert x.returncode and "format version 4" in x.stderr, x
for s in S: run(B, "verify", f"{d}/all", f"{d}/{s}")

# --- the reference: the values of a line, without keys and fixed text
D = ' \t,{}[]():=/?&;|<>"'; EDGE = D + "\\"
def values(s): return re.sub(r'"[^"\\]*":', lambda m: " " * len(m[0]), s)
def opens(s, i):
    if i == 0 or s[i - 1] in EDGE: return True
    m = re.search(r"(\\+)(?:[nrt]|u00[0-7][0-9a-fA-F])$", s[max(0, i - 40):i]); return bool(m) and len(m[1]) % 2 == 1
def has(s, w, fold):
    a, b = (s.lower(), w.lower()) if fold else (s, w)
    return any((w[0] in EDGE or opens(s, m.start())) and (m.start() + len(w) == len(s) or w[-1] in EDGE or s[m.start() + len(w)] in EDGE) for m in re.finditer(f"(?={re.escape(b)})", a))
q_ = lambda s: '"' + s.replace("\\", "\\\\").replace('"', '\\"') + '"'
def ask(store, q, *o):
    p = subprocess.run([B, "search", f"{d}/{store}", q + " | table _pos", "--json", "--limit", "0", *o], capture_output=True, text=True)
    if p.returncode: raise SystemExit(f"{store}: {q}: {p.stderr}")
    a = json.loads(p.stdout); return [int(x[0]) for x in a["rows"]], a["cells_read"]
def case(i):
    fold = i % 2; j = r.randrange(len(L)); s, t = L[j]; k = r.random(); any_case = lambda w: "".join(r.choice([c.lower(), c.upper()]) if c.isascii() else c for c in w) if fold else w
    if k < .5: w = f"Rare{j}X" if r.random() < .5 else r.choice(WORDS[:-1]); f = lambda x: has(values(x[0]), w, fold); q = q_(any_case(w))
    elif k < .7:  # a piece of a line, which may span several words
        v = values(s); a = r.randrange(len(v)); w = v[a:a + r.randrange(2, 30)].strip()
        if not w or not re.search(r"[^\s,{}\[\]():=/?&;|<>\"]", w) or re.search(r'[ ,:{}"]|^[-\d.TZ]*$', w): w = f"Rare{j}X"
        f = lambda x: has(values(x[0]), w, fold); q = q_(any_case(w))
    elif t is None or "*" in t: return None
    elif k < .85: f = lambda x: x[1] is not None and (x[1].lower() == t.lower() if fold else x[1] == t); q = "path=" + q_(any_case(t))
    else:
        w = f"\\Rare{j}X"; f = lambda x: x[1] is not None and (x[1].lower().endswith(w.lower()) if fold else x[1].endswith(w)); q = "path=" + q_("*" + any_case(w)).replace('"', "") if fold else 'path=*\\\\Rare%dX' % j
    return q, [p for p, x in zip(P, L) if f(x)], ("--ignore-case",) if fold else ()
def check(c):
    q, want, o = c; read = {}
    for s in S:
        got, read[s] = ask(s, q, *o)
        if got != want: x = sorted(set(got) ^ set(want))[0]; return f"{s} {q} {o}: {len(got)} rows, expected {len(want)}: {L[P.index(x)][0]!r}"
    if "Rare" in q and "\n" not in q and o and read["new"] > 6 and len(want) <= 1: return f"{q}: {read['new']} cells read"
C = [c for c in map(case, range(700)) if c]
with ThreadPoolExecutor(4) as ex: bad = [b for b in ex.map(check, C) if b]
print(*bad[:12], sep="\n"); print("words:", "FAILED" if bad else "OK", len(C), "searches in", len(S), "stores", len(bad)); shutil.rmtree(d) if not bad else print(d); sys.exit(bool(bad))
