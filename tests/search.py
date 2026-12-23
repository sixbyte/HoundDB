"""Random searches compared with a plain Python evaluation of the same log, sealed, unsealed and half of each."""
import datetime as dt, json, random, re, socket, subprocess, sys, tempfile, time
from concurrent.futures import ThreadPoolExecutor
from fractions import Fraction
B = "target/release/hounddb"; d = tempfile.mkdtemp(); seed = int(sys.argv[1]) if len(sys.argv) > 1 else 1; rounds = int(sys.argv[2]) if len(sys.argv) > 2 else 400
r = random.Random(seed); T0 = 1764547200000
iso = lambda ms: dt.datetime.fromtimestamp(ms / 1000, dt.timezone.utc).strftime("%Y-%m-%dT%H:%M:%S.") + f"{ms % 1000:03d}Z"
def num(s):  # as Num::parse
    return Fraction(s) if s is not None and re.fullmatch(r"-?\d+(\.\d+)?([eE][+-]?\d+)?", s, re.A) else None

# --- a log of many shapes. Each line: raw bytes, fields, time
N = 24000; L = []
users = [f"user{i}" for i in range(40)] + ["Alice", "null", "a b", 'q"t', "back\\slash", "日本", "x/y", "10"]
def event(i):
    t = T0 + i * 40_000 + r.randrange(20000); k = r.random(); u = r.choice(users); ip = f"10.0.{r.randrange(3)}.{r.randrange(256)}"; n = r.choice([r.randrange(2000), r.randrange(10**17), 0])
    if k < .55:
        o = {"time": iso(t), "event": r.choice(["SignIn", "MailRead", "FileAccess"]), "user": u, "ip": ip, "n": n, "ok": r.random() < .5}
        if k < .30: o["net"] = {"zone": r.choice(["in", "out"]), "port": r.choice([22, 443, 8080])}
        if k < .10: o["tags"] = [u, {"user": "inside"}]; o["f"] = r.choice([1.5, -2.25, 0.1, 1e-3, -7])
        if .05 < k < .15: o["user"] = None
        if k < .02: del o["time"]
        esc = r.random() < .5; s = json.dumps(o, separators=(",", ":") if r.random() < .8 else (", ", ": "), ensure_ascii=esc)
        if r.random() < .1: s = s.replace("/", "\\/")
        f = {a: b for a, b in o.items() if not isinstance(b, (dict, list))}; f.update({"net." + a: b for a, b in o.get("net", {}).items()})
        f = {a: (("true" if b else "false") if isinstance(b, bool) else b if isinstance(b, str) else json.dumps(b)) for a, b in f.items() if b is not None}
        return s, f, t if "time" in o else None
    if k < .9:
        host = f"h{r.randrange(30)}.example.com"; path = r.choice(["", "/", "/a/login", f"/x?id={n}", "/login/b?u=z"]); url = f"https://{host}{path}"; st = str(r.choice([200, 404, 500])); ua = r.choice(["curl/8.1", "Mozilla/5.0 (iPhone; CPU)", "Mozilla/5.0 (X11; Linux)"])
        u = u.replace(" ", "_").replace('"', "")
        f = {"time": iso(t), "ip": ip, "user": u, "method": "GET", "url": url, "status": st, "n": str(n), "ua": ua, "scheme": "https", "host": host}
        if path: f["path"] = path[1:]
        return f'{iso(t)} {ip} {u} GET {url} {st} {n} "{ua}"', f, t
    if k < .95: return f"{iso(t)} kernel: [{r.randrange(99)}] note {u} from {ip}", {}, t
    if k < .97: return f'{{"time":"{iso(t)}","user":"{r.randrange(9)}\x01x","n":{n}}}', None, t
    return f"rare{i} " + " ".join("=" * r.randrange(4) + str(r.randrange(9)) for _ in range(r.randrange(12))), {}, None
pos = 0
for i in range(N):
    s, f, t = event(i)
    if f is None: o = json.loads(s.replace("\x01", "\\u0001")); f = {"time": o["time"], "user": o["user"], "n": str(o["n"])}
    b = s.encode(); L.append((b, f, t, pos)); pos += len(b) + 1
