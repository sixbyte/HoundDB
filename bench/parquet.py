"""Parquet+zstd baseline via DuckDB, one thread, same logs, same questions."""
import duckdb, os, time, statistics as st
os.makedirs("pq", exist_ok=True)
con = duckdb.connect(); con.execute("SET threads=1; SET preserve_insertion_order=true; SET TimeZone='UTC'")
def rchar(): return int(open("/proc/self/io").read().split()[1])
t = time.time()
con.execute("""CREATE TABLE signin AS SELECT * FROM read_json('data/signin.log', format='newline_delimited', columns={
 time:'TIMESTAMP', event:'VARCHAR', user:'VARCHAR', session:'UUID', ip:'VARCHAR', asn:'UINTEGER', country:'VARCHAR', app:'VARCHAR',
 result:'VARCHAR', mfa:'BOOLEAN', deviceId:'UUID', ua:'VARCHAR', latencyMs:'UINTEGER', correlationId:'UUID'})""")
con.execute(r"""CREATE TABLE proxy AS SELECT p.ts::TIMESTAMP ts, p.ip, p.usr, p.method, p.host, p.path, p.status::USMALLINT status, p.bytes::UINTEGER bytes, p.dur::UINTEGER dur, p.ua, p.hash, p.cat
 FROM (SELECT regexp_extract(l, '^(\S+)Z (\S+) (\S+) (\S+) https://([^/ ]+)(\S*) (\d+) (\d+) (\d+) "([^"]*)" (\S+) (\S+)$',
   ['ts','ip','usr','method','host','path','status','bytes','dur','ua','hash','cat']) p
 FROM read_csv('data/proxy.log', columns={l:'VARCHAR'}, delim='\x01', quote='', escape='', header=false, auto_detect=false))""")
print("load rows", con.execute("select (select count(*) from signin),(select count(*) from proxy where host<>'')").fetchone(), f"{time.time()-t:.1f}s")
for tb in ("signin", "proxy"):
    for v in ("V1", "V2"):
        for rg in (40960, 122880):
            for lv in (3, 19) if (v, rg) == ("V2", 122880) else (3,):
                f = f"pq/{tb}_{v}_{rg}_{lv}.parquet"; t = time.time()
                con.execute(f"COPY {tb} TO '{f}' (FORMAT parquet, COMPRESSION zstd, COMPRESSION_LEVEL {lv}, PARQUET_VERSION {v}, ROW_GROUP_SIZE {rg})")
                print("size", f, os.path.getsize(f), f"write {time.time()-t:.1f}s")
def run(name, sql, n=11):
    fresh, warm = [], []
    for _ in range(n):
        t = time.perf_counter(); c = duckdb.connect(); c.execute("SET threads=1; SET enable_external_file_cache=false")
        b = rchar(); t = time.perf_counter(); r = c.execute(sql).fetchall(); fresh.append(time.perf_counter() - t); by = rchar() - b; c.close()
    c = duckdb.connect(); c.execute("SET threads=1; SET parquet_metadata_cache=true"); 
    for _ in range(n + 1): t = time.perf_counter(); c.execute(sql).fetchall(); warm.append(time.perf_counter() - t)
    print(f"{name}: rows={len(r)} fresh={st.median(fresh)*1e3:.2f}ms warm={st.median(warm[1:])*1e3:.2f}ms bytes={by}" + (f" value={r[0][0]}" if len(r) == 1 else ""))
    return r
HUNT = """WITH e AS (SELECT session s, time t, event k, asn a, result r FROM '{f}'),
 s1 AS (SELECT s, min(t) t1, arg_min(a, t) a1 FROM e WHERE k='SignIn' AND r='success' GROUP BY s),
 s2 AS (SELECT e.s, min(t) t2, arg_min(a, t) a2 FROM e JOIN s1 USING(s) WHERE t > t1 AND a <> a1 GROUP BY e.s),
 s3 AS (SELECT e.s, min(t) t3, any_value(a2) a2 FROM e JOIN s2 USING(s) WHERE k='New-InboxRule' AND a = a2 AND t >= t2 GROUP BY e.s)
 SELECT e.s::VARCHAR FROM e JOIN s3 USING(s) WHERE k='MailSend' AND a = a2 AND t >= t3 AND t <= t3 + INTERVAL 1 DAY GROUP BY e.s HAVING count(*) >= 20"""
for rg in (40960, 122880):
    s, p = f"pq/signin_V2_{rg}_3.parquet", f"pq/proxy_V2_{rg}_3.parquet"
    print("--- row group", rg)
    for n, q in {"ip": f"SELECT * FROM '{s}' WHERE ip='198.51.100.77'", "uuid": f"SELECT * FROM '{s}' WHERE correlationId='deadbeef-0000-4000-8000-00000000beef'",
        "user": f"SELECT * FROM '{s}' WHERE user='u00042@corp.example.co.jp'", "absent ip": f"SELECT * FROM '{s}' WHERE ip='192.0.2.99'",
        "domain": f"SELECT * FROM '{p}' WHERE host='cdn-update-check.badsite.test'", "sha256": f"SELECT * FROM '{p}' WHERE hash='{'bad0'*16}'",
        "proxy user": f"SELECT * FROM '{p}' WHERE usr='u00042'", "absent domain": f"SELECT * FROM '{p}' WHERE host='nothere.invalid'",
        "count": f"SELECT count(*) FROM '{s}' WHERE event='New-InboxRule'"}.items(): run(n, q)
    r = run("hunt", HUNT.format(f=s))
mine = {l.split("\t")[0] for l in open("db/verdicts.tsv") if "Alert" in l}
print("hunt sets equal:", mine == {x[0] for x in r}, len(mine))
