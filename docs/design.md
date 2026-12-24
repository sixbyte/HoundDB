# Design

**English** · [日本語](design.ja.md) · [Back to the README](../README.md)

Contents: [Storage](#storage) · [Durability](#durability) · [Limits](#limits)

## Storage

A store is a set of immutable parts, a receive log, and a manifest that says which of them exist.

| Layer | File | Content |
|---|---|---|
| Residual | `part-*/cells.bin` | Values the rules cannot predict, as typed zstd blocks; ids are kept uncompressed in checksummed pages and read by row |
| Rules | end of each cell in `cells.bin` | Line skeletons, constants, dictionaries shared by similar columns, column dependencies |
| Map | `part-*/map.bin` | Bit-sliced membership filter, 30 bits per key, seeded per store |
| Summary | `part-*/summary.bin` | Value counts per JSON key for every 64 cells |
| Receive log | `wal-*` | Batches not yet turned into a part; searchable at once. A reader checks each record once, keeps only its place, and later checks only what was added |
| Manifest | `MANIFEST-*.a`, `.b` | Parts, file hashes, consumed log position, last batch per client; written twice |

Skeletons are discovered from quoting and delimiters, without a log-format definition.

The map holds the words of all values in lower case, so one map serves searches with and without regard to case.
Words also end at backslashes and behind the JSON escapes `\n`, `\r`, `\t` and `\u00XX`. Every filter records which rule it was
made with. Filters from before store format 4 hold case-sensitive texts between delimiters; they stay as they are, also when
parts are joined, and searches that such a filter cannot answer read the cells instead.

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

## Limits

- Search works on words, which end at delimiters and backslashes. `find corp` does not find `corp.example`, field names are not searched, and part of an ISO timestamp is not found.
- Numbers and times are not in the filters, so searching for a bare number reads every cell.
- The largest run had about 8,800 tiny cells, or 130 of normal size, so nothing here proves behaviour at petabyte scale. Disk and object-storage latency were not measured.
- `find` has no substring, regular expression or range search. `search` has them.
- One machine only: no replication. A lost disk loses the store unless you keep a copy.
- The map is the largest overhead for small logs with many unique ids (42 % of the Zeek store).
- The receiver has no authentication or encryption. Keep it on localhost or behind a trusted proxy.
- The feed has no authentication or encryption either, and it gives every log to whoever can connect.
- Checksums detect accidents, not an attacker with write access. Use write-once storage for evidence.
- Not detected: deleting the newest log while an older one still waits to be sealed, and removing exactly the last records of a log within about 50 ms of their arrival. Not tested: failing hardware that lies about syncs, and a disk with no free bytes at all.
- Power loss is simulated from recorded operations, not by cutting power to a real machine.
- The storage format is not stable yet. A new version may require rebuilding stores from the original logs.
