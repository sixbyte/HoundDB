# Operations

**English** · [日本語](operations.ja.md) · [Back to the README](../README.md)

The examples continue the [quick start](../README.md#quick-start).

Contents: [Ingesting files](#ingesting-files) · [Receiving logs](#receiving-logs) · [Removing old logs](#removing-old-logs) · [Full disk](#full-disk) · [Passing logs on](#passing-logs-on) · [Changing the version](#changing-the-version) · [Checking and repairing](#checking-and-repairing)

## Ingesting files

```sh
H=./target/release/hounddb
$H ingest data/demo/signin.log store [cell_mb] [threads]   # append a file as one part; 2 threads by default
$H count  store event New-InboxRule                        # lines with this value in this field
$H dump   store                                            # original bytes
```

## Receiving logs

Over TCP, in two terminals:

```sh
$H serve store2 127.0.0.1:7000 [part_mb] [cell_mb] [max_age_s] [merge_fan] --keep-days 90 --max-gb 500
$H send  127.0.0.1:7000 1 data/demo/signin.log             # 1 = client id
```

The receiver has no authentication or encryption. Keep it on localhost or behind a trusted proxy.

## Removing old logs

Without these options nothing is ever removed. `serve` checks every few seconds; `expire` does it once, for a store that no server is using.

| Option | Meaning |
|---|---|
| `--keep-days n` | remove a part when its newest line arrived more than `n` days ago |
| `--max-gb n` | remove the oldest parts until the store is not larger than this |
| `--guard file` | remove nothing from the position in this file on: a plain number, or JSON with `keep_from`. While the file cannot be read, nothing is removed |
| `--min-free-gb n` | `serve`: refuse new data below this much free space. At least enough to store everything already acknowledged (251 MB with the default sizes) |
| `--dry-run` | `expire`: only show what would be removed |

Parts are removed whole, oldest first, by **arrival time** as told by the system clock, not by the time inside the lines. A guard wins over both limits, so a reader that stands still lets the store grow. Removal cannot be undone. Stores that had parts removed cannot be opened by older versions.

## Full disk

The server refuses new batches with status 2 and goes on by itself once there is space. Senders keep the batch and try again. Searches and the feed keep working. If something else uses up the last bytes, the server stops; nothing acknowledged is lost, and it has to be started again.

## Passing logs on

`feed` hands all lines on to another program, such as the correlation engine HoundTrace, in order and resumable at any position:

```sh
$H feed store2 127.0.0.1:7001
$H tail 127.0.0.1:7001 [position|end] [store_id]
```

The protocol and the rules for a reader are in [feed.md](feed.md). The feed has no authentication or encryption either, and it gives every log to whoever can connect.

## Changing the version

Stores of format 2 and 3 are read as they are, without converting them. As soon as this version adds to a store, or joins or removes parts, the store has format 4, and earlier versions refuse to open it. To be able to go back, copy the store first. Words in old parts are [searched more slowly](search.md#words).

## Checking and repairing

```sh
$H verify data/demo/signin.log store    # compare with the original file
$H info   store                     # parts, rows and sizes
$H merge  store [fan]               # join small parts; the server also does this by itself
$H scrub  store [replica]           # check, and repair from a copy
```

Exit code 2 means that the answer is incomplete because stored data is damaged.
