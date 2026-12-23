"""Real logs against Parquet+zstd (DuckDB, one thread). usage: real.py <dir with bluecoat.log and zeek.log>
Source: github.com/jzadeh/aktaion2, data/logs_proxy_format/benign and data/logs_bro_format/benign (Apache-2.0)."""
import duckdb, os, re, statistics as st, subprocess, sys, time
D = sys.argv[1]; B = "target/release/hounddb"; con = duckdb.connect(); con.execute("SET threads=1; SET TimeZone='UTC'"); os.makedirs("db/real", exist_ok=True)
def sh(*a): return subprocess.run(a, capture_output=True, text=True).stdout.strip()
COLS = {"bluecoat": dict(delim=" ", quote='"', n=22), "zeek": dict(delim="\t", quote="", n=27)}
Q = {"bluecoat": ["games.maktoob.com", "www.facebook.com", "no-such-host.example", "user_142"], "zeek": ["cdn.intermarkets.net", "no-such-host.example", "Ckysfn24OwzeDnYM9g"]}
def rchar(): return int(open("/proc/self/io").read().split()[1])
for n, c in COLS.items():
    src = f"{D}/{n}.log"; sh("rm", "-rf", f"db/real/{n}"); print("==", n, os.path.getsize(src)); print(sh(B, "ingest", src, f"db/real/{n}")); print(sh(B, "verify", src, f"db/real/{n}"))
    names = ", ".join(f"'c{i}': 'VARCHAR'" for i in range(c["n"]))
    con.execute(f"CREATE TABLE l AS SELECT * FROM read_csv('{src}', columns={{'l':'VARCHAR'}}, delim='\x02', quote='', escape='', header=false, auto_detect=false, max_line_size=10000000)")
    con.execute(f"CREATE TABLE p AS SELECT * FROM read_csv('{src}', columns={{{names}}}, delim='{c['delim']}', quote='{c['quote']}', escape='', header=false, auto_detect=false, ignore_errors=true, null_padding=true, strict_mode=false)")
    # Give numeric columns their type, as a careful user would.
    sel = []
    for i in range(c["n"]):
        ok = con.execute(f"SELECT count(c{i}) > 0 AND bool_and(COALESCE(TRY_CAST(c{i} AS BIGINT)::VARCHAR = c{i}, false)) FROM p WHERE c{i} IS NOT NULL").fetchone()[0]
        sel.append(f"c{i}::BIGINT AS c{i}" if ok else f"c{i}")
    print("rows: lines", con.execute("SELECT count(*) FROM l").fetchone()[0], "parsed", con.execute("SELECT count(*) FROM p").fetchone()[0])
    for t, s in (("l", "l"), ("p", ", ".join(sel))):
        for rg in (40960, 122880):
            f = f"db/real/{n}_{t}_{rg}.parquet"; con.execute(f"COPY (SELECT {s} FROM {t}) TO '{f}' (FORMAT parquet, COMPRESSION zstd, COMPRESSION_LEVEL 3, PARQUET_VERSION V2, ROW_GROUP_SIZE {rg})"); print("  parquet", {"l": "raw lines", "p": "columns"}[t], rg, os.path.getsize(f))
    txt = [f"c{i}" for i in range(c["n"]) if sel[i] == f"c{i}"]
    for q in Q[n]:
        print("  ", sh(B, "find", f"db/real/{n}", q))
        for name, f, w in (("raw lines", f"db/real/{n}_l_40960.parquet", f"contains(l, '{q}')"), ("columns", f"db/real/{n}_p_40960.parquet", " OR ".join(f"contains({x}, '{q}')" for x in txt))):
            T = []
            for _ in range(5):
                k = duckdb.connect(); k.execute("SET threads=1; SET enable_external_file_cache=false"); b = rchar(); t = time.perf_counter(); r = k.execute(f"SELECT * FROM '{f}' WHERE {w}").fetchall(); T.append(time.perf_counter() - t); b = rchar() - b
            print(f"      parquet {name}: rows={len(r)} time={st.median(T)*1e3:.1f}ms bytes={b}")
    con.execute("DROP TABLE l; DROP TABLE p")
