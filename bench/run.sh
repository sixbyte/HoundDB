#!/usr/bin/env bash
# Rebuild everything and print all measurements. Needs: cargo, python3, pip install duckdb
set -euo pipefail
cd "$(dirname "$0")/.."
cargo build --release 2>&1 | tail -1
mkdir -p data db; rm -rf db/signin db/proxy; [ -f data/proxy.log ] || ./target/release/gen data 25500 1900000
R=./target/release/hounddb
echo "== hostile input"; python3 tests/hostile.py
for l in signin proxy; do echo "== $l"; $R ingest data/$l.log db/$l; $R verify data/$l.log db/$l; done
BAD=$(printf 'bad0%.0s' {1..16})
echo "== crash tests"
./target/release/crash power 2000 1 2>/dev/null; ./target/release/crash rot 1500 1 2>/dev/null; ./target/release/crash rot 1500 1 3 2>/dev/null
for k in wal dir part manifest; do ./target/release/crash power 200 1 $k 2>/dev/null; done
python3 tests/kill.py 1
echo "== feed"; python3 tests/feed.py 1
echo "== receiving"; python3 bench/receive.py
echo "== boundaries"; python3 tests/boundary.py
echo "== merging"; python3 bench/merge.py data/signin.log 192.0.2.99 deadbeef-0000-4000-8000-00000000beef 198.51.100.77
echo "== search"
$R find db/signin 198.51.100.77 deadbeef-0000-4000-8000-00000000beef u00042@corp.example.co.jp 192.0.2.99
$R find db/proxy cdn-update-check.badsite.test $BAD u00042 nothere.invalid
$R count db/signin event New-InboxRule; $R count db/signin ip 198.51.100.77
OUT=db/verdicts.tsv $R hunt db/signin
echo "== grep cross-check"
check() { a=$(grep -F "$2" data/$1.log | sort | md5sum); b=$(SHOW=1 $R find db/$1 "$2" | tail -n +2 | sort | md5sum); [ "$a" = "$b" ] && echo "match $1 $2" || { echo "DIFF $1 $2"; exit 1; }; }
check signin 198.51.100.77; check signin deadbeef-0000-4000-8000-00000000beef; check signin u00042@corp.example.co.jp
check proxy cdn-update-check.badsite.test; check proxy $BAD; check proxy u00042
echo "== AiTM verdicts by label"
T=$'\t'; join -t"$T" -a1 -e None -o 1.3,2.2 <(sort data/truth.tsv) <(sort db/verdicts.tsv) | sort | uniq -c
echo "unlabelled sessions flagged: $(join -t"$T" -v2 <(sort data/truth.tsv) <(sort db/verdicts.tsv) | wc -l)"
echo "== Parquet + zstd (DuckDB)"; python3 bench/parquet.py
echo "== CPU and memory"; python3 bench/resources.py
