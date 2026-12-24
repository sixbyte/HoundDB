# HoundDB search

[日本語](#日本語)

A search language with the names and the meaning of Splunk's SPL, as far as it goes. All commands of the three planned phases are available.

```sh
H=./target/release/hounddb
$H search store 'event=SignIn result!=success earliest=-24h | stats count dc(ip) as ips by user | where ips>3 | sort -count'
$H search store 'status>=500 | timechart span=1h count by host' --fields fields.conf --json
$H search store '"New-InboxRule" user=u0001* | head 20'
$H search store 'user=ALICE@* | stats earliest(_time) latest(_time) values(ip) by user' --ignore-case
$H search store '| where NOT cidrmatch("10.0.0.0/8", ip) | eval mb=round(bytes/1048576, 1) | stats sum(mb) p95(mb) by user'
$H search store '| stats count by user | eventstats avg(count) as mean stdev(count) as sd | where count > mean + 3*sd'
$H search store '| rex field=url "[?&]id=(?<id>\d+)" | dedup id | table _time user id'
```

| Option | Meaning |
|---|---|
| `--fields file` | field definitions; the default is `<store>/fields.conf` if it exists |
| `--tz +09:00` | zone for day boundaries and for times without a zone; default UTC |
| `--now time` | what relative times refer to |
| `--limit rows` | rows in the answer, default 10,000; 0 = all |
| `--ignore-case` | the search in front and `search` ignore the case of ASCII letters; `where` and `eval` never do |
| `--lookups dir` | directory with the files for `lookup`; the default is `<store>/lookups` |
| `--temp dir`, `--max-held n` | directory for [temporary files](#many-groups), default `$TMPDIR` or `/tmp`; rows and groups in memory, default 5 million |
| `--temp-keep-free-gb n`, `--temp-max-gb n` | space that temporary files must leave free, default 0.54; most that those of one search may take, default no limit |
| `--timeout s`, `--threads n` | stop early; threads to use, default all processors |
| `--json`, `--time` | JSON instead of tab-separated values; time and bytes read on stderr |

Exit code 2: the answer is incomplete, because of damage or a timeout. Logs that were just received are searched as well.

## Language

A search is a filter followed by commands, joined with `|`. Without a command that aggregates, the answer is the lines in arrival order.

**Filter**

| Form | Meaning |
|---|---|
| `198.51.100.77`, `"New-InboxRule"` | lines with this text as a word, as in `find`: between delimiters or backslashes, [see below](#words) |
| `field=value`, `!=`, `<`, `<=`, `>`, `>=` | `=` and `!=` compare the text as it is written; the others compare numbers if both sides are numbers. `where` always does |
| `host=cdn*` | `*` stands for any text |
| `ip=10.0.0.0/8` | an address in this network, or this very text |
| `field IN (a, b*)` | one of these |
| `earliest=-7d@d latest=now` | time range, `latest` excluded: relative, `@` rounds down, ISO date or Unix time; applies to the whole search |
| `NOT`, `OR`, `AND`, `( )` | a blank means AND. As in SPL, **OR binds tighter than AND here** |

**Commands**

| Command | Notes |
|---|---|
| `search <filter>` | a filter further back. Text without a field is only possible while rows are still lines |
| `where <condition>` | any [expression](#expressions) that is a condition. AND binds tighter than OR |
| `eval a = <expression>, b = ...` | a new field, or a new value for one |
| `rex [field=f] "(?<name>...)"` | fields from the first match; without `field`, the whole line. Lines without a match keep the old value |
| `rex field=f mode=sed "s/a/b/g"` | replace text in a field |
| `regex field="..."`, `!=` | keep lines by regular expression; lines without the field are left out |
| `bin field span=1h [as name]` | round down: `_time` with a unit, numbers without one. The result is the lower bound, not a range |
| `dedup [n] fields [keepempty=true] [sortby -f]` | the first `n` rows of every combination |
| `lookup t col as field [OUTPUT a as b, ...]` | columns from a [CSV file](#tables-from-files) |
| `join [type=left] fields [search ...]` | add the columns of [another search](#several-searches-in-one) where `fields` are equal |
| `append [search ...]` | the rows of another search behind these |
| `eventstats <functions> [by fields]` | like `stats`, but every row stays and gets the result of its group |
| `streamstats [options] <functions> [by fields]` | like `stats`, over the rows [up to this one](#running-totals) |
| `rename a as b, ...` | |
| `fillnull [value=0] fields` | without fields only behind an aggregation |
| `fields a, b` / `fields - a` | keep or remove columns; `_time`, `_pos` and `_raw` stay |
| `table a, b` | exactly these columns |
| `stats <functions> [by fields]` | `as name` renames |
| `timechart [span=1h] [limit=10] <functions> [by field]` | without `span`, at most about 100 intervals; series beyond `limit` become `OTHER`, 0 = all |
| `top [n] fields [by fields]`, `rare` | with `count` and `percent` |
| `sort [n] -count, user` | `-` = descending |
| `head [n]` | default 10; stops reading early where possible |
| `fieldsummary [maxvals=10] [fields]` | one row about every field: see [below](#which-fields-are-there) |

**Functions of `stats`, `eventstats`, `streamstats` and `timechart`**

| Function | Result |
|---|---|
| `count`, `count(f)`, `dc(f)` | rows, rows with a value, different values |
| `count(eval(status>=500))` | rows that meet a condition. `eval(...)` works in every function |
| `sum`, `avg`, `min`, `max`, `range`, `stdev`, `stdevp`, `var`, `varp` | values that are no numbers are ignored, except by `min` and `max` |
| `median`, `p95`, `perc99.9` | exact: the value at place `floor(p × n)` of the sorted numbers, counted from 0. For an even number, the median is the larger of the two in the middle |
| `mode` | the most frequent value |
| `values(f)`, `values(f, 20)` | different values in order, at most 20 of them |
| `list(f)`, `list(f, 500)` | values in the order of the rows, at most 100 unless given; 0 = all |
| `first`, `last` | by the order of the rows |
| `earliest`, `latest` | by `_time`. Lines without a time are left out |

`values` and `list` give a list: a JSON array of texts, and column type `list`. A comparison with a list is true if it is true for one of its values.

## Which fields are there?

`user=a* | fieldsummary` gives one row for every field that the selected lines have, with the names that SPL uses: `field`, `count`, `distinct_count`, `is_exact`, `max`, `mean`, `min`, `numeric_count` and `values`. `values` is a JSON text with the most frequent values: `[{"value": "a1", "count": 17}, ...]`.

Memory is bounded. Once a field has more than 10,000 different values, rare ones are forgotten and `is_exact` is 0. Then `distinct_count` is an estimate, usually within 5 %, and the counts in `values` may be too low; both can change slightly from run to run. The other columns are always exact.

## Newest lines first

`sort 100 -_time`, or `sort -_time | head 100`, reads the cells with the newest lines first and stops when no other cell can hold a newer one. This needs a limit, and it works for oldest first as well.

## Tables from files

```sh
mkdir store/lookups
printf 'ip,threat\n203.0.113.7,scanner\n198.51.100.0/24,botnet\n' > store/lookups/ioc.csv
$H search store '| lookup ioc ip OUTPUT threat | where isnotnull(threat) | stats count by ip threat'
```

- The first line names the columns. Several columns can be searched together: `lookup t a as x, b as y`.
- Without `OUTPUT`, all other columns are added. `OUTPUT` replaces the field, and empties it if no row fits. `OUTPUTNEW` fills it only where it has no value.
- If a value occurs more than once, its first row counts. SPL returns all of them.
- If a single column is searched, a network in it such as `198.51.100.0/24` matches the addresses in it. An exact entry goes first, then the smallest network.
- With `--ignore-case`, the case of ASCII letters does not matter.
- The file is read into memory for every search. A line with the wrong number of values is an error.

## Several searches in one

```sh
$H search store 'result!=success | stats count as failed by user | join user [search result=success | stats count as ok by user] | where failed > ok'
$H search store '| stats count as a by user | append [search earliest=-7d | stats count as b by user] | stats sum(a) sum(b) by user'
```

- The search in brackets is a complete one, with a filter in front. It has the time range of the outer search unless it gives its own, and it sees exactly the same logs.
- `join` leaves out rows without a match; `type=left` (or `outer`) keeps them. If several rows fit, the first one counts, as with `max=1` in SPL; other values of `max` are not available. Fields of the same name are replaced.
- A search in `join` that gives whole lines has to name its fields: `| join user [search event=SignIn | fields user, app]`.
- Unlike in SPL, nothing is cut off silently at 50,000 rows or 60 seconds. More than 5 million rows is an error, and the timeout applies to everything together.
- `eventstats` reads the logs twice. Rows without a value in one of the `by` fields get no result.

## Running totals

```sh
$H search store 'user=alice | sort _time | streamstats current=false last(country) as before | where country != before'
$H search store '| timechart span=1h count | streamstats window=24 avg(count) as day'
$H search store 'result!=success | sort _time | streamstats time_window=5m count by user | where count >= 10'
```

| Option | Meaning |
|---|---|
| `window=n` | only the last `n` rows, at most 10,000; 0 = all |
| `time_window=5m` | only rows less than this far from the current one; the rows must be in the order of time, either way |
| `current=false` | without the current row |
| `global=false` | with `window` and `by`: the last `n` rows of every group. Otherwise the last `n` rows of all groups are taken, and those of the group count |

Rows are in the order of arrival unless they are sorted. `values`, `list`, `mode` and percentiles need a window. These rows are all held in memory, at most 5 million.

## Many groups

`stats ... by session` can have more groups than fit into memory. From a million groups on, they go to temporary files and are put together piece by piece. What follows `stats` is applied to each piece as far as possible, so `| stats count by session | where count > 100` or `| stats count by session | sort 10 -count` work with any number of groups, as does a second `stats`.

The files have no name in the directory, are readable only by the same user, and disappear with the search, even after a crash. A search that would leave less than 537 MB free there (`--temp-keep-free-gb`), or need more than `--temp-max-gb`, ends with an error; nothing else is affected. If logs are received on the same disk, keep more free than the receiver needs. Example with one group for each of 1.9 million lines: 8.4 s and 1,044 MB when everything is held in memory, 2.5 s and 502 MB with files.

## Expressions

`+ - * / %`, `.` joins texts, `= != < <= > >=`, `LIKE "u0%"`, `IN (1, 2)`, `AND`, `OR`, `NOT`, `( )`. Text stands in double quotes; field names with unusual characters, such as `-`, in single quotes.

| Group | Functions |
|---|---|
| Choice | `if(c, a, b)`, `case(c1, a1, c2, a2, ...)`, `coalesce`, `nullif`, `null()`, `true()`, `false()` |
| Tests | `isnull`, `isnotnull`, `isnum`, `isint`, `isstr`, `like(f, "u0%")`, `match(f, "regex")`, `cidrmatch("10.0.0.0/8", ip)`, `in(f, "a", "b")` |
| Text | `lower`, `upper`, `len`, `substr(f, start, length)`, `replace(f, "regex", "\1")`, `trim`, `ltrim`, `rtrim`, `split`, `urldecode`, `sha256`, `tostring(f, "hex"/"commas"/"duration")` |
| Numbers | `tonumber(f, base)`, `abs`, `ceil`, `floor`, `round(f, digits)`, `sqrt`, `pow`, `exp`, `ln`, `log(f, base)`, `min`, `max` |
| Time | `now()`, `strftime(_time, "%Y-%m-%d %H:%M")`, `strptime(f, "...")`, `relative_time(_time, "-1d@d")` |
| Lists | `mvcount`, `mvindex(f, first, last)`, `mvjoin(f, ",")` |

- **Missing values.** A calculation with a missing value is missing. A comparison with one is neither true nor false, so `NOT a=1` does not find lines without `a`. In a search `NOT a=1` does.
- **Numbers and text.** Text from the log that is written like a number counts as one, except next to a text in quotes: `bytes > 9` compares numbers, `bytes > "9"` compares text.
- **Precision.** Arithmetic is exact up to nine decimals and otherwise uses 64-bit floating point. Division by zero is missing.
- **Time.** `_time` counts seconds in calculations. Next to a text it is a time: `_time > "2026-01-31"` or `_time > "-1d@d"`.
- **Type of results.** Fields of the log are texts in JSON. A calculated or extracted value that is written like a plain number is a number.
- **Regular expressions** have the syntax of Rust's `regex`: no look-around and no back-references. They run in linear time, so none can block a search. As in SPL, `\\` in a quoted text stands for one backslash, so a literal backslash in an expression is `\\\\`; `\d` stays as it is.

## Fields

Members of JSON lines are fields without any setup; nested names are joined, as in `net.port`. Every line also has `_time`, `_raw` and `_pos` (its position in the [feed](feed.md)).

Other formats need a definition. It is applied when searching, so it can be changed at any time without ingesting again:

```
line proxy = <time> <ip> <user> <method> <url> <status> <bytes> <dur> "<ua>" <hash> <cat>
field url = <scheme>://<host>/<path>
field url = <scheme>://<host>
time = time
```

`line` describes a whole line, `field` splits a value further. `<name*>` may contain blanks, `<_>` is skipped. Several definitions are tried in order.

`_time` is a well-known JSON member (`time`, `timestamp`, `@timestamp`, `eventTime`, ...), otherwise the first value of the line. `time = field` overrides this, but cells can then no longer be skipped by time.

## JSON answer

| Key | Content |
|---|---|
| `columns` | `[{"name", "type"}]`; type is `string`, `number`, `time` or `list` |
| `rows` | one array per row, in the order of `columns` |
| `complete` | false if anything is missing because of damage or a stop |
| `damaged`, `stopped` | what could not be read; `"timeout"`, `"cancelled"` or null |
| `truncated` | there were more rows than `--limit` |
| `untimed` | lines without a time that a time range left out |
| `cells`, `cells_read`, `bytes_read` | cost of the search |

## Differences from SPL and limits

- Values are **case-sensitive** unless `--ignore-case` is given; SPL always ignores case in searches. Both can use the map of the store, which holds words in lower case.
- <a id="words"></a>**Words** end at blanks, tabs, the characters `, { } [ ] ( ) : = / ? & ; | < > "` and backslashes. So `vssadmin.exe` finds `C:\Windows\vssadmin.exe`, also when JSON writes it as `C:\\Windows\\vssadmin.exe`, and `Subject` is found behind a line break that JSON writes as `\n`. The text itself is compared as it stands in the log, so a path of several folders needs the doubled backslashes of JSON; `field=value` compares the real value.
- 31.9 million real log lines (27.8 GB, Splunk's BOTS v1), 4 threads: a rare word 0.05 to 0.1 s with or without `--ignore-case`. A word with `*` in it, such as `vssadm*.exe`, reads every cell: 35 s.
- **Parts written before store format 4** know neither lower case nor words next to a backslash. `search` still finds everything in them, but reads every cell for a word: about 10 to 20 s for the same log. `find` uses their map as it is, and misses words next to a backslash there.
- `dedup`, `first`, `last` and `list` follow the order of arrival, oldest first. SPL shows the newest first: write `sort -_time` in front, or use `latest`.
- In expressions, a field name with `-` needs single quotes: `'user-agent'`.
- `sort` has no limit of 10,000 rows. More than 5 million sorted rows, or distinct values in a few groups, is an error, never a partial answer. So are more than 5 million groups of `top`, `rare` and `timechart`; [`stats` has no such limit](#many-groups).
- An unknown column after an aggregation is an error, not an empty result.
- `null` in JSON counts as missing. JSON arrays and members written with a blank before the colon are not extracted.
- JSON lines with four or more tabs are treated as tab-separated text.
- No automatic extraction of `key=value` text. `rex` takes only the first match.
- `transaction` is not available: following the order of several logs is the task of HoundTrace.
- There is no network interface for searches yet, and no user permissions.

## Speed

Medians, warm cache, against DuckDB on typed Parquet (the faster of two row-group sizes). Results are equal. Output of `bench/search.py`, in `bench/search.txt`:

| Aggregation | 1 thread, HoundDB / DuckDB | 4 threads |
|---|---|---|
| count by country | 0.4 / 8.0 ms | 0.5 / 4.9 ms |
| failed sign-ins by user | 8.1 / 13.6 ms | 6.0 / 8.6 ms |
| latency by app | 10.2 / 14.7 ms | 5.1 / 7.6 ms |
| events per hour | 16.6 / 29.0 ms | 9.0 / 16.7 ms |
| iPhone by user | 10.4 / 14.7 ms | 5.0 / 8.5 ms |
| 5xx bytes by host | 87.2 / 45.2 ms | 38.2 / 28.1 ms |
| bytes by user | 76.1 / 38.4 ms | 32.3 / 22.3 ms |
| login URLs by host | 128.8 / 192.0 ms | 40.0 / 79.3 ms |
| status per hour | 72.6 / 59.8 ms | 27.5 / 34.1 ms |

HoundDB is slower on the proxy log where columns with many different values must be decoded completely, bytes per user or host: about half as fast as DuckDB on one thread. The columns are stored once per shape of line, in 640 small pieces per column here, and unpacking those takes most of the time. `status per hour` is slower on one thread only.
A search used at most 22 MB of memory in these tests; DuckDB used 71 to 131 MB, of which about 60 MB is an idle Python process with DuckDB.

`tests/search.py` compares random searches with a plain Python evaluation, on sealed, unsealed and mixed stores. `tests/words.py` does so for words next to backslashes and in either case, and with the binary of an earlier build also for stores of the older format.

## 日本語

SplunkのSPLと同じ名前・同じ意味の検索言語です（一部のみ）。計画した3段階のコマンドはすべて使えます。コマンドの例とオプションは[上](#hounddb-search)と同じです。

検索は「絞り込み」と、`|` でつなぐコマンドで書きます。集計コマンドがなければ、該当行を到着順に返します。受信した直後のログも対象です。終了コード2は、破損や時間切れで結果が不完全であることを示します。

**絞り込み**

| 書き方 | 意味 |
|---|---|
| `198.51.100.77`、`"New-InboxRule"` | この文字列を単語として含む行（`find` と同じ）。単語は区切り文字か `\` で終わる |
| `field=value`、`!=`、`<`、`<=`、`>`、`>=` | `=` と `!=` は書かれたとおりの文字列で比較。ほかは、両方が数値なら数値として比較。`where` は常に後者 |
| `host=cdn*` | `*` は任意の文字列 |
| `ip=10.0.0.0/8` | このネットワークに含まれるアドレス、またはこの文字列そのもの |
| `field IN (a, b*)` | いずれかに一致 |
| `earliest=-7d@d latest=now` | 期間（`latest` は含まない）。相対指定、`@` で切り捨て、ISO形式、Unix時刻。検索全体に効く |
| `NOT`、`OR`、`AND`、`( )` | 空白はAND。SPLと同じく、**ここではORがANDより先に結び付く** |

`--ignore-case` を付けると、先頭の絞り込みと `search` は英字の大文字と小文字を区別しません。`where` と `eval` は常に区別します。

**コマンド**

| コマンド | 補足 |
|---|---|
| `search <絞り込み>` | 途中での絞り込み。項目名のない文字列は、集計や並べ替えの前だけ |
| `where <条件>` | 条件になる式なら何でも書ける。こちらはANDが先 |
| `eval a = <式>, b = ...` | 項目を作る、または値を変える |
| `rex [field=f] "(?<name>...)"` | 最初の一致から項目を取り出す。`field` がなければ行全体。一致しない行は元の値のまま |
| `rex field=f mode=sed "s/a/b/g"` | 項目の文字列を置き換える |
| `regex field="..."`、`!=` | 正規表現で行を選ぶ。項目のない行は除く |
| `bin 項目 span=1h [as 名前]` | 切り捨て。`_time` は単位を付け、数値は付けない。結果は範囲ではなく下限の値 |
| `dedup [n] 項目 [keepempty=true] [sortby -f]` | 組み合わせごとに最初の `n` 行を残す |
| `lookup t 列 as 項目 [OUTPUT a as b, ...]` | CSVファイルの列を加える |
| `join [type=left] 項目 [search ...]` | 項目が等しい、別の検索の列を加える |
| `append [search ...]` | 別の検索の行を後ろに足す |
| `eventstats <関数> [by 項目]` | `stats` と同じ集計を、行を残したまま各行に付ける |
| `streamstats [オプション] <関数> [by 項目]` | その行までの集計を各行に付ける |
| `rename a as b, ...` | 改名 |
| `fillnull [value=0] 項目` | 項目の省略は集計の後だけ |
| `fields a, b` / `fields - a` | 列を残す・除く。`_time`、`_pos`、`_raw` は残る |
| `table a, b` | 指定した列だけにする |
| `stats <関数> [by 項目]` | `as` で改名 |
| `timechart [span=1h] [limit=10] <関数> [by 項目]` | `span` がなければ約100区間以内。`limit` を超えた系列は `OTHER`（0は無制限） |
| `top [n] 項目 [by 項目]`、`rare` | `count` と `percent` を付ける |
| `sort [n] -count, user` | `-` は降順 |
| `head [n]` | 標準は10。可能なら読み取りを途中でやめる |
| `fieldsummary [maxvals=10] [項目]` | 項目ごとに1行の一覧 |

**集計関数**

| 関数 | 結果 |
|---|---|
| `count`、`count(f)`、`dc(f)` | 行数、値のある行数、異なる値の数 |
| `count(eval(status>=500))` | 条件に合う行数。`eval(...)` はどの関数でも使える |
| `sum`、`avg`、`min`、`max`、`range`、`stdev`、`stdevp`、`var`、`varp` | `min` と `max` 以外は、数値でない値を無視 |
| `median`、`p95`、`perc99.9` | 正確な値。並べた数値の `floor(p × n)` 番目（0から数える）。偶数個の中央値は、中央の2つのうち大きいほう |
| `mode` | 最も多い値 |
| `values(f)`、`values(f, 20)` | 異なる値を順に並べる。後者は最大20個 |
| `list(f)`、`list(f, 500)` | 行の順に並べた値。指定がなければ最大100個、0は無制限 |
| `first`、`last` | 行の順で最初・最後 |
| `earliest`、`latest` | `_time` で最初・最後。時刻のない行は除く |

`values` と `list` の結果はリストです。JSONでは文字列の配列、列の型は `list` になります。リストとの比較は、どれか1つの値で成り立てば真です。

**項目の一覧**：`user=a* | fieldsummary` は、該当行にある項目ごとに、件数、異なる値の数、最大・平均・最小、上位の値を返します。`values` は `[{"value": "a1", "count": 17}, ...]` というJSONの文字列です。値の種類が1万を超えた項目は、まれな値を忘れて `is_exact` が0になります。このとき `distinct_count` は推定値（誤差はふつう5%以内）、`values` の件数は実際より少ないことがあり、どちらも実行ごとにわずかに変わります。ほかの列は常に正確です。

**新しい順**：`sort 100 -_time` や `sort -_time | head 100` は、新しいセルから読み、それ以上新しい行がなければ読み取りをやめます。

**CSVとの照合**：`<store>/lookups/ioc.csv`（または `--lookups` のディレクトリ）を `lookup ioc ip OUTPUT threat` で引けます。1行目は列名です。

- `OUTPUT` を省くと、残りの列をすべて加えます。`OUTPUT` は元の値を置き換え、該当がなければ空にします。`OUTPUTNEW` は値のない行だけに入れます。
- 同じ値が複数あれば、最初の行を使います（SPLは全部を返します）。
- 1列だけで引くとき、`198.51.100.0/24` のようなネットワークの行は、その中のアドレスに一致します。完全一致、狭いネットワークの順に優先します。
- `--ignore-case` では英字の大文字と小文字を区別しません。
- ファイルは検索のたびに読み込みます。値の数が列数と違う行があるとエラーになります。

**複数の検索の組み合わせ**：書き方の例は[上](#several-searches-in-one)にあります。

- 角括弧の中は、絞り込みから始まる1つの検索です。期間を書かなければ外側と同じ期間になり、対象のログも外側とまったく同じです。
- `join` は、相手のない行を除きます。`type=left`（`outer`）なら残します。相手が複数あれば最初の行を使います（SPLの `max=1`）。同じ名前の項目は置き換わります。
- `join` の中の検索が行をそのまま返す場合は、`| fields user, app` のように項目を指定します。
- SPLと違い、5万行や60秒で黙って打ち切ることはありません。500万行を超えるとエラーになり、時間制限は全体に効きます。
- `eventstats` はログを2回読みます。`by` の項目に値がない行には結果が付きません。

**その行までの集計**（`streamstats`、[例](#running-totals)）：行の順は、並べ替えなければ到着順です。

| オプション | 意味 |
|---|---|
| `window=n` | 直近の `n` 行だけ（最大1万、0は全部） |
| `time_window=5m` | 時刻の差がこれより小さい行だけ。行は時刻順（昇順か降順）であること |
| `current=false` | その行自身を含めない |
| `global=false` | `window` と `by` を使うとき、グループごとに直近の `n` 行を見る。指定しなければ、全体の直近 `n` 行のうち同じグループの行を見る |

`values`、`list`、`mode`、パーセンタイルには `window` か `time_window` が必要です。

**グループが多い集計**：`stats ... by session` のグループが100万を超えると、一時ファイルに分けて少しずつまとめます。続く `where`、件数付きの `sort`、2つ目の `stats` なども分割したまま処理するため、グループ数に上限はありません。一時ファイルは名前を持たず、同じ利用者しか読めず、検索が終われば（異常終了でも）消えます。置き場所は `--temp`（標準は `$TMPDIR` か `/tmp`）で、空きが537MB（`--temp-keep-free-gb` で変更）を切る場合や、1つの検索で `--temp-max-gb` を超える場合は、その検索だけがエラーになります。受信と同じディスクに置くときは、受信側が必要とする空きより多く残してください。190万行をすべて別グループにした例では、全部をメモリに置くと8.4秒・1,044MB、ファイルを使うと2.5秒・502MBでした。

**式**：使える演算子と関数は[上の表](#expressions)のとおりです。文字列は二重引用符、`-` などを含む項目名は一重引用符で囲みます。

- 値のない項目との計算は「値なし」です。比較は真でも偽でもないため、`where NOT a=1` では `a` のない行は出ません（先頭の絞り込みの `NOT a=1` では出ます）。
- 数値のように書かれたログの文字列は、数値として扱います。引用符で囲んだ文字列と比べるときだけ、文字列の比較です（`bytes > 9` は数値、`bytes > "9"` は文字列）。
- 計算は小数9桁まで正確で、それを超えると64ビット浮動小数点数です。0で割ると「値なし」です。
- `_time` は計算では秒です。文字列と比べるときは時刻として読みます（`_time > "-1d@d"`）。
- JSONでは、ログの項目は文字列、計算や抽出の結果で数値のものは数値です。
- 正規表現はRustの `regex` の書式で、先読み・後読みと後方参照はありません。処理時間は長さに比例するため、検索が止まることはありません。

**項目**：JSONの項目は設定なしで使えます（入れ子は `net.port` の形）。どの行にも `_time`、`_raw`、`_pos`（[feed](feed.md#日本語)での位置）があります。その他の書式は、[上の例](#fields)のように `<store>/fields.conf` で定義します。定義は検索時に適用するため、変更しても取り込み直しは不要です。`time = 項目名` で時刻の項目を指定できますが、その場合は期間によるセルの読み飛ばしが効きません。

**SPLとの違いと制約**

- `--ignore-case` がなければ、値の**大文字と小文字を区別します**（SPLの検索は常に区別しません）。索引は小文字で単語を持つため、どちらでも索引を使えます。
- **単語**は、空白、タブ、`, { } [ ] ( ) : = / ? & ; | < > "`、`\` で終わります。`vssadmin.exe` で `C:\Windows\vssadmin.exe` が見つかり、JSONで `C:\\Windows\\vssadmin.exe` と書かれていても同じです。JSONが `\n` と書く改行の直後の単語も見つかります。文字列そのものはログに書かれたとおりに比べるため、複数のフォルダーにまたがるパスは、JSONでは `\` を2つ重ねて指定します。`項目=値` は本来の値で比べます。
- 実際のログ3,190万行（27.8GB、SplunkのBOTS v1）を4スレッドで検索した場合、まれな単語は `--ignore-case` の有無によらず0.05〜0.1秒です。`vssadm*.exe` のように途中に `*` がある単語は全セルを読み、35秒かかります。
- **保存形式4より前に書かれたパート**の索引には、小文字の単語も `\` に隣り合う単語もありません。`search` はそれでも漏れなく見つけますが、単語の検索では全セルを読みます（同じログで約10〜20秒）。`find` は古い索引をそのまま使うため、そこでは `\` に隣り合う単語を見落とします。
- `dedup`、`first`、`last`、`list` は到着順（古い順）です。SPLは新しい順なので、合わせるには前に `sort -_time` を書くか、`latest` を使います。
- `sort` に1万行の上限はありません。並べ替える行、少数のグループ内の異なる値、`top`・`rare`・`timechart` のグループが500万を超えるとエラーになり、途中までの結果は返しません。`stats` のグループ数に上限はありません。
- 集計後に存在しない列を指定するとエラーになります。
- JSONの `null` は「値なし」として扱います。配列と、コロンの前に空白がある項目は取り出しません。
- タブを4つ以上含むJSON行は、タブ区切りの文字列として扱います。
- `key=value` 形式の自動抽出はまだありません。`rex` は最初の一致だけを使います。
- `transaction` はありません。複数のログの順序を追う処理は HoundTrace が担当します。
- 検索用のネットワーク窓口と利用者ごとの権限は、まだありません。

**速度**：[上の表](#speed)のとおりです。結果はDuckDBと一致します。9つのうち、4スレッドでは7つ、1スレッドでは6つがDuckDBより速いか同等です。プロキシログで値の種類が多い列をすべて読む集計（ユーザー別・ホスト別の通信量）は、1スレッドでDuckDBの半分ほどの速さです。列を行の形ごとに分けて保存しているため、細かいブロックの展開に時間がかかります。検索時の最大メモリは、この試験では22MB以下でした。
