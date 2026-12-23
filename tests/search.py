"""Random searches compared with a plain Python evaluation of the same log, sealed, unsealed and half of each."""
import datetime as dt, ipaddress, json, math, random, re, socket, subprocess, sys, tempfile, time
from concurrent.futures import ThreadPoolExecutor
from fractions import Fraction
B = "target/release/hounddb"; d = tempfile.mkdtemp(); seed = int(sys.argv[1]) if len(sys.argv) > 1 else 1; rounds = int(sys.argv[2]) if len(sys.argv) > 2 else 400
r = random.Random(seed); T0 = 1764547200000
iso = lambda ms: dt.datetime.fromtimestamp(ms / 1000, dt.timezone.utc).strftime("%Y-%m-%dT%H:%M:%S.") + f"{ms % 1000:03d}Z"
def num(s):  # as Num::parse
    return Fraction(s) if s is not None and re.fullmatch(r"-?\d+(\.\d+)?([eE][+-]?\d+)?", s, re.A) else None

# --- a log of many shapes. Each line: raw bytes, fields, time
N = 24000; L = []
users = [f"user{i}" for i in range(40)] + ["Alice", "null", "a b", 'q"t', "back\\slash", "日本", "x/y", "10", "1e1"]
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
# --- calculations and the commands around them. A row is a line with its own copy of the fields
low = lambda v: v.translate({c: c + 32 for c in range(65, 91)})
def settle(v):  # as eval::assign
    if isinstance(v, str) and num(v) is not None and "e" not in v.lower():
        a, _, b = v.lstrip("-").partition("."); c = (str(int(a)) if len(a) < 19 else a) + ("." + b.rstrip("0") if b.rstrip("0") else "")
        if len(b) <= 9 and v in (c, "-" + c) and v != "-0": return num(v)
    return v
