# HoundDB feed, version 1

[日本語](#日本語)

The feed gives other programs, such as a correlation engine, every stored line once, in order, and lets them continue where they stopped.

```sh
hounddb feed <store> 127.0.0.1:7001              # serve the feed; runs beside `serve`, or without it
hounddb tail 127.0.0.1:7001 [position|end] [id]  # simple reader: lines on stdout, store id and position on stderr
```

## Model

- A store is one stream of lines in **arrival order**, the same bytes that `dump` prints. It is not sorted by event time.
- A **position** is a byte offset in that stream (u64). The first line is at 0. The next position is the position of a chunk plus its length.
- Positions survive sealing, merging, restarts and `scrub`. If `serve` or `expire` removes old logs, the stream starts later, but the positions of all other lines stay the same.
- The **store id** (8 bytes) says which store a position belongs to. Always keep the two together.
- Only **durable** data is sent: what a reader has seen is still there, at the same position, after a power loss.
- What was handed out is **searchable**: a `find` or `count` that starts after a line arrived sees that line, also while logs are being sealed or parts merged.
- Every line ends with `\n`. If an ingested file lacks the last one, the feed adds it.
- Lines carry no metadata. The client id of the sender is not available.

The server keeps no state about readers. Several can read independently, at most 16 at a time.

## Protocol

TCP. All integers are little-endian. Both directions use one frame format:

| Offset | Type | Field |
|---|---|---|
| 0 | 4 bytes | `HDF1` |
| 4 | u32 | payload length |
| 8 | u64 | kind |
| 16 | u64 | position |
| 24 | u64 | XXH3-64 of the payload, seed = kind XOR position |
| 32 | bytes | payload |

| Kind | Name | From | Position | Payload |
|---|---|---|---|---|
| 1 | OPEN | reader | where to start; 2^64-1 = only new lines | empty, or the store id saved with the position |
| 2 | READY | feed | where it will start | store id, 8 bytes |
| 3 | DATA | feed | of the first line | one or more whole lines |
| 4 | IDLE | feed | reached so far | empty |
| 5 | STOP | feed | where it stopped | code u64, next u64, message in UTF-8 |

1. The reader connects and sends one OPEN within 10 seconds. It sends nothing after that.
2. The feed answers READY, then DATA frames without gaps: each starts where the previous one ended.
3. IDLE means that the reader has everything that is durable. It is sent on catching up and then every second.
4. After STOP the feed closes the connection.

A DATA frame holds about 1 MiB, or a single line if that is longer. A slow reader simply slows its own connection down; receiving is not affected.
If nothing arrives for 30 seconds, treat the connection as lost.

| STOP code | Meaning | What to do |
|---|---|---|
| 1 | Bad request | Fix the reader |
| 2 | Position belongs to another store | Ask the operator; do not continue |
| 3 | Position is not the start of a line | Saved position is wrong; do not continue |
| 4 | Position is behind the end of the store | The store was replaced by an older copy; ask the operator |
| 5 | Stored data is damaged | See below |
| 6 | Too many readers | Try again later |
| 7 | The position is older than what the store keeps | Connect with `next`, the first readable position, and record that lines are missing |

**Damage** never causes a silent gap. The feed stops in front of it. Repair with `scrub <store> <replica>` and connect again with the same position.
To accept the gap instead, connect with `next`, the first readable position behind it, and record that lines are missing. `next` is 0 if it is not known.
In parts written before this version, `next` is the end of the part, because the sizes of their cells were not recorded.

A closed connection without STOP is harmless: connect again with the last saved position.

## Rules for a correlation engine

1. **Save the store id, the position and the correlation state in one atomic step.** After a restart, load all three and send OPEN with that position. Lines after the last save arrive again, and the state is exactly the one that has not seen them yet.
2. **Give each alert a fixed id**, for example rule + store id + position of the line that triggered it. After a restart the same alert is then raised with the same id and can be dropped.
3. The position of a line inside a DATA frame is the frame's position plus the offset of the line in the payload.
4. Save after a number of frames or seconds, not after each line. It only decides how much is read again.
5. Expect lines that are out of order in event time, because several senders are interleaved.
6. For questions about the past, use `find` or `count`.

An engine in Rust can use `hounddb::feed::Client`. `tests/feed.py` contains a complete reader in about 30 lines of Python.

## Limits

- **No authentication or encryption, and whoever can connect can read every log.** Keep it on localhost or behind a trusted proxy. It has its own address, so senders do not need access to it.
- `feed` must run on the machine that holds the store; network file systems are not supported.
- A line is handed out about 50 ms after its acknowledgement (up to about 60 ms in the test, with single lines).
- If the receiver is killed within about 50 ms of an acknowledgement, those last lines are sent only after it has been started again.
- Restoring an older copy of a store keeps its id. If it has already grown past the saved position with different data, the feed cannot tell. Reset the engine after such a restore.
- Data written before this version can be read as well, but starting in the middle of a large old part first decodes everything in front of it in that part.

## 日本語

相関エンジンなど別のプログラムに、保存した全行を順番どおりに1回ずつ渡し、止まった場所から続きを読めるようにする口です。

```sh
hounddb feed <store> 127.0.0.1:7001              # 配信口。serve と並べて動かす。serve がなくても動く
hounddb tail 127.0.0.1:7001 [位置|end] [ID]       # 簡易な読み手。行は標準出力、ストアIDと位置は標準エラーに出す
```

### 考え方

- ストア全体を、**到着順**に並んだ1本の行の列とみなします。中身は `dump` の出力と同じバイト列です。イベント時刻の順ではありません。
- **位置**は、その列の先頭からのバイト数です（u64）。最初の行は0です。次の位置は「受け取った塊の位置＋長さ」です。
- パート化、統合、再起動、`scrub` をしても位置は変わりません。`serve` や `expire` が古いログを消すと列の先頭は後ろにずれますが、残った行の位置は変わりません。
- **ストアID**（8バイト）は、その位置がどのストアのものかを示します。必ず位置と一緒に保存してください。
- **ディスクに確定したデータだけ**を渡します。一度渡した行は、停電の後も同じ位置に残っています。
- 渡した行は、その時点で必ず**検索にも出ます**。行を受け取った後に始めた `find` と `count` には、パート化や統合の最中でもその行が含まれます。
- すべての行は `\n` で終わります。取り込んだファイルの末尾に改行がなければ補います。
- 行に付加情報はありません。送信元の番号は取得できません。

配信口は読み手の状態を持ちません。複数の読み手が別々に読めます（同時に16まで）。

### 通信の形式

TCPです。整数はすべてリトルエンディアンで、双方向とも同じ枠を使います。

| 先頭から | 型 | 内容 |
|---|---|---|
| 0 | 4バイト | `HDF1` |
| 4 | u32 | 本体の長さ |
| 8 | u64 | 種類 |
| 16 | u64 | 位置 |
| 24 | u64 | 本体のXXH3-64。シードは「種類 XOR 位置」 |
| 32 | バイト列 | 本体 |

| 種類 | 名前 | 送り手 | 位置 | 本体 |
|---|---|---|---|---|
| 1 | OPEN | 読み手 | 読み始める位置。2^64-1なら今後の行だけ | 空、または位置と一緒に保存したストアID |
| 2 | READY | 配信口 | 実際に始まる位置 | ストアID（8バイト） |
| 3 | DATA | 配信口 | 先頭の行の位置 | 1行以上の完全な行 |
| 4 | IDLE | 配信口 | ここまで渡した位置 | 空 |
| 5 | STOP | 配信口 | 止まった位置 | コードu64、next u64、UTF-8の説明文 |

1. 読み手は接続後10秒以内にOPENを1回送ります。その後は何も送りません。
2. 配信口はREADYを返し、続けてDATAを隙間なく送ります。各DATAは、直前のDATAの終わりから始まります。
3. IDLEは、確定済みの行をすべて渡したことを示します。追いついた時と、その後1秒ごとに送ります。
4. STOPを送ると、配信口は接続を閉じます。

DATAは約1MiBです。1行がそれより長い場合は、その1行だけを入れます。読み手が遅くても、遅れるのはその接続だけで、受信には影響しません。
30秒間何も届かなければ、切断とみなしてください。

| STOPのコード | 意味 | 対応 |
|---|---|---|
| 1 | 要求が不正 | 読み手を直す |
| 2 | 別のストアの位置 | 続行せず、運用者に確認する |
| 3 | 行の先頭ではない位置 | 保存した位置が誤り。続行しない |
| 4 | ストアの終わりより先の位置 | 古い複製に差し替わっている。運用者に確認する |
| 5 | 保存データの破損 | 下記 |
| 6 | 読み手が多すぎる | 時間をおいて再接続する |
| 7 | 位置が、保存している範囲より古い | `next`（読める先頭の位置）で接続し直し、欠けた行があることを記録する |

**破損**があっても、黙って飛ばすことはありません。その手前で止まります。`scrub <store> <replica>` で修復し、同じ位置で接続し直してください。
欠落を受け入れて進む場合は、破損の後で最初に読める位置 `next` で接続し、欠落があったことを記録してください。`next` が0なら、読める位置は不明です。
この版より前に書いたパートでは、セルの長さを記録していないため、`next` はパートの終わりになります。

STOPなしで切断された場合は、最後に保存した位置で接続し直せば問題ありません。

### 相関エンジン側の決まり

1. **ストアID、位置、相関の状態を、1回の不可分な操作で保存します。** 再起動時は3つを読み込み、その位置でOPENを送ります。最後の保存より後の行はもう一度届きますが、状態もその行を見る前に戻っているため、ずれません。
2. **警告に固定の番号を付けます。** 例は「ルール＋ストアID＋きっかけになった行の位置」です。再起動後に同じ警告がもう一度出ても、番号が同じなので捨てられます。
3. DATAの中の行の位置は、「DATAの位置＋本体の中での行の先頭」です。
4. 保存は1行ごとではなく、一定の数のDATAごと、または数秒ごとで十分です。間隔で変わるのは、読み直す量だけです。
5. 複数の送信元が混ざるため、イベント時刻は前後します。
6. 過去の確認には `find` と `count` を使います。

Rustで作る場合は `hounddb::feed::Client` を使えます。`tests/feed.py` には、Pythonで約30行の読み手があります。

### 制約

- **認証と暗号化はなく、接続できる相手は全ログを読めます。** localhostか、信頼できるプロキシの内側で使ってください。受信口とは別のアドレスなので、ログの送信元に公開する必要はありません。
- `feed` は、ストアのあるマシンで動かしてください。ネットワークファイルシステムには対応していません。
- 行が渡るのは、受信確認の約50ミリ秒後です（1行ずつ送った試験で最大約60ミリ秒）。
- 受信確認から約50ミリ秒以内に受信側が強制終了した場合、最後の数行は、受信側を再起動した後に渡ります。
- 古い複製からストアを戻しても、IDは同じです。戻した後に別のデータが保存済みの位置を越えて溜まると、配信口には見分けられません。このような復元の後は、エンジンの状態を初期化してください。
- この版より前のデータも読めます。ただし、大きな古いパートの途中から始めると、そのパートの先頭からそこまでを先に復元します。