log = b"".join(x[0] + b"\n" for x in L)
open(f"{d}/fields.conf", "w").write('line proxy = <time> <ip> <user> <method> <url> <status> <n> "<ua>"\nfield url = <scheme>://<host>/<path>\nfield url = <scheme>://<host>\n')

# --- stores: one part with small cells; only the receive log; both
def run(*a, **k): return subprocess.run([B, *a], check=True, capture_output=True, **k)
half = L[N // 2][3]; open(f"{d}/all", "wb").write(log); open(f"{d}/a", "wb").write(log[:half]); open(f"{d}/b", "wb").write(log[half:])
run("ingest", f"{d}/all", f"{d}/sealed", "0.25"); run("ingest", f"{d}/all", f"{d}/onecell"); run("ingest", f"{d}/a", f"{d}/mixed", "0.5")
def receive(store, f):
    s = socket.socket(); s.bind(("127.0.0.1", 0)); p = f"127.0.0.1:{s.getsockname()[1]}"; s.close()
    x = subprocess.Popen([B, "serve", store, p, "1024", "16", "9999"], stderr=subprocess.DEVNULL); time.sleep(.3)
    run("send", p, "1", f, "64"); x.kill(); x.wait()
receive(f"{d}/tail", f"{d}/all"); receive(f"{d}/mixed", f"{d}/b")
STORES = ["sealed", "onecell", "tail", "mixed"]
def search(store, q, *opt):
    p = subprocess.run([B, "search", f"{d}/{store}", q, "--json", "--fields", f"{d}/fields.conf", "--limit", "0", *opt], capture_output=True)
    if p.returncode not in (0, 2): raise SystemExit(f"FAILED {store}: {q}\n{p.stderr.decode()}")
    return json.loads(p.stdout)

# --- random conditions, as text and as a Python function: 0 no, 1 yes, None unknown
OPS = {"<": lambda a, b: a < b, "<=": lambda a, b: a <= b, ">": lambda a, b: a > b, ">=": lambda a, b: a >= b, "=": lambda a, b: a == b, "!=": lambda a, b: a != b}
q_ = lambda v: '"' + v.replace("\\", "\\\\").replace('"', '\\"') + '"'
FIELDS = ["user", "ip", "n", "status", "host", "url", "ua", "event", "ok", "net.port", "net.zone", "f", "path", "nothere"]
some = lambda f: next((x[1][f] for x in (r.choice(L) for _ in range(60)) if f in x[1]), "zz")
def globs(v):
    a = r.randrange(len(v) + 1); b = r.randrange(a, len(v) + 1); return r.choice([(v[:a], None), (None, v[a:]), (v[:a], v[b:]), (None, v[a:b], None)])
def leaf():
    k = r.random(); f = r.choice(FIELDS); v = some(f)
    if k < .3: return f"{f}={q_(v)}", lambda x: x[1].get(f) == v
    if k < .4: return f"{f}!={q_(v)}", lambda x: f in x[1] and x[1][f] != v
    if k < .5: return f"{f}=*", lambda x: f in x[1]
    if k < .65 and "*" not in v:
        g = globs(v); parts = [p for p in g if p]
        if not parts: return "*", lambda x: True
        pat = "*".join(p or "" for p in g); rx = re.compile(".*".join(re.escape(p or "") for p in g), re.S)
        return f"{f}={q_(pat)}", lambda x: f in x[1] and bool(rx.fullmatch(x[1][f]))
    if k < .8:
        f = r.choice(["n", "status", "net.port", "f"]); c = r.choice(["200", "443", "500", "1000", "0.5", "-2", "50000000000000000"]); o = r.choice(["<", "<=", ">", ">="])
        return f"{f}{o}{c}", lambda x: num(x[1].get(f)) is not None and OPS[o](num(x[1][f]), Fraction(c))
    if k < .9:
        w = r.choice(["user7", "10.0.1.7", "login", "note", "Alice", "iPhone", "from"]); delim = r'[ \t,{}\[\]():=/?&;|<>"]'
        rx = re.compile(rf"(?:^|{delim}){re.escape(w)}(?:$|{delim})".encode())
        keys = re.compile(rb'"[^"]*":'); return w, lambda x: bool(rx.search(keys.sub(b'""  ', x[0])))
    p = r.choice(L)[3]; o = r.choice(["<", "<=", ">", ">=", "="]); return f"_pos{o}{p}", lambda x: OPS[o](x[3], p)
def expr(n=3):
    k = r.random()
    if n == 0 or k < .4: return leaf()
    a, f = expr(n - 1); b, g = expr(n - 1)
    if k < .6: return f"({a} OR {b})", lambda x: f(x) or g(x)
    if k < .75: return f"NOT ({a})", lambda x: not f(x)
    return f"({a} {r.choice(['AND ', ''])}{b})", lambda x: f(x) and g(x)
def cond(n=2):
    k = r.random()
    if n == 0 or k < .5:
        f = r.choice(FIELDS); k = r.random()
        if k < .3: v = some(f); o = r.choice(list(OPS)); return f"'{f}'{o}{q_(v)}", lambda x: OPS[o](x[1][f].encode(), v.encode()) if f in x[1] else None
        if k < .6: c = r.choice(["200", "443", "1000", "1.5"]); o = r.choice(list(OPS)); return f"'{f}' {o} {c}", lambda x: None if f not in x[1] else OPS[o](num(x[1][f]), Fraction(c)) if num(x[1][f]) is not None else o == "!="
        if k < .8: return f"isnull('{f}')", lambda x: f not in x[1]
        g = r.choice(FIELDS)
        def two(x):
            a, b = x[1].get(f), x[1].get(g)
            if a is None or b is None: return None
            return num(a) == num(b) if num(a) is not None and num(b) is not None else a == b
        return f"'{f}'='{g}'", two
    a, f = cond(n - 1); b, g = cond(n - 1)
    if k < .65: return f"not ({a})", lambda x: None if f(x) is None else not f(x)
    if k < .85:
        def both(x): p, q = f(x), g(x); return False if p is False or q is False else None if p is None or q is None else True
        return f"({a} and {b})", both
    def either(x): p, q = f(x), g(x); return True if p or q else None if p is None or q is None else False
    return f"({a} or {b})", either

order = lambda s: (0, num(s), s.encode()) if num(s) is not None else (1, 0, s.encode())
def agg(fn, f, rows):
    v = [x[1][f] for x in rows if f in x[1]]; n = [num(x) for x in v if num(x) is not None]
    if fn == "count": return len(v)
    if fn == "dc": return len(set(v))
    if fn == "sum": return sum(n) if n else None
    if fn == "avg": return sum(n) / len(n) if n else None
    return (min if fn == "min" else max)(v, key=order) if v else None
def same(a, b):
    if a is None or b is None: return a is b
    if isinstance(b, str): return (num(b) is not None and not isinstance(a, str) and abs(Fraction(a) - num(b)) <= abs(num(b)) / 10**12) or a == b
    return not isinstance(a, str) and abs(Fraction(a) - b) <= abs(Fraction(b)) / 10**12
checks = 0
def one(q, stores, want, opt=()):
    """want(answer) -> None or a description of the difference"""
    global checks
    for s in stores:
        a = search(s, q, *opt); e = want(a); checks += len(a["rows"]) > 0
        if e: return f"DIFF {s}: {q} {opt}\n{e}"
def case(i):
    q, f = expr(); opt = ()
    if r.random() < .3:
        a = r.randrange(N); b = r.randrange(a, N); ta, tb = T0 + a * 40000, T0 + b * 40000
        q = f"earliest={iso(ta)} latest={iso(tb)} ({q})"; g = f; f = lambda x: x[2] is not None and ta <= x[2] < tb and g(x)
    if r.random() < .3: c, h = cond(); q += f" | where {c}"; e = f; f = lambda x: e(x) and h(x) is True
    rows = [x for x in L if f(x)]; k = r.random()
    if k < .35:
        n = r.choice([1, 5, 100, 10**9]); q += f" | head {n}"; rows = rows[:n]; fs = r.sample(FIELDS, 2); q += f" | fields {fs[0]} '{fs[1]}'"
        w = [[iso(x[2]) if x[2] is not None else None, x[3], x[1].get(fs[0]), x[1].get(fs[1]), x[0].decode()] for x in rows]
        return q, lambda a: None if a["rows"] == w else f"{len(a['rows'])} rows, expected {len(w)}\n" + "\n".join(map(str, [p for p in zip(a["rows"], w) if p[0] != p[1]][:2])), opt
    if k < .5:
        fs = r.choice(["n", "user", "ip", "status"]); n = r.choice([3, 50]); desc = r.random() < .5
        have = [x for x in rows if fs in x[1]]; none = [x for x in rows if fs not in x[1]]
        w = [x[3] for x in (sorted(have, key=lambda x: order(x[1][fs]), reverse=desc) + none)[:n]]
        return f"{q} | sort {'-' if desc else ''}{fs} | head {n}", lambda a: None if [x[1] for x in a["rows"]] == w else f"{[x[1] for x in a['rows']]}\n{w}", opt
    by = r.sample(FIELDS[:12], r.choice([0, 1, 1, 2, 3])); g = {}
    if k < .6:
        by = by or ["user"]
        for x in rows:
            if all(b in x[1] for b in by): t = tuple(x[1][b] for b in by); g[t] = g.get(t, 0) + 1
        n = 7; w = sorted(g.items(), key=lambda x: (-x[1], [order(v) for v in x[0]]))[:n]; tot = sum(g.values())
        return f"{q} | top {n} {' '.join(repr(b) for b in by)}", lambda a: None if [x[:-1] for x in a["rows"]] == [[*t, c] for t, c in w] and all(same(x[-1], Fraction(100 * x[-2], tot)) for x in a["rows"]) else f"{a['rows']}\n{w}", opt
    if k < .7:
        h = r.choice([3600, 86400, 300]) * 1000; tz = r.choice(["+09:00", "+00:00", "-03:30"]); off = {"+09:00": 9, "+00:00": 0, "-03:30": -3.5}[tz] * 3600000
        for x in rows:
            if x[2] is not None: b = int((x[2] + off) // h * h - off); g.setdefault((b, x[1].get("event")), []).append(x)
        bs = sorted({b for b, _ in g}); ev = sorted({e for _, e in g if e}) + (["NULL"] if any(e is None for _, e in g) else [])
        w = [[iso(b)] + [len(g.get((b, None if e == "NULL" else e), [])) for e in ev] for b in range(bs[0], bs[-1] + 1, h)] if bs and "earliest" not in q else None
        def tc(a):
            got = [x for x in a["rows"] if any(x[1:])]
            if w is None: exp = [[iso(b)] + [len(g.get((b, None if e == "NULL" else e), [])) for e in ev] for b in bs]
            else: got, exp = a["rows"], w
            return None if got == exp else f"{got[:3]}\n{exp[:3]}"
        return f"{q} | timechart span={h // 1000}s count by event", tc, ("--tz", tz)
    aggs = [(r.choice(["count", "sum", "avg", "min", "max", "dc"]), r.choice(["n", "f", "user", "status", "ip", "ok", "url"])) for _ in range(3)]
    for x in rows:
        if all(b in x[1] for b in by): g.setdefault(tuple(x[1][b] for b in by), []).append(x)
    if not by and not g: g[()] = []
    w = [[*t, len(v), *(agg(fn, f, v) for fn, f in aggs)] for t, v in sorted(g.items(), key=lambda x: [order(v) for v in x[0]])]
    def st(a): 
        if len(a["rows"]) == len(w) and all(all(same(p, q) for p, q in zip(x, y)) for x, y in zip(a["rows"], w)): return None
        return f"{len(a['rows'])} groups, expected {len(w)}\n" + "\n".join(f"{x}\n{[str(v) for v in y]}" for x, y in zip(a["rows"], w) if not all(same(p, q) for p, q in zip(x, y)))[:900]
    return f"{q} | stats count {' '.join(f'{fn}({f}) as x{i}' for i, (fn, f) in enumerate(aggs))}" + (f" by {' '.join(repr(b) for b in by)}" if by else ""), st, opt
todo = [case(i) for i in range(rounds)]
with ThreadPoolExecutor(4) as ex:
    bad = [e for e in ex.map(lambda c: one(c[0], STORES, c[1], c[2]), todo) if e]
if bad: print(len(bad), "of", rounds, "differ"); print("\n\n".join(bad[:4])); sys.exit(1)
print("search: OK,", rounds, "random searches on", len(STORES), f"stores, {checks * 100 // rounds // len(STORES)} % with rows")
