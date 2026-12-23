"""The nine aggregations of docs/search.md: HoundDB against DuckDB on Parquet. Results must be equal. Run after bench/parquet.py."""
import duckdb, json, os, statistics as st, subprocess, sys, time
from decimal import Decimal
H = "target/release/hounddb"; T = [int(x) for x in sys.argv[1:]] or [1, 4]
open("db/fields.conf", "w").write('line proxy = <time> <ip> <user> <method> <url> <status> <bytes> <dur> "<ua>" <hash> <cat>\nfield url = <scheme>://<host>/<path>\nfield url = <scheme>://<host>\n')
S, P = "pq/signin_V2_%d_3.parquet", "pq/proxy_V2_%d_3.parquet"; hour = "time_bucket(INTERVAL 1 HOUR, %s)"
Q = [("count by country", "signin", "| stats count by country", S, "country, count(*)", "true"),
 ("failed sign-ins by user", "signin", "result!=success | stats count by user", S, "user, count(*)", "result<>'success'"),
 ("latency by app", "signin", "| stats count sum(latencyMs) max(latencyMs) by app", S, "app, count(*), sum(latencyMs), max(latencyMs)", "true"),
 ("events per hour", "signin", "| timechart span=1h limit=0 count by event", S, hour % "time" + ", event, count(*)", "true"),
 ("iPhone by user", "signin", "ua=*iPhone* | stats count by user", S, "user, count(*)", "ua LIKE '%iPhone%'"),
 ("5xx bytes by host", "proxy", "status>=500 | stats count sum(bytes) max(bytes) by host", P, "host, count(*), sum(bytes), max(bytes)", "status>=500"),
 ("bytes by user", "proxy", "| stats count sum(bytes) max(bytes) by user", P, "usr, count(*), sum(bytes), max(bytes)", "true"),
 ("login URLs by host", "proxy", "url=*login* | stats count by host", P, "host, count(*)", "(host LIKE '%login%' OR path LIKE '%login%')"),
 ("status per hour", "proxy", "| timechart span=1h limit=0 count sum(bytes) max(bytes) by status", P, hour % "ts" + ", status::VARCHAR, count(*), sum(bytes), max(bytes)", "true")]
def flat(a):
    """A timechart as one row per interval and series, like GROUP BY."""
    c = [x["name"] for x in a["columns"]]; out = {}
    if c[0] != "_time": return {tuple(r) for r in a["rows"]}
    names = [x.rsplit(": ", 1) if ": " in x else ("count", x) for x in c[1:]]; fs = list(dict.fromkeys(n[0] for n in names))
    for r in a["rows"]:
        for (f, s), v in zip(names, r[1:]): out.setdefault((r[0], s), {})[f] = v
    return {(*k, *(v[f] for f in fs)) for k, v in out.items() if v["count"]}
print(f"{'':24}" + "".join(f"{f'{t} thread' + 's' * (t > 1):>22}" for t in T)); bad = 0
for name, log, spl, f, cols, where in Q:
    line = ""
    for t in T:
        p = subprocess.run([H, "search", f"db/{log}", spl, "--json", "--time", "--limit", "0", "--threads", str(t), "--fields", "db/fields.conf"], capture_output=True, text=True, check=True)
        mine = float(p.stderr.split("ms")[0].split("=")[1]); best = []
        for rg in (40960, 122880):
            sql = f"SELECT {cols} FROM '{f % rg}' WHERE {where} GROUP BY ALL"; ts = []
            for _ in range(11):
                c = duckdb.connect(); c.execute(f"SET threads={t}; SET enable_external_file_cache=false; SET TimeZone='UTC'")
                a = time.perf_counter(); r = c.execute(sql).fetchall(); ts.append((time.perf_counter() - a) * 1e3); c.close()
            best.append(st.median(ts))
        iso = lambda v: v.strftime("%Y-%m-%dT%H:%M:%S.000Z") if hasattr(v, "strftime") else int(v) if isinstance(v, Decimal) else v
        if flat(json.loads(p.stdout)) != {tuple(iso(v) for v in x) for x in r}: bad += 1; line += "  RESULTS DIFFER"
        line += f"{mine:9.1f} /{min(best):7.1f} ms"
    print(f"{name:24}{line}", flush=True)
print("equal results" if not bad else "DIFFERENT RESULTS"); sys.exit(bad > 0)
