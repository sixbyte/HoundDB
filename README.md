<p align="center">
  <img src="docs/assets/banner.svg" alt="HoundDB: a compressed log database for threat hunting" width="100%">
</p>

<p align="center">
  <a href="LICENSE"><img src="https://img.shields.io/badge/license-Apache--2.0-257de0" alt="License: Apache 2.0"></a>
  <img src="https://img.shields.io/badge/written_in-Rust-b7410e" alt="Written in Rust">
  <img src="https://img.shields.io/badge/status-experiment-f2a600" alt="Status: experiment">
</p>

<p align="center">
  <b>English</b> · <a href="README.ja.md">日本語</a>
</p>

HoundDB is an append-only database for security logs. It stores **the rules that generate the data, plus what the rules cannot explain**. The same rules compress the logs, skip data during a search, and answer counts. The original log can always be restored byte for byte.

- **Finds rare values quickly.** An IP address, a hash or a session id in a log of more than 500 MB takes a few milliseconds.
- **Keeps the evidence.** Every line comes back exactly as it arrived, and 512 MB of real proxy logs take 28.4 MB.
- **Speaks a familiar language.** Searches look like Splunk's SPL: `stats`, `timechart`, `eval`, `rex`, `join` and more.
- **Needs no log format.** The structure of the lines is found from their quotes and delimiters.
- **Uses little memory.** Ingesting takes 71 to 99 MB at its peak.
- **Survives crashes.** A batch is acknowledged only after it is on disk. No acknowledged batch was lost in 10,000 simulated power failures.

> [!WARNING]
> **This is an experiment.** It is not for production, and the storage format can still change. Most measurements use synthetic logs. See [Limits](#limits).

## Quick start

You need [Rust](https://rustup.rs/) and a C compiler.

```sh
git clone https://github.com/sixbyte/HoundDB && cd HoundDB
cargo build --release
mkdir -p data/demo && ./target/release/gen data/demo 2550 190000     # synthetic logs, about 111 MB
H=./target/release/hounddb

$H ingest data/demo/signin.log db/demo   # 58.6 MB become 4.0 MB
$H find   db/demo 198.51.100.77          # look for a value; SHOW=1 prints the lines
$H verify data/demo/signin.log db/demo   # compare with the original, byte by byte
```

Now go hunting. Which sessions were used from more than one country?

```sh
$H search db/demo '| stats dc(country) as countries values(country) as seen by session user
                 | where countries > 1 | head 3'
```

```text
session                               user                       countries  seen
00a195b0-e709-4b29-9dd9-854d5c2ee121  u03906@corp.example.co.jp  2          JP\nNL
0451d95b-09d3-470f-a2f3-6304c2c8e2be  u04155@corp.example.co.jp  2          JP\nUS
06542148-e5a7-4c32-8d40-c17080877f10  u00957@corp.example.co.jp  2          JP\nUS
```

The output is tab-separated and aligned here for reading, with `\n` between the values of a list; `--json` gives JSON. The whole language is in the [search guide](docs/search.md).

## How it compares

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/assets/search-en-dark.svg">
  <img src="docs/assets/search-en-light.svg" alt="Bar chart of search times on real logs: HoundDB takes 0.02 to 125 ms, DuckDB on Parquet 33 to 418 ms" width="100%">
</picture>

Measured against DuckDB 2.0.1 on Parquet with zstd. Parquet has to test every text column here; it gets faster when the right column is known.

| | HoundDB or DuckDB + Parquet? |
|---|---|
| Text anywhere in a line, real logs | **HoundDB**, 2.4 to 7 times faster |
| Rare values, synthetic logs | **HoundDB**, 2 to 11 times faster |
| Peak memory | **HoundDB**, 71-99 MB against 155-195 MB for ingest |
| Aggregations, 4 threads | HoundDB is faster in 6 of 9, and 1.1 to 1.4 times slower in 3 |
| Size on disk | Mixed: 4-6 % smaller for proxy logs, equal for sign-ins, 37 % larger for Zeek |
| SQL, ecosystem, maturity | **DuckDB**, clearly |

Choose DuckDB and Parquet for general analysis. HoundDB is interesting when exact-value searches run constantly, or when the original log must stay recoverable. All numbers, with their conditions, are in the [benchmarks](docs/benchmarks.md).

## How it works

```mermaid
flowchart LR
    L[Log lines] --> W[Receive log<br/>synced, then acknowledged]
    W --> R{Find the rules}
    R -->|explained| S[Rules<br/>line shapes, constants, dependencies]
    R -->|not explained| D[Residual<br/>typed, compressed values]
    R --> M[Map and summary<br/>what is where,<br/>how many]
    S & D & M --> P[(Immutable part)]
```

- A search asks the **map** first and opens only the cells that may hold the value. If a value is nowhere, that takes 0.02 ms.
- The **summary** answers many counts without opening any cell.
- **Rules and residual** together give back the original bytes.
- Logs that have just arrived can be searched at once. Small parts are joined in the background.

The files, the order of writes and the behaviour after a crash are described in [Design](docs/design.md).

## Documentation

| Guide | Content |
|---|---|
| [Search](docs/search.md) | Language, functions, field definitions, JSON answer, differences from SPL |
| [Operations](docs/operations.md) | Receiving over TCP, removing old logs, full disk, repair |
| [Feed](docs/feed.md) | Protocol that hands every line to another program, in order and resumable |
| [Design](docs/design.md) | Storage layers, durability, all known limits |
| [Benchmarks](docs/benchmarks.md) | Real and synthetic logs, memory, fault tests, where the numbers come from |

## Limits

- One machine only, without replication. A lost disk loses the store unless you keep a copy.
- The receiver and the feed have **no authentication or encryption**. Keep them on localhost or behind a trusted proxy.
- `find` looks for whole words between delimiters or backslashes: `corp` does not find `corp.example`. `search` also has wildcards, regular expressions and ranges.
- Searching for a bare number reads every cell.
- Nothing here proves behaviour at petabyte scale, or detection quality on real incidents.

The [full list](docs/design.md#limits) is part of the design notes.

## Comparison tests

This repeats the comparison with DuckDB. Only the test scripts need these Python packages; HoundDB itself does not.

```sh
pip install duckdb xxhash && bench/run.sh
```

The script also runs the crash, damage and search tests. It creates about 1.08 GB of synthetic logs unless `data/proxy.log` already exists.

## License

[Apache License 2.0](LICENSE)
