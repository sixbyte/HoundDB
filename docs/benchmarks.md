# Benchmarks

**English** · [日本語](benchmarks.ja.md) · [Back to the README](../README.md)

Most measurements use synthetic logs; two real logs were also compared.

Contents: [Comparison](#comparison-with-duckdb-and-parquet) · [Other measurements](#other-measurements) · [Run them again](#run-them-again)

## Comparison with DuckDB and Parquet

Baseline: DuckDB 2.0.1 on typed Parquet v2 + zstd level 3.

| | Result |
|---|---|
| Real logs, text anywhere in the line | HoundDB is 2.4 to 7 times faster; Parquet gets faster when the right column is known |
| Synthetic logs, rare values (IP, UUID, domain, hash) | HoundDB is 2 to 11 times faster |
| Synthetic logs, a user spread over the whole log | Similar speed |
| Aggregations (4 threads) | HoundDB is faster in 6 of 9, 1.1 to 1.4 times slower in 3; on 1 thread it is faster in 5 and up to 1.8 times slower in the others |
| Peak memory | HoundDB uses less: 71-99 MB against 155-195 MB for ingest |
| Size | Mixed: 4-6 % smaller for the proxy logs, equal for sign-in and 37 % larger for Zeek logs |
| Size when the original log must stay recoverable | HoundDB is clearly smaller for the proxy and sign-in logs, but larger for Zeek |
| SQL, ecosystem, maturity | DuckDB wins clearly: HoundDB has a small [SPL-like search](search.md) only |

Choose DuckDB and Parquet for general analysis. HoundDB is only interesting when exact-value searches run constantly, or when the original log must stay recoverable.

### Real logs

From [aktaion2](https://github.com/jzadeh/aktaion2) (Apache-2.0): a sanitized Blue Coat proxy log and Zeek HTTP logs.
The logs are not included here. `bench/real.py <dir>` repeats the comparison; full output is in `bench/real.txt`.

| Log | Raw | HoundDB, all layers | Parquet, columns | Parquet, raw lines |
|---|---|---|---|---|
| Blue Coat proxy | 512.0 MB | 28.4 MB | 30.3 MB | 47.5 MB |
| Zeek HTTP | 35.4 MB | 5.5 MB | 4.0 MB | 4.5 MB |

Only HoundDB and the raw-line Parquet file can return the original bytes.

| Search anywhere in the line | Rows | HoundDB | Parquet, columns | Parquet, raw lines |
|---|---|---|---|---|
| Blue Coat, common host | 46,083 | 125 ms | 366 ms | 411 ms |
| Blue Coat, less common host | 4,511 | 102 ms | 248 ms | 363 ms |
| Blue Coat, absent host | 0 | 0.02 ms | 249 ms | 418 ms |
| Zeek, common host | 10,013 | 15 ms | 70 ms | 41 ms |
| Zeek, one connection id | 4 | 5 ms | 33 ms | 33 ms |

Parquet has to test every text column here. If the right column is known in advance, it is faster than shown.
Row counts are HoundDB's. For the two Blue Coat hosts, Parquet returns 1 and 17 rows more, because it also matches the text inside longer words.
Eighty-two random texts from these logs returned exactly the lines that a reference regular expression finds.

### Speed on synthetic logs

One thread, warm OS page cache, medians of 11 runs including opening the store.
Parquet uses 40,960-row groups: clearly faster than 122,880 on the rare-value and sign-in user searches, and similar or slightly slower on the rest.

| Query | Rows | HoundDB | Parquet | Bytes read, HoundDB / Parquet |
|---|---|---|---|---|
| Rare IP | 5 | 3.6 ms | 7.6 ms | 1.2 / 5.9 MB |
| Unique UUID | 1 | 0.9 ms | 9.8 ms | 0.9 / 20.6 MB |
| Rare domain | 7 | 8.3 ms | 29.5 ms | 3.8 / 12.1 MB |
| Rare SHA-256 | 3 | 3.6 ms | 14.4 ms | 1.6 / 5.2 MB |
| User, sign-in | 265 | 4.8 ms | 9.1 ms | 3.6 / 5.9 MB |
| User, proxy | 5,199 | 200 ms | 192 ms | 59.3 / 72.6 MB |
| Absent IP or domain | 0 | 0.02 ms | 2.0-3.3 ms | 0.01-0.02 / 0.2-1.2 MB |
| Count by event type | - | 0.02 ms | 3.9 ms | 0.002 / 0.4 MB |

DuckDB times include general SQL overhead that this single-purpose tool does not have.
Times depend on the machine: a second run on a slower one gave 1.5 to 9 times for rare values, with the same rows found.

### Size of synthetic logs (MB)

| Log | Raw | HoundDB, rules + residual | HoundDB, all layers | Parquet, best at zstd-3 | Parquet, zstd-19 |
|---|---|---|---|---|---|
| Sign-in (JSON) | 551.2 | 25.6 | 31.9 | 32.0 | 31.2 |
| Proxy (URL) | 527.0 | 59.4 | 65.8 | 69.6 | 64.5 |

The proxy figure of 69.6 uses 122,880-row groups. The 40,960-row file used for the speed table is 73.8 MB.

Parquet splits a line into columns and does not promise to give back the original bytes. If the original is kept as evidence, it has to be stored as well:

| Log | HoundDB | Parquet + original log in zstd-3 |
|---|---|---|
| Sign-in | 31.9 | 32.0 + 49.7 = 81.7 |
| Proxy | 65.8 | 69.6 + 104.0 = 173.6 |

Stronger compression of the original would narrow this gap. On the real Zeek log, Parquet with raw lines alone is smaller than HoundDB.

### CPU and peak memory

DuckDB figures include about 15 MB of Python. "First version" is HoundDB before optimization.

| Task | HoundDB, first version | HoundDB | DuckDB |
|---|---|---|---|
| Ingest sign-in | 2.29 s, 602 MB | 1.51 s, 71 MB | 2.62 s, 155 MB |
| Ingest proxy | 3.02 s, 549 MB | 3.82 s, 99 MB | 10.42 s, 195 MB (parses with a regular expression, which is a handicap) |
| Search | 14-24 MB | 15 MB | 71-88 MB |

Seconds are CPU time; HoundDB and DuckDB were measured again on a slower machine than the first version. Elapsed time of an ingest, best of four runs on that machine:

| Log | Before parallel ingest | 1 thread | 2 threads (default) | 4 threads |
|---|---|---|---|---|
| Sign-in | 1.41 s, 62 MB | 1.43 s, 55 MB | 0.95 s, 73 MB | 0.62 s, 125 MB |
| Proxy | 3.94 s, 94 MB | 3.44 s, 71 MB | 1.93 s, 100 MB | 1.22 s, 177 MB |

The stored bytes do not depend on the number of threads.

## Other measurements

### Receiving

128 MB parts, 1 MB batches, local client

| Log | Acknowledged | Fully sealed | CPU | Memory | Stored |
|---|---|---|---|---|---|
| Sign-in, 551 MB | 643 MB/s | 293 MB/s | 2.4 s | 77 MB | 36.2 MB |
| Proxy, 527 MB | 637 MB/s | 185 MB/s | 4.8 s | 99 MB | 71.8 MB |

Acknowledged speed is a burst figure: in the long run, receiving slows down to the sealing speed.
Single-line batches sent one at a time are acknowledged in 0.14 ms (median), 0.48 ms (99th percentile).
This is a virtual disk, which may acknowledge syncs from a cache. Physical disks will be slower.

### Merging

The 551 MB sign-in log received as 324 small parts (64 KB cells, to imitate a large store), then merged to 31 in 0.8 s:

| Query | Before | After |
|---|---|---|
| Absent IP | 2.6 ms | 0.5 ms |
| Unique UUID | 2.9 ms | 0.7 ms |
| Count by event type | 3.6 ms | 0.5 ms |

### Fault tests

`crash`, `tests/kill.py`

| Test | Cases | Result |
|---|---|---|
| Simulated power loss, two thirds with a second failure during recovery, merges included | 10,000 | No acknowledged batch lost, duplicated or reordered; search and counts agree with the data |
| The same while the oldest parts are removed | 2,000 | Nothing removed too early, no position changed |
| Bit flips, truncated and deleted files, with and without merged parts | 9,000 | Every answer correct or flagged |
| `kill -9` while two clients send | 48 | All data byte-identical |
| Same power-loss test with one kind of sync removed on purpose | 4 kinds | Each one detected |

### Cell size

before checksums were added; 2.1-2.2 GB logs

| Cell | Proxy total | Ingest memory | Rare IP | Rare domain |
|---|---|---|---|---|
| 16 MB | 264 MB | 85-102 MB | 3.6 ms | 8.8 ms |
| 32 MB | 247 MB | 137-139 MB | 7.0 ms | 13.4 ms |
| 64 MB | 236 MB | 207-242 MB | 14.1 ms | 25.1 ms |
| 128 MB | 224 MB | 360-441 MB | 27.6 ms | 41.3 ms |

16 MB is the default. Sign-in totals change by only 2.5 % over this range.

### Correctness

- Both logs restore byte for byte, as do damaged lines, random bytes, a new format on every line, and odd integers, unpaired quotes and a 40 MB line.
- Six searches return exactly the lines `grep` finds.

### Source of the numbers

- `bench/results.txt` is the output of one `bench/run.sh` run, `bench/real.txt` is the comparison on real logs, and `bench/cell_size.txt` is the cell-size run. All were recorded under the project's earlier name, `rulestore`, when correlation and its timeline layer were still part of the store. The sign-in size of 32.0 MB was measured after they were removed. The ingest and receiving figures and `bench/search.txt` were measured with the current code.
- `bench/run.sh` runs a shorter fault test: 2,000 power-loss cases, 3,000 damage cases and one `kill -9` round. The larger counts above come from separate runs.
- The first-version figures and the zstd-3 size of the original logs were measured separately and are not in those files.

## Run them again

```sh
pip install duckdb xxhash && bench/run.sh                    # creates about 1.08 GB of synthetic logs
python3 bench/real.py <dir with bluecoat.log and zeek.log>   # logs from aktaion2
```
