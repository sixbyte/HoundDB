"""CPU seconds and peak RSS of each task, each in its own process."""
import os, subprocess, sys, statistics as st
R = "target/release/hounddb"; PY = sys.executable
def m(name, cmd, n=3):
    o = []
    for _ in range(n):
        subprocess.run(['rm', '-rf', 'db/tmp'])
        p = subprocess.Popen(cmd, stdout=subprocess.DEVNULL, stderr=subprocess.PIPE)
        err = p.stderr.read(); _, s, u = os.wait4(p.pid, 0)
        if s: print(name, "FAILED", err[-300:]); return
        o.append((u.ru_utime + u.ru_stime, u.ru_maxrss / 1024))
    print(f"{name:44s} cpu={st.median(x[0] for x in o):7.3f}s rss={st.median(x[1] for x in o):7.0f}MB", flush=True)
def d(sql, mem=None, pre=""): return [PY, "-c", f"import duckdb\nc=duckdb.connect()\nc.execute('SET threads=1')\n" + (f"c.execute(\"SET memory_limit='{mem}'\")\n" if mem else "") + pre + f"c.execute({sql!r}).fetchall()"]
COL = "{time:'TIMESTAMP',event:'VARCHAR',user:'VARCHAR',session:'UUID',ip:'VARCHAR',asn:'UINTEGER',country:'VARCHAR',app:'VARCHAR',result:'VARCHAR',mfa:'BOOLEAN',deviceId:'UUID',ua:'VARCHAR',latencyMs:'UINTEGER',correlationId:'UUID'}"
COPY = f"COPY (SELECT * FROM read_json('data/signin.log',format='newline_delimited',columns={COL})) TO 'pq/tmp.parquet' (FORMAT parquet, COMPRESSION zstd, COMPRESSION_LEVEL 3, PARQUET_VERSION V2, ROW_GROUP_SIZE 40960)"
PROXY = r"""COPY (SELECT p.ts::TIMESTAMP ts, p.ip, p.usr, p.method, p.host, p.path, p.status::USMALLINT status, p.bytes::UINTEGER bytes, p.dur::UINTEGER dur, p.ua, p.hash, p.cat FROM (SELECT regexp_extract(l, '^(\S+)Z (\S+) (\S+) (\S+) https://([^/ ]+)(\S*) (\d+) (\d+) (\d+) "([^"]*)" (\S+) (\S+)$', ['ts','ip','usr','method','host','path','status','bytes','dur','ua','hash','cat']) p FROM read_csv('data/proxy.log', columns={l:'VARCHAR'}, delim='\x01', quote='', escape='', header=false, auto_detect=false))) TO 'pq/tmp.parquet' (FORMAT parquet, COMPRESSION zstd, COMPRESSION_LEVEL 3, PARQUET_VERSION V2, ROW_GROUP_SIZE 40960)"""
S = "pq/signin_V2_40960_3.parquet"; P = "pq/proxy_V2_40960_3.parquet"
sys.path.insert(0, "bench")
HUNT = open("bench/parquet.py").read().split('HUNT = """')[1].split('"""')[0].format(f=S)
m("python only", [PY, "-c", "pass"]); m("duckdb idle (python binding)", d("SELECT 1"))
m("hounddb ingest signin", [R, "ingest", "data/signin.log", "db/tmp"]); m("duckdb ingest signin", d(COPY)); m("duckdb ingest signin, limit 256MB", d(COPY, "256MB"))
m("hounddb ingest proxy", [R, "ingest", "data/proxy.log", "db/tmp"]); m("duckdb ingest proxy", d(PROXY))
# hounddb repeats each query 11 times per process, so the CPU column covers 11 runs (hunt: 22)
m("hounddb find ip (x11)", [R, "find", "db/signin", "198.51.100.77"]); m("duckdb find ip (x1)", d(f"SELECT * FROM '{S}' WHERE ip='198.51.100.77'"))
m("hounddb find domain (x11)", [R, "find", "db/proxy", "cdn-update-check.badsite.test"]); m("duckdb find domain (x1)", d(f"SELECT * FROM '{P}' WHERE host='cdn-update-check.badsite.test'"))
m("hounddb find proxy user (x11)", [R, "find", "db/proxy", "u00042"]); m("duckdb find proxy user (x1)", d(f"SELECT * FROM '{P}' WHERE usr='u00042'"))
m("hounddb hunt (x22)", [R, "hunt", "db/signin"]); m("duckdb hunt (x1)", d(HUNT))