val = lambda v: v if isinstance(v, Fraction) else num(v)
def exact(v): n = abs(v * 10**9).numerator; return ("-" if v < 0 else "") + f"{n // 10**9}.{n % 10**9:09d}".rstrip("0")
txt = lambda v: v if isinstance(v, str) else str(v.numerator) if v.denominator == 1 else exact(v) if (v * 10**9).denominator == 1 else repr(float(v))
fl = lambda x, u=1: Fraction(x.numerator * u.denominator // (x.denominator * u.numerator)) * u if isinstance(u, Fraction) else Fraction(x.numerator // x.denominator)
def rnd(x): return fl(abs(x) + Fraction(1, 2)) * (-1 if x < 0 else 1)
def all_(f, *g): return lambda x: None if any(h(x) is None for h in g) else f(*(h(x) for h in g))
def nexpr(n=2):
    k = r.random(); f = r.choice(["n", "status", "net.port", "f"])
    if n == 0 or k < .3: return f"'{f}'", lambda x: val(x[1].get(f)) if x[1].get(f) is not None else None
    if k < .4: c = r.choice(["2", "0.5", "-3", "1000"]); return c, lambda x: Fraction(c)
    a, g = nexpr(n - 1); b, h = nexpr(n - 1)
    if k < .7: o = r.choice("+-*"); return f"({a} {o} {b})", all_({"+": lambda p, q: p + q, "-": lambda p, q: p - q, "*": lambda p, q: p * q}[o], g, h)
    if k < .75: return f"floor({a})", all_(fl, g)
    if k < .8: return f"abs({a})", all_(abs, g)
    if k < .85: return f"round({a})", all_(rnd, g)
    if k < .9: c, e = sexpr(0); return f"len({c})", all_(lambda s: Fraction(len(txt(s))), e)
    c, e = econd(n - 1); return f"if({c}, {a}, {b})", lambda x: g(x) if e(x) else h(x)
def sexpr(n=2):
    k = r.random(); f = r.choice(["user", "ip", "host", "url", "event", "path", "ua", "nothere"])
    if n == 0 or k < .3: return f, lambda x: x[1].get(f)
    a, g = sexpr(n - 1); b, h = sexpr(n - 1)
    if k < .45: i, m = r.choice([1, 2, 5]), r.choice([1, 4]); return f"substr({a}, {i}, {m})", all_(lambda s: txt(s)[i - 1:i - 1 + m], g)
    if k < .55: return f"substr({a}, -3)", all_(lambda s: txt(s)[-3:], g)
    if k < .65: return f"upper({a})", all_(lambda s: txt(s).upper(), g)
    if k < .72: return f'replace({a}, "([0-9])([a-z.])", "\\2<\\1>")', all_(lambda s: re.sub("([0-9])([a-z.])", r"\2<\1>", txt(s)), g)
    if k < .8: return f'({a} . "-" . {b})', all_(lambda s, t: txt(s) + "-" + txt(t), g, h)
    if k < .9: return f"coalesce({a}, {b})", lambda x: g(x) if g(x) is not None else h(x)
    c, e = econd(n - 1); return f'case({c}, {a}, isnull({b}), "none")', lambda x: g(x) if e(x) else "none" if h(x) is None else None
def econd(n=1):
    k = r.random()
    if n == 0 or k < .7:
        k = r.random(); s, g = sexpr(1)
        if k < .3: a, h = nexpr(1); o = r.choice(["<", "<=", ">", ">="]); c = r.choice(["200", "443", "0.5"]); return f"{a} {o} {c}", lambda x: None if h(x) is None else OPS[o](h(x), Fraction(c))
        if k < .5: v = some("user"); return f"{s} = {q_(v)}", lambda x: None if g(x) is None else txt(g(x)) == v
        if k < .65: return f'match({s}, "[a-c]\\d|^h.*9")', lambda x: None if g(x) is None else bool(re.search(r"[a-c]\d|^h.*9", txt(g(x)), re.A))
        if k < .8: m = r.choice([16, 24, 23, 30]); return f'cidrmatch("10.0.1.0/{m}", ip)', lambda x: None if x[1].get("ip") is None else (lambda t: (t[0] << 24 | t[1] << 16 | t[2] << 8 | t[3]) >> (32 - m) == (10 << 24 | 1 << 8) >> (32 - m))([int(p) for p in x[1]["ip"].split(".")])
        if k < .9: return f"isnull({s})", lambda x: g(x) is None
        return f'{s} LIKE "%er_%"', lambda x: None if g(x) is None else bool(re.fullmatch(".*er..*", txt(g(x)), re.S))
    a, f = econd(n - 1); b, g = econd(n - 1)
    if k < .8: return f"NOT ({a})", lambda x: None if f(x) is None else not f(x)
    if k < .9: return f"({a} AND {b})", lambda x: False if f(x) is False or g(x) is False else None if f(x) is None or g(x) is None else True
    return f"({a} OR {b})", lambda x: True if f(x) or g(x) else None if f(x) is None or g(x) is None else False
rank = lambda v: (0, v, b"") if isinstance(v, Fraction) else order(v)
def more(fn, f, rows):
    v = [(x[1][f], x) for x in rows if x[1].get(f) is not None]; n = sorted(val(a) for a, _ in v if val(a) is not None)
    if fn == "values": return sorted({txt(a) for a, _ in v}, key=order) or None
    if fn == "list": return [txt(a) for a, _ in v][:100] or None
    if fn in ("first", "last"): return v[0 if fn == "first" else -1][0] if v else None
    if fn in ("earliest", "latest"): v = [p for p in v if p[1][2] is not None]; return None if not v else min(v, key=lambda p: (p[1][2], p[1][3]))[0] if fn == "earliest" else max(v, key=lambda p: (p[1][2], p[1][3]))[0]
    if fn == "mode": g = {}; [g.__setitem__(txt(a), g.get(txt(a), 0) + 1) for a, _ in v]; return min(g, key=lambda a: (-g[a], order(a))) if g else None
    if not n: return None
    if fn == "range": return n[-1] - n[0]
    if fn in ("var", "stdevp"):
        m = sum(n) / len(n); q = sum((a - m) ** 2 for a in n)
        return q / (len(n) - 1) if fn == "var" and len(n) > 1 else Fraction(0) if fn == "var" else Fraction(math.sqrt(q / len(n)))
    p = Fraction(50) if fn == "median" else Fraction(fn[1:]); return n[min(len(n) - 1, fl(p * len(n) / 100).numerator)]
def near(a, b):
    if isinstance(b, list): return a == b
    if isinstance(b, Fraction) and not isinstance(a, str) and a is not None: return abs(Fraction(a) - b) <= max(abs(b) / 10**9, Fraction(1, 10**6) if b.denominator > 10**9 else 0)
    return same(a, b)
def differ(a, w):
    if len(a["rows"]) != len(w): return f"{len(a['rows'])} rows, expected {len(w)}"
    d = [(x, y) for x, y in zip(a["rows"], w) if len(x) != len(y) or not all(near(p, q) for p, q in zip(x, y))]
    if d: return "\n".join(f"{x}\n{[q if isinstance(q, (str, list, type(None))) else float(q) for q in y]}" for x, y in d[:3])
def assign(rows, name, g):
    for x in rows: x[1][name] = settle(g(x))
def calc(i):
    q, f = expr(2); rows = [(b, dict(e), t, p) for b, e, t, p in (x for x in L if f(x))]; opt = (); blocked = False
    def step():
        nonlocal q, rows, blocked
        k = r.random()
        if k < .3: s, g = nexpr(); q += f" | eval a = {s}"; assign(rows, "a", g)
        elif k < .6: s, g = sexpr(); s2, h = sexpr(1); q += f" | eval b = {s}, c = {s2}"; assign(rows, "b", g); assign(rows, "c", h)
        elif k < .7: s, g = econd(); q += f" | where {s}"; rows = [x for x in rows if g(x) is True]
        elif k < .8:
            fd, rx = r.choice([("url", r"h(?P<b>\d+)\.example\.com(?P<c>/\w+)?"), ("_raw", r"user(?P<b>[0-9]{2})"), ("ip", r"(?P<user>\d+)$")])
            q += f' | rex field={fd} "{rx}"'
            for x in rows:
                s = x[0].decode() if fd == "_raw" else x[1].get(fd); m = s is not None and re.search(rx, txt(s), re.A)
                for n, v in (m.groupdict() if m else {}).items(): x[1][n] = settle(v) if v is not None else x[1].get(n)
        elif k < .85: q += " | bin n span=500 as a"; assign(rows, "a", lambda x: None if x[1].get("n") is None or val(x[1]["n"]) is None else fl(val(x[1]["n"]) / 500) * 500)
        elif k < .9:
            q += " | rename user as who, ip as user"
            for x in rows: x[1]["who"] = x[1].pop("user", None); x[1]["user"] = x[1].pop("ip", None)
            q += " | rename user as ip, who as user"
            for x in rows: x[1]["ip"] = x[1].pop("user"); x[1]["user"] = x[1].pop("who")
        elif k < .95: q += " | fillnull value=zz user event"; [assign(rows, n, lambda x: x[1].get(n) if x[1].get(n) is not None else "zz") for n in ("user", "event")]
        elif not blocked: blocked = True; n = r.choice([50, 5000]); q += f" | sort {n} -n"; h = [x for x in rows if x[1].get("n") is not None]; rows = (sorted(h, key=lambda x: rank(x[1]["n"]), reverse=True) + [x for x in rows if x[1].get("n") is None])[:n]
    for _ in range(r.choice([1, 2, 3])): step()
    k = r.random(); fs = r.sample(["a", "b", "c", "user", "status", "event", "n"], 3)
    if k < .3: w = [[x[1].get(n) for n in fs] for x in rows]; return f"{q} | table {' '.join(fs)}", lambda a: differ(a, w), opt
    if k < .5:
        n = r.choice([1, 1, 3]); by = fs[:r.choice([1, 2])]; seen = {}; w = []
        for x in rows:
            t = tuple(None if x[1].get(b) is None else txt(x[1][b]) if isinstance(x[1][b], str) or x[1][b].denominator == 1 else x[1][b] for b in by)
            if None not in t: seen[t] = seen.get(t, 0) + 1; w += [[x[1].get(b) for b in by] + [x[1].get("ip")]] if seen[t] <= n else []
        return f"{q} | dedup {n if n > 1 else ''} {' '.join(by)} | table {' '.join(by)} ip", lambda a: differ(a, w), opt
    s, g = econd(); by = fs[:r.choice([0, 1, 1, 2])]; fn = [(r.choice(["values", "list", "first", "last", "earliest", "latest", "mode", "range", "var", "stdevp", "median", "p95", "p99.9", "p0"]), r.choice(["a", "b", "n", "status", "user", "ip"])) for _ in range(3)]
    fn = [("p50" if a in ("var", "stdevp") and b in "an" else a, b) for a, b in fn]; m = {}
    if blocked: fn = [(a if a not in ("first", "last", "list") else "values", b) for a, b in fn]
    for x in rows:
        t = [x[1].get(b) for b in by]
        if None not in t: m.setdefault(tuple((isinstance(settle(v), Fraction), settle(v)) if b in "abc" else (0, txt(v)) for b, v in zip(by, t)), (t, []))[1].append(x)
    if not by and not m: m[()] = ([], [])
    w = [[*t, sum(g(x) is True for x in v), *(more(a, b, v) for a, b in fn)] for t, v in sorted(m.values(), key=lambda y: [rank(v) for v in y[0]])]
    return f"{q} | stats count(eval({s})) {' '.join(f'{a}({b}) as x{j}' for j, (a, b) in enumerate(fn))}" + (f" by {' '.join(by)}" if by else ""), lambda a: differ(a, w), opt
def folded(i):
    f = r.choice(["user", "ip", "host", "url", "event", "path", "ua"]); v = some(f); k = r.random(); m = "".join(r.choice([low(c), c.upper() if c.isascii() else c]) for c in v)
    if k < .4 or "*" in v: q, g = f"{f}={q_(m)}", lambda x: f in x[1] and low(x[1][f]) == low(v)
    elif k < .5: q, g = f"{f}!={q_(m)}", lambda x: f in x[1] and low(x[1][f]) != low(v)
    elif k < .7: a = r.randrange(len(m) + 1); b = r.randrange(a, len(m) + 1); q, g = f"{f}={q_('*' + m[a:b] + '*')}", lambda x: f in x[1] and low(m[a:b]) in low(x[1][f])
    else:
        w = r.choice(["USER7", "Login", "NOTE", "alice", "iphone CPU", "kernel", "NOTE user3", "note*"][:7]); delim = r'[ \t,{}\[\]():=/?&;|<>"]'
        rx = re.compile(rf"(?:^|{delim}){re.escape(w)}(?:$|{delim})".encode(), re.I); keys = re.compile(rb'"[^"]*":'); q, g = q_(w), lambda x: bool(rx.search(keys.sub(b'""  ', x[0])))
        if " " in w: g = lambda x: w.lower().encode() + b" " in x[0].lower() + b" "
    w = [[x[3]] for x in L if g(x)]
    return f"{q} | table _pos", lambda a: differ(a, [[Fraction(p[0])] for p in w]), ("--ignore-case",)
# --- the newest rows, tables from a file, a summary of all fields
import csv, os
os.mkdir(f"{d}/lookups"); T1 = {}; T2 = [(ipaddress.ip_network(n), n, k) for n, k in (("10.0.0.0/16", "all"), ("10.0.1.0/24", "one"), ("10.0.1.128/25", "half"), ("10.0.2.7/32", "host"))]
with open(f"{d}/lookups/who.csv", "w", newline="", encoding="utf-8") as f:
    w = csv.writer(f); w.writerow(["name", "team", "note"])
    for i, u in enumerate(users):
        if i % 3: T1[u] = ("t" + str(i % 5), "" if i % 4 == 0 else 'a, "b"\n' + u); w.writerow([u, *T1[u]]); w.writerow([u, "second", "x"])
with open(f"{d}/lookups/nets.csv", "w", newline="") as f: w = csv.writer(f); w.writerow(["net", "kind"]); w.writerows((n, k) for _, n, k in T2)
def net(ip): return next((k for n, _, k in reversed(T2) if ipaddress.ip_address(ip) in n), None) if ip else None
def more_cases(i):
    q, f = expr(2); rows = [x for x in L if f(x)]; k = r.random(); opt = ("--lookups", f"{d}/lookups")
    if k < .4:
        n = r.choice([1, 5, 100, 3000]); up = r.random() < .3; second = r.random() < .3; h = [x for x in rows if x[2] is not None]
        if r.random() < .5:
            q += ' | where ip = "10.0.1.7" OR n > 500'; keep = lambda x: x[1].get("ip") == "10.0.1.7" or (num(x[1].get("n")) or 0) > 500
            h = [x for x in h if keep(x)]; rows = [x for x in rows if keep(x)]
        h.sort(key=lambda x: x[2] if up else -x[2]); w = [[Fraction(x[3])] for x in (h + [x for x in rows if x[2] is None])[:n]]
        return f"{q} | sort {'' if up else '-'}_time | head {n} | table _pos" if r.random() < .5 else f"{q} | sort {n} {'' if up else '-'}_time | table _pos", lambda a: differ(a, w), opt
    if k < .7:
        new = r.random() < .5; get = lambda x: T1.get(x[1].get("user"), (None, None)); v = lambda s: settle(s) if s else None
        w = [[x[1].get("event") if new and x[1].get("event") else v(get(x)[0]), v(get(x)[1]), net(x[1].get("ip"))] for x in rows]
        return f"{q} | lookup who name as user OUTPUT{'NEW' if new else ''} team as event, note | lookup nets.csv net as ip | table event note kind", lambda a: differ(a, w), opt
    fs = sorted({n for x in rows for n in x[1]})
    if r.random() < .3: q += " | rename user as who | eval two=2 | fields - ip"; rows = [(b, {("who" if a == "user" else a): c for a, c in e.items() if a != "ip"} | {"two": "2"}, t, p) for b, e, t, p in rows]; fs = sorted({n for x in rows for n in x[1]})
    def summary(a):
        if [x[0] for x in a["rows"]] != fs: return f"{[x[0] for x in a['rows']]}\n{fs}"
        for x in a["rows"]:
            v = [e[1][x[0]] for e in rows if x[0] in e[1]]; g = {}; n = [num(s) for s in v if num(s) is not None]
            for s in v: g[s] = g.get(s, 0) + 1
            w = [x[0], len(v), len(g) if x[3] else x[2], x[3], max(v, key=order), sum(n) / len(n) if n else None, min(v, key=order), len(n)]
            if not all(same(p, q) if isinstance(q, (str, type(None))) else same(p, Fraction(q)) for p, q in zip(x[1:8], w[1:])) or abs(x[2] - len(g)) > len(g) * .08 or not x[3] and len(g) < 5000: return f"{x[:8]}\n{w} {len(g)}"
            if x[3] and json.loads(x[8]) != [{"value": s, "count": c} for s, c in sorted(g.items(), key=lambda y: (-y[1], y[0].encode()))[:3]]: return f"{x[8]}"
    return f"{q} | fieldsummary maxvals=3", summary, opt
# --- several results in one: eventstats, streamstats, join, append
def total(fn, f, rows): v = agg(fn, f, rows) if fn in ("count", "dc", "sum", "avg", "min", "max") else more(fn, f, rows); return v if v is None or isinstance(v, (str, list)) else Fraction(v)
def combined(i):
    q, f = expr(2); rows = [(b, dict(e), t, p) for b, e, t, p in (x for x in L if f(x))]; k = r.random(); by = r.sample(["user", "status", "event", "net.zone", "ip"], r.choice([0, 1, 1, 2])); fns = ["count", "sum", "avg", "min", "max", "dc", "range", "median", "values", "last", "mode"]
    names = " ".join(repr(b) for b in by); group = lambda x: None if any(x[1].get(b) is None for b in by) else tuple(x[1][b] for b in by)
    if k < .3:
        fn = [(r.choice(fns), r.choice(["n", "user", "status", "ip"])) for _ in range(2)]; m = {}
        if r.random() < .3: n = r.choice([10, 2000]); q += f" | head {n}"; rows = rows[:n]
        for x in rows: m.setdefault(group(x), []).append(x)
        res = {g: [Fraction(len(v)), *(total(a, b, v) for a, b in fn)] for g, v in m.items() if g is not None}
        q += f" | eventstats count {' '.join(f'{a}({b}) as x{j}' for j, (a, b) in enumerate(fn))}" + (f" by {names}" if by else ""); w = [[Fraction(x[3]), *res.get(group(x), [None] * 3)] for x in rows]
        if r.random() < .5: q += " | where count > 20"; w = [x for x in w if x[1] is not None and x[1] > 20]
        return f"{q} | table _pos count x0 x1", lambda a: differ(a, w), ()
    if k < .7:
        kind = r.random(); cur = r.random() < .6; each = r.random() < .5; n = r.choice([1, 2, 5, 40]); span = r.choice([60, 600, 3600]); o = "" if cur else " current=false"; rev = kind > .7 and r.random() < .5
        fn = [(r.choice(fns[:7] if kind < .3 else fns), r.choice(["n", "user", "status", "ip", "f"])) for _ in range(2)]
        few = 1000 if kind < .3 else 3000; q += f" | head {few}"; rows = rows[:few]
        if kind > .7: q += f" | where isnotnull(_time) | sort 0 {'-' if rev else ''}_time"; rows = sorted((x for x in rows if x[2] is not None), key=lambda x: -x[2] if rev else x[2])
        if .3 <= kind <= .7: o += f" window={n}" + (" global=f" if each else "")
        elif kind > .7: o += f" time_window={span}s"
        w = []; seen = []; groups = {}
        for x in rows:
            g = group(x)
            if g is None: w.append([Fraction(x[3])] + [None] * 3); continue
            h = groups.setdefault(g, []); c = [(g, x)] if cur else []
            if kind < .3: v = h + [x] if cur else h
            elif kind <= .7: v = ((h + [x] if cur else h)[-n:]) if each else [y for a, y in (seen + c)[-n:] if a == g]
            else: v = [y for a, y in (seen + c) if a == g and abs(y[2] - x[2]) < span * 1000]
            v = list(v); w.append([Fraction(x[3]), Fraction(len(v)), *(total(a, b, v) for a, b in fn)]); h.append(x); seen.append((g, x))
            if kind > .7: seen = [y for y in seen if abs(y[1][2] - x[2]) < span * 1000]
            elif kind > .3: seen = seen[-n:]
        return f"{q} | streamstats{o} count {' '.join(f'{a}({b}) as x{j}' for j, (a, b) in enumerate(fn))}" + (f" by {names}" if by else "") + " | table _pos count x0 x1", lambda a: differ(a, w), ()
    q2, f2 = expr(2); other = [x for x in L if f2(x)]
    if k < .85:
        by = by or ["user"]; names = " ".join(repr(b) for b in by); left = r.random() < .5; m = {}
        for x in other:
            if group(x) is not None: m.setdefault(group(x), []).append(x)
        if r.random() < .5: sub = f"{q2} | stats count as n max(ip) as top by {names}"; g = {a: (Fraction(len(v)), total("max", "ip", v)) for a, v in m.items()}
        else: sub = f"{q2} | rename ip as top | fields {names} n top"; g = {a: (v[0][1].get("n"), v[0][1].get("ip") if "ip" not in by else None) for a, v in m.items()}; by = [b for b in by]
        if "ip" in by and "rename" in sub: sub = sub.replace("rename ip as top", "eval top=ip"); g = {a: (n, v[0][1].get("ip")) for (a, v), (n, _) in zip(m.items(), g.values())}
        w = [[Fraction(x[3]), *(g[group(x)] if group(x) in g else (x[1].get("n"), None))] for x in rows if left or group(x) in g]
        return f"{q} | join {'type=left ' if left else ''}{names} [search {sub}] | table _pos n top", lambda a: differ(a, w), ()
    a, b = ({}, {})
    for m, l in ((a, rows), (b, other)):
        for x in l:
            if x[1].get("user") is not None: m[x[1]["user"]] = m.get(x[1]["user"], 0) + 1
    w = [[u, Fraction(a[u]) if u in a else None, Fraction(b[u]) if u in b else None] for u in sorted(a.keys() | b.keys(), key=order)]
    return f'{q} | stats count as a by user | append [search {q2} | eval z="|]" | stats count as b by user] | stats sum(a) as a sum(b) as b by user', lambda x: differ(x, w), ()
# --- more groups than may be in memory: temporary files must not change the answer
def spilled(i):
    fns = ["count", "sum", "avg", "min", "max", "dc", "range", "median", "values", "list", "first", "last", "earliest", "latest", "mode", "var", "stdevp"]; q, _ = expr(1); by = r.choice(["n", "n user", "_pos", "url", "ip user", "ip"])
    q += " | stats count " + " ".join(f"{r.choice(fns)}({r.choice(['n', 'f', 'user', 'status', 'ip'])}) as x{j}" for j in range(3)) + f" by {by}"
    if r.random() < .4: q += r.choice([" | where count > 1", " | eval y = count . \"!\"", " | rename x0 as z | fields - x1", " | search x1=1* OR x2=*"])
    q += r.choice([" | head 40", " | sort 30 -count", " | sort -x2, count | head 25", " | sort x2 | head 7", " | stats count dc(x2) sum(count) max(x2)", " | stats count sum(count) by count", " | top 5 count", ""])
    limit = () if q.endswith("count") or "head" in q or "sort" in q else ("--limit", "50"); base = []
    def want(a):
        if not base: base.append(search("onecell", q, *limit))
        return None if a["truncated"] == base[0]["truncated"] else f"truncated {a['truncated']}", differ(a, [[Fraction(v) if isinstance(v, (int, float)) else v for v in x] for x in base[0]["rows"]])
    return q, lambda a: next((x for x in want(a) if x), None), (*limit, "--temp", d, "--max-held", r.choice(["4000", "9000"]), "--threads", r.choice(["1", "4"]))
for limit in (["--temp-max-gb", "0.0001"], ["--temp-keep-free-gb", "1e9"]):
    p = subprocess.run([B, "search", f"{d}/sealed", "| stats count by _pos", "--max-held", "4000", "--temp", d, *limit], capture_output=True, text=True)
    assert p.returncode == 1 and not p.stdout and "temporary" in p.stderr, (limit, p)
assert not [f for f in os.listdir(d) if f.endswith(".tmp")]
todo = [(folded if i % 10 == 9 else combined if i % 10 in (1, 6) else spilled if i % 10 == 4 else more_cases if i % 10 in (3, 7) else calc if i % 2 else case)(i) for i in range(rounds)]
with ThreadPoolExecutor(4) as ex:
    bad = [e for e in ex.map(lambda c: one(c[0], STORES, c[1], c[2]), todo) if e]
if bad: print(len(bad), "of", rounds, "differ"); print("\n\n".join(bad[:4])); sys.exit(1)
print("search: OK,", rounds, "random searches on", len(STORES), f"stores, {checks * 100 // rounds // len(STORES)} % with rows")
