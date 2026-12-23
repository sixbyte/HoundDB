# HoundDB

[日本語](#日本語)

A compressed, append-only log database for threat hunting, written in Rust.

HoundDB stores **the rules that generate the data, plus what the rules cannot explain**.
The same rules are used for compression, for skipping data during search, and for answering counts.
The original log can always be restored byte for byte.

> **Status: experiment.** Not for production, and not evidence of real-world detection quality. Most measurements use synthetic logs; two real logs were also compared (see [Limits](#limits)).

Contents: [Comparison](#comparison-with-duckdb-and-parquet) · [How it works](#how-it-works) · [Durability](#durability) · [Usage](#usage) · [Other measurements](#other-measurements) · [Limits](#limits)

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
| SQL, ecosystem, maturity | DuckDB wins clearly: HoundDB has a small [SPL-like search](docs/search.md) only |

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
| Sign-in (JSON) | 551.2 | 25.7 | 32.0 | 32.0 | 31.2 |
| Proxy (URL) | 527.0 | 60.3 | 66.8 | 69.6 | 64.5 |

The proxy figure of 69.6 uses 122,880-row groups. The 40,960-row file used for the speed table is 73.8 MB.

Parquet splits a line into columns and does not promise to give back the original bytes. If the original is kept as evidence, it has to be stored as well:

| Log | HoundDB | Parquet + original log in zstd-3 |
|---|---|---|
| Sign-in | 32.0 | 32.0 + 49.7 = 81.7 |
| Proxy | 66.8 | 69.6 + 104.0 = 173.6 |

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

## How it works

A store is a set of immutable parts, a receive log, and a manifest that says which of them exist.

| Layer | File | Content |
|---|---|---|
| Residual | `part-*/cells.bin` | Values the rules cannot predict, as typed zstd blocks; ids are kept uncompressed in checksummed pages and read by row |
| Rules | end of each cell in `cells.bin` | Line skeletons, constants, dictionaries shared by similar columns, column dependencies |
| Map | `part-*/map.bin` | Bit-sliced membership filter, 30 bits per key, seeded per store |
| Summary | `part-*/summary.bin` | Value counts per JSON key for every 64 cells |
| Receive log | `wal-*` | Batches not yet turned into a part; searchable at once |
| Manifest | `MANIFEST-*.a`, `.b` | Parts, file hashes, consumed log position, last batch per client; written twice |

Skeletons are discovered from quoting and delimiters, without a log-format definition.

## Durability

1. A batch is acknowledged only after it is synced to the receive log. Batches that arrive together share one sync.
2. When a log is full or old enough, it becomes a part. All its files are synced first.
3. One manifest switch then publishes the part, the consumed log position, and the client positions.
4. Only after that is the log deleted.

Small neighbouring parts are joined in the background (8 at a time by default). Cells are copied, filters are joined
without hashing any key again, and one manifest switch replaces the sources. Receiving continues meanwhile.

Clients number their batches, so resending after a failure never creates duplicates.
Every block, page and file is checksummed. Damage is reported and never returned as data; undamaged cells stay readable.
A damaged filter makes a search slower, not incomplete. `scrub <store> <replica>` replaces damaged files with verified copies.

This covers crashes and damaged files on one machine. Replication is not included.

## Usage

```sh
cargo build --release
mkdir -p data && ./target/release/gen data 25500 1900000   # synthetic logs, about 1.08 GB
H=./target/release/hounddb

$H ingest data/signin.log store     # append a file as one part; [cell_mb] [threads] may follow
$H find   store 198.51.100.77       # text between delimiters; SHOW=1 prints the lines
$H count  store event New-InboxRule
$H search store 'result!=success | stats count by user | sort -count'   # SPL-like, see docs/search.md
$H dump   store                     # original bytes
$H verify data/signin.log store     # compare with the original file
$H info   store
$H merge  store [fan]               # join small parts; the server also does this by itself
$H scrub  store [replica]           # check, and repair from a copy
```

Receiving logs over TCP, in two terminals:

```sh
$H serve store2 127.0.0.1:7000 [part_mb] [cell_mb] [max_age_s] [merge_fan] --keep-days 90 --max-gb 500
$H send  127.0.0.1:7000 1 data/signin.log                  # 1 = client id
```

**Removing old logs.** Without these options nothing is ever removed. `serve` checks every few seconds; `expire` does it once, for a store that no server is using.

| Option | Meaning |
|---|---|
| `--keep-days n` | remove a part when its newest line arrived more than `n` days ago |
| `--max-gb n` | remove the oldest parts until the store is not larger than this |
| `--guard file` | remove nothing from the position in this file on: a plain number, or JSON with `keep_from`. While the file cannot be read, nothing is removed |
| `--min-free-gb n` | `serve`: refuse new data below this much free space. At least enough to store everything already acknowledged (251 MB with the default sizes) |
| `--dry-run` | `expire`: only show what would be removed |

Parts are removed whole, oldest first, by **arrival time** as told by the system clock, not by the time inside the lines. A guard wins over both limits, so a reader that stands still lets the store grow. Removal cannot be undone. Stores that had parts removed cannot be opened by older versions.

**Full disk.** The server refuses new batches with status 2 and goes on by itself once there is space. Senders keep the batch and try again. Searches and the feed keep working. If something else uses up the last bytes, the server stops; nothing acknowledged is lost, and it has to be started again.

Handing all lines on to another program, such as the correlation engine HoundTrace, in order and resumable at any position:

```sh
$H feed store2 127.0.0.1:7001
$H tail 127.0.0.1:7001 [position|end] [store_id]
```

Searching, aggregating and field definitions are described in [docs/search.md](docs/search.md).
The protocol and the rules for a reader of the feed are in [docs/feed.md](docs/feed.md).

Exit code 2 means that the answer is incomplete because stored data is damaged.

To run the tests and the comparison again:

```sh
pip install duckdb xxhash && bench/run.sh
python3 bench/real.py <dir with bluecoat.log and zeek.log>   # logs from aktaion2
```

## Other measurements

**Receiving** (128 MB parts, 1 MB batches, local client)

| Log | Acknowledged | Fully sealed | CPU | Memory | Stored |
|---|---|---|---|---|---|
| Sign-in, 551 MB | 643 MB/s | 293 MB/s | 2.4 s | 77 MB | 36.2 MB |
| Proxy, 527 MB | 637 MB/s | 185 MB/s | 4.8 s | 99 MB | 71.8 MB |

Acknowledged speed is a burst figure: in the long run, receiving slows down to the sealing speed.
Single-line batches sent one at a time are acknowledged in 0.14 ms (median), 0.48 ms (99th percentile).
This is a virtual disk, which may acknowledge syncs from a cache. Physical disks will be slower.

**Merging**

The 551 MB sign-in log received as 324 small parts (64 KB cells, to imitate a large store), then merged to 31 in 0.8 s:

| Query | Before | After |
|---|---|---|
| Absent IP | 2.6 ms | 0.5 ms |
| Unique UUID | 2.9 ms | 0.7 ms |
| Count by event type | 3.6 ms | 0.5 ms |

**Fault tests** (`crash`, `tests/kill.py`)

| Test | Cases | Result |
|---|---|---|
| Simulated power loss, two thirds with a second failure during recovery, merges included | 10,000 | No acknowledged batch lost, duplicated or reordered; search and counts agree with the data |
| The same while the oldest parts are removed | 2,000 | Nothing removed too early, no position changed |
| Bit flips, truncated and deleted files, with and without merged parts | 9,000 | Every answer correct or flagged |
| `kill -9` while two clients send | 48 | All data byte-identical |
| Same power-loss test with one kind of sync removed on purpose | 4 kinds | Each one detected |

**Cell size** (before checksums were added; 2.1-2.2 GB logs)

| Cell | Proxy total | Ingest memory | Rare IP | Rare domain |
|---|---|---|---|---|
| 16 MB | 264 MB | 85-102 MB | 3.6 ms | 8.8 ms |
| 32 MB | 247 MB | 137-139 MB | 7.0 ms | 13.4 ms |
| 64 MB | 236 MB | 207-242 MB | 14.1 ms | 25.1 ms |
| 128 MB | 224 MB | 360-441 MB | 27.6 ms | 41.3 ms |

16 MB is the default. Sign-in totals change by only 2.5 % over this range.

**Correctness**

- Both logs restore byte for byte, as do damaged lines, random bytes, a new format on every line, and odd integers, unpaired quotes and a 40 MB line.
- Six searches return exactly the lines `grep` finds.

**Source of the numbers**

- `bench/results.txt` is the output of one `bench/run.sh` run, `bench/real.txt` is the comparison on real logs, and `bench/cell_size.txt` is the cell-size run. All were recorded under the project's earlier name, `rulestore`, when correlation and its timeline layer were still part of the store. The sign-in size of 32.0 MB was measured after they were removed. The ingest and receiving figures and `bench/search.txt` were measured with the current code.
- `bench/run.sh` runs a shorter fault test: 2,000 power-loss cases, 3,000 damage cases and one `kill -9` round. The larger counts above come from separate runs.
- The first-version figures and the zstd-3 size of the original logs were measured separately and are not in those files.

## Limits

- Search works on text between delimiters. `find corp` does not find `corp.example`, field names are not searched, and part of an ISO timestamp is not found.
- Numbers and times are not in the filters, so searching for a bare number reads every cell.
- The largest run had about 8,800 tiny cells, or 130 of normal size, so nothing here proves behaviour at petabyte scale. Disk and object-storage latency were not measured.
- `find` has no substring, regular expression or range search. `search` has wildcards and ranges on fields, but no regular expressions.
- One machine only: no replication. A lost disk loses the store unless you keep a copy.
- The map is the largest overhead for small logs with many unique ids (42 % of the Zeek store).
- The receiver has no authentication or encryption. Keep it on localhost or behind a trusted proxy.
- The feed has no authentication or encryption either, and it gives every log to whoever can connect.
- Checksums detect accidents, not an attacker with write access. Use write-once storage for evidence.
- Not detected: deleting the newest log while an older one still waits to be sealed, and removing exactly the last records of a log within about 50 ms of their arrival. Not tested: failing hardware that lies about syncs, and a disk with no free bytes at all.
- Power loss is simulated from recorded operations, not by cutting power to a real machine.
- The storage format is not stable yet. A new version may require rebuilding stores from the original logs.

## License

[Apache License 2.0](LICENSE)

## 日本語

脅威ハンティング向けの、圧縮・追記型ログデータベースです。Rustで書いています。

**データを生み出す「規則」と、規則で説明できない差分だけを保存します。**
同じ規則を、圧縮、検索時の読み飛ばし、件数の集計に共通で使います。
元のログは、いつでも1バイト単位で復元できます。

> **実験段階です。** 本番利用には対応せず、実環境での検知精度を示すものでもありません。計測の大半は合成ログによるもので、実ログは2種類だけです（[制約](#制約)を参照）。

目次：[比較](#duckdbparquetとの比較) · [仕組み](#仕組み) · [耐障害性](#耐障害性) · [使い方](#使い方) · [その他の計測](#その他の計測) · [制約](#制約)

### DuckDB・Parquetとの比較

比較対象は、型付きのParquet v2＋zstd（レベル3）を読むDuckDB 2.0.1です。

| 観点 | 結果 |
|---|---|
| 実ログで、行全体から文字列を探す検索 | HoundDBが2.4〜7倍速い。探す列が決まっていれば、Parquetはこれより速くなる |
| 合成ログで、希少な値の検索（IP、UUID、ドメイン、ハッシュ） | HoundDBが2〜11倍速い |
| 合成ログで、全体に散らばるユーザーの検索 | 同程度 |
| 集計（4スレッド） | 9種類のうち6種類でHoundDBが速く、3種類で1.1〜1.4倍遅い。1スレッドでは5種類で速く、残りは最大1.8倍遅い |
| 最大メモリ | HoundDBが少ない。取り込み時は71〜99MB（DuckDBは155〜195MB） |
| 保存サイズ | 一長一短。プロキシログは4〜6%小さく、サインインログは同じ、Zeekは37%大きい |
| 原本を復元できるように残す場合の保存サイズ | プロキシとサインインではHoundDBが明確に小さく、Zeekでは大きい |
| SQL、周辺ツール、成熟度 | DuckDBが明確に優位。HoundDBにあるのは、小規模な[SPL風の検索](docs/search.md#日本語)だけ |

汎用の分析にはDuckDBとParquetが向いています。HoundDBに意味があるのは、完全一致検索を常時大量に回す場合か、原本を復元できる状態で残す必要がある場合です。

#### 実ログ

[aktaion2](https://github.com/jzadeh/aktaion2)（Apache-2.0）の、匿名化済みBlue CoatプロキシログとZeekのHTTPログです。ログ自体は同梱していません。`bench/real.py <dir>` で再計測でき、全出力は `bench/real.txt` にあります。

| ログ | 元データ | HoundDB（全層） | Parquet（列に分割） | Parquet（行のまま） |
|---|---|---|---|---|
| Blue Coatプロキシ | 512.0MB | 28.4MB | 30.3MB | 47.5MB |
| Zeek HTTP | 35.4MB | 5.5MB | 4.0MB | 4.5MB |

元の行を1バイト単位で復元できるのは、HoundDBと「行のまま」のParquetだけです。

| 行全体からの検索 | 行数 | HoundDB | Parquet（列に分割） | Parquet（行のまま） |
|---|---|---|---|---|
| Blue Coat、よく出るホスト | 46,083 | 125 ms | 366 ms | 411 ms |
| Blue Coat、やや少ないホスト | 4,511 | 102 ms | 248 ms | 363 ms |
| Blue Coat、存在しないホスト | 0 | 0.02 ms | 249 ms | 418 ms |
| Zeek、よく出るホスト | 10,013 | 15 ms | 70 ms | 41 ms |
| Zeek、1つの接続ID | 4 | 5 ms | 33 ms | 33 ms |

ここでは、Parquetは文字列の列をすべて調べます。探す列が事前に分かっていれば、表の値より速くなります。
行数はHoundDBの値です。Blue Coatの2ホストでは、Parquetは長い語の一部にも一致するため、1行と17行多く返します。
無作為に選んだ82件の検索結果は、参照用の正規表現と完全に一致しました。

#### 合成ログでの速度

1スレッド、OSのキャッシュあり、ストアを開く時間を含む11回の中央値です。
Parquetの行グループは40,960行です。122,880行と比べ、希少な値とサインインのユーザーの検索では明確に速く、残りは同程度かやや遅くなります。

| 検索 | 行数 | HoundDB | Parquet | 読み取り量（HoundDB / Parquet） |
|---|---|---|---|---|
| 希少なIP | 5 | 3.6 ms | 7.6 ms | 1.2 / 5.9 MB |
| 固有のUUID | 1 | 0.9 ms | 9.8 ms | 0.9 / 20.6 MB |
| 希少なドメイン | 7 | 8.3 ms | 29.5 ms | 3.8 / 12.1 MB |
| 希少なSHA-256 | 3 | 3.6 ms | 14.4 ms | 1.6 / 5.2 MB |
| ユーザー（サインイン） | 265 | 4.8 ms | 9.1 ms | 3.6 / 5.9 MB |
| 全体に散らばるユーザー（プロキシ） | 5,199 | 200 ms | 192 ms | 59.3 / 72.6 MB |
| 存在しないIP・ドメイン | 0 | 0.02 ms | 2.0-3.3 ms | 0.01-0.02 / 0.2-1.2 MB |
| イベント種別の件数 | - | 0.02 ms | 3.9 ms | 0.002 / 0.4 MB |

DuckDBの時間には、この専用ツールにはない汎用SQLの処理が含まれます。
時間は環境によって変わります。より遅い別の環境での再計測では、希少な値で1.5〜9倍でした。見つかった行数は同じです。

#### 合成ログの保存サイズ（MB）

| ログ | 元データ | HoundDB（規則＋差分） | HoundDB（全層） | Parquet（zstd-3の最小） | Parquet（zstd-19） |
|---|---|---|---|---|---|
| サインイン（JSON） | 551.2 | 25.7 | 32.0 | 32.0 | 31.2 |
| プロキシ（URL） | 527.0 | 60.3 | 66.8 | 69.6 | 64.5 |

プロキシの69.6MBは行グループ122,880行の値です。速度の表で使った40,960行のファイルは73.8MBです。

Parquetは行を列に分けるため、元の行を1バイト単位で再現できるとは限りません。証拠として原本を残すなら、別に保存する必要があります。

| ログ | HoundDB | Parquet＋原本のzstd-3圧縮 |
|---|---|---|
| サインイン | 32.0 | 32.0 + 49.7 = 81.7 |
| プロキシ | 66.8 | 69.6 + 104.0 = 173.6 |

原本をより強く圧縮すれば、この差は縮みます。実ログのZeekでは、行のままのParquetだけでHoundDBより小さくなります。

#### CPUと最大メモリ

DuckDBの値にはPython分の約15MBを含みます。「初版」は最適化前のHoundDBです。

| 処理 | HoundDB初版 | HoundDB | DuckDB |
|---|---|---|---|
| サインインログの取り込み | 2.29秒、602MB | 1.51秒、71MB | 2.62秒、155MB |
| プロキシログの取り込み | 3.02秒、549MB | 3.82秒、99MB | 10.42秒、195MB（正規表現で分解するため不利な条件） |
| 検索 | 14〜24MB | 15MB | 71〜88MB |

秒数はCPU時間です。HoundDBとDuckDBは、初版より遅い環境で測り直しました。同じ環境での取り込みの所要時間（4回の最短）は次のとおりです。

| ログ | 並列化の前 | 1スレッド | 2スレッド（標準） | 4スレッド |
|---|---|---|---|---|
| サインイン | 1.41秒、62MB | 1.43秒、55MB | 0.95秒、73MB | 0.62秒、125MB |
| プロキシ | 3.94秒、94MB | 3.44秒、71MB | 1.93秒、100MB | 1.22秒、177MB |

保存される内容は、スレッド数によって変わりません。

### 仕組み

ストアは、書き換えないパート、受信ログ、そして「何が存在するか」を示す目録で構成します。

| 層 | ファイル | 内容 |
|---|---|---|
| 差分 | `part-*/cells.bin` | 規則で予測できない値。ID類はチェックサム付きページに無圧縮で置き、行単位に読む |
| 規則 | `cells.bin` 内の各セル末尾 | 行の骨格、定数、似た列で共有する辞書、列間の依存関係 |
| 地図 | `part-*/map.bin` | ビットスライス型フィルタ（1キー30bit、ストアごとの乱数シード） |
| 要約 | `part-*/summary.bin` | 64セルごとの、JSONキー別の値の件数 |
| 受信ログ | `wal-*` | まだパートになっていないデータ。すぐに検索できる |
| 目録 | `MANIFEST-*.a`, `.b` | パート、ファイルのハッシュ、処理済み位置、送信元ごとの最終番号。二重に書く |

骨格は引用符と区切り文字から自動で見つけるため、ログ書式の定義は不要です。

### 耐障害性

1. 受信ログへの書き込みがディスクに確定してから、受信確認を返します。
2. ログが一定量または一定時間に達したら、パートに変換して全ファイルを確定します。
3. 目録を1回切り替えて、パート、処理済み位置、送信元の番号を同時に公開します。
4. その後で初めて、受信ログを消します。

送信元がデータに番号を付けるため、障害後に再送しても重複しません。
すべてのブロック、ページ、ファイルにチェックサムがあります。破損は報告し、誤ったデータとしては返しません。無事なセルは読み続けられます。
フィルタが壊れた場合は、検索が遅くなるだけで漏れは起きません。`scrub <store> <replica>` で、検証済みの複製から修復できます。

隣り合う小さなパートは、裏で自動的に統合します（標準は8個ずつ）。セルはそのまま複製し、フィルタはキーを再計算せずに連結します。目録を1回切り替えて差し替えるため、受信は止まりません。

対象は、1台の中での異常終了とファイルの破損です。複製機能は含みません。

### 使い方

コマンドは上の [Usage](#usage) と同じです。
`search` は、SPL風の言語で絞り込みと集計を行います。書き方と項目の定義は [docs/search.md](docs/search.md#日本語) にあります。

**古いログの削除**：次の指定がなければ、何も消しません。`serve` は数秒ごとに確認します。`expire` は、サーバーが使っていないストアに対して1回だけ実行します。

| 指定 | 意味 |
|---|---|
| `--keep-days n` | 最も新しい行の到着から `n` 日を過ぎたパートを消す |
| `--max-gb n` | ストアがこの大きさ以下になるまで、古いパートから消す |
| `--guard file` | ファイルに書かれた位置以降は消さない。数値だけ、または `keep_from` を含むJSON。ファイルを読めない間は何も消さない |
| `--min-free-gb n` | `serve` 用。空き容量がこれを下回ると受信を拒否する。確認済みデータの変換に必要な量（標準設定で251MB）より小さくはならない |
| `--dry-run` | `expire` 用。消える量だけを表示する |

古い順に、パート単位で消します。基準は行の中の時刻ではなく、システム時計による**到着時刻**です。`--guard` は両方の上限より優先するため、読み手が止まっているとストアは大きくなり続けます。消したログは元に戻せません。パートを消したストアは、以前の版では開けません。

**ディスク満杯**：サーバーは新しいデータを状態コード2で拒否し、空きができると自動で受信を再開します。送信側はデータを保持して再送します。検索と配信は続きます。別のプログラムが残りの容量を使い切った場合、サーバーは停止します。確認済みのデータは失われませんが、再起動が必要です。

`feed` は、相関エンジンHoundTraceなど、別のプログラムに全行を順番どおりに渡す配信口です。任意の位置から続きを読めます。仕様は [docs/feed.md](docs/feed.md#日本語) にあります。
`pip install duckdb xxhash && bench/run.sh` で、試験と比較を再実行できます。
終了コード2は、保存データの破損により結果が不完全であることを示します。

### その他の計測

**受信**（128MBごとにパート化、1MB単位で送信、同じマシンから送信）

| ログ | 受信確認まで | 変換完了まで | CPU | メモリ | 保存サイズ |
|---|---|---|---|---|---|
| サインイン 551MB | 643MB/秒 | 293MB/秒 | 2.4秒 | 77MB | 36.2MB |
| プロキシ 527MB | 637MB/秒 | 185MB/秒 | 4.8秒 | 99MB | 71.8MB |

受信確認の速度は一時的な値で、受信が続くと変換の速度まで下がります。
1行ずつ送った場合の確認応答は、中央値0.14ms、99パーセンタイル0.48msです。仮想ディスクでの値なので、実機のディスクでは遅くなります。

**統合**

551MBのサインインログを324個の小さなパートで受信し（大きなストアを模すため64KBセルを使用）、0.8秒で31個に統合しました。

| 検索 | 統合前 | 統合後 |
|---|---|---|
| 存在しないIP | 2.6 ms | 0.5 ms |
| 固有のUUID | 2.9 ms | 0.7 ms |
| イベント種別の件数 | 3.6 ms | 0.5 ms |

**障害試験**（`crash`、`tests/kill.py`）

| 試験 | 件数 | 結果 |
|---|---|---|
| 停電の模擬（3分の2は復旧中の再障害、統合中の障害も含む） | 10,000 | 確認済みデータの欠落、重複、順序違いなし。検索と件数もデータと一致 |
| 同じ試験を、古いパートの削除中に実施 | 2,000 | 早すぎる削除も、位置のずれもなし |
| ビット反転、ファイルの切断・削除（統合の有無の両方） | 9,000 | すべて正しい結果を返すか、破損を報告 |
| 2つの送信元から受信中に `kill -9` | 48 | 全データが1バイト単位で一致 |
| ディスクへの確定処理を1種類ずつ抜いた停電試験 | 4種類 | すべて検出 |

**セルサイズ**（チェックサム導入前、2.1〜2.2GBのログ）

| セル | プロキシの合計 | 取り込みメモリ | 希少なIP | 希少なドメイン |
|---|---|---|---|---|
| 16 MB | 264 MB | 85-102 MB | 3.6 ms | 8.8 ms |
| 32 MB | 247 MB | 137-139 MB | 7.0 ms | 13.4 ms |
| 64 MB | 236 MB | 207-242 MB | 14.1 ms | 25.1 ms |
| 128 MB | 224 MB | 360-441 MB | 27.6 ms | 41.3 ms |

標準は16MBです。サインインログの合計は、この範囲では2.5%しか変わりません。

**正しさ**

- 両ログとも1バイト単位で復元できました。壊れた行、ランダムなバイト列、毎行違う書式、特殊な整数、対になっていない引用符、40MBの1行も同様です。
- 6種類の検索結果は `grep` と一致しました。

**数値の出所**

- `bench/results.txt` は `bench/run.sh` 1回分の出力、`bench/real.txt` は実ログでの比較、`bench/cell_size.txt` はセルサイズの計測結果です。いずれも旧名 `rulestore` の時点の記録で、当時は相関分析と時系列層を含んでいました。サインインログの32.0MBは、それらを外した後の計測値です。取り込みと受信の値、`bench/search.txt` は、現在のコードで計測しました。
- `bench/run.sh` の障害試験は短縮版です（停電2,000件、破損3,000件、`kill -9` は1巡）。上の件数は、別に実行した試験のものです。
- 初版の値と、原本のzstd-3圧縮サイズは別に計測したもので、これらのファイルには含まれません。

### 制約

- 検索の単位は区切り文字で囲まれた文字列です。`corp` で `corp.example` は見つかりません。項目名と、ISO形式の時刻の一部も検索できません。
- 数値と時刻はフィルタに入らないため、数値だけの検索は全セルを読みます。
- 最大でも、通常サイズで130セル、極小サイズで約8,800セルの試験です。PB規模の挙動や、ディスク・オブジェクトストレージの遅延は確認していません。
- `find` では部分一致、正規表現、範囲検索はできません。`search` では項目に対するワイルドカードと範囲指定が使えますが、正規表現は使えません。
- 1台構成で、複製機能はありません。複製がなければ、ディスクの故障でストアを失います。
- 固有IDの多い小さなログでは、地図層の割合が大きくなります（Zeekでは容量の42%）。
- 受信口に認証と暗号化はありません。localhostか、信頼できるプロキシの内側で使ってください。
- 配信口（`feed`）にも認証と暗号化はなく、接続できる相手は全ログを読めます。
- チェックサムは事故を検出しますが、書き込み権限を持つ攻撃者は防げません。証拠には書き換え不可のストレージを使ってください。
- 検出できないもの：古いログの変換待ち中に最新ログだけを削除した場合と、受信後約50ミリ秒以内に末尾の記録だけが消えた場合。未試験：確定を偽るハードウェアと、空きが完全に0バイトのディスク。
- 停電は記録した操作から模擬したもので、実機の電源を切った試験ではありません。
- 保存形式はまだ固まっていません。版が変わると、元のログからストアを作り直す必要が生じる場合があります。

### ライセンス

[Apache License 2.0](LICENSE)
