<p align="center">
  <img src="docs/assets/banner.svg" alt="HoundDB：脅威ハンティング向けの圧縮ログデータベース" width="100%">
</p>

<p align="center">
  <a href="LICENSE"><img src="https://img.shields.io/badge/license-Apache--2.0-257de0" alt="ライセンス：Apache 2.0"></a>
  <img src="https://img.shields.io/badge/written_in-Rust-b7410e" alt="Rustで記述">
  <img src="https://img.shields.io/badge/status-experiment-f2a600" alt="状態：実験段階">
</p>

<p align="center">
  <a href="README.md">English</a> · <b>日本語</b>
</p>

HoundDBは、セキュリティログ向けの追記型データベースです。**データを生み出す「規則」と、規則で説明できない差分だけを保存します。** 同じ規則を、圧縮、検索時の読み飛ばし、件数の集計に共通で使います。元のログは、いつでも1バイト単位で復元できます。

- **希少な値をすぐに見つける**：500MBを超えるログから、IPアドレス、ハッシュ、セッションIDを数ミリ秒で探せます。
- **証拠を残す**：どの行も届いたときのまま取り出せます。実際のプロキシログ512MBは28.4MBになりました。
- **なじみのある検索言語**：`stats`、`timechart`、`eval`、`rex`、`join` など、SplunkのSPLに似た書き方で検索できます。
- **書式の定義が不要**：行の構造は、引用符と区切り文字から自動で見つけます。
- **メモリが少なくて済む**：取り込み時の最大メモリは71〜99MBです。
- **障害に強い**：ディスクに確定してから受信確認を返します。停電を模擬した1万件の試験で、確認済みデータの欠落はありませんでした。

> [!WARNING]
> **実験段階です。** 本番利用には対応せず、保存形式も変わる可能性があります。計測の大半は合成ログによるものです。[制約](#制約)を参照してください。

## クイックスタート

[Rust](https://rustup.rs/) とCコンパイラが必要です。

```sh
git clone https://github.com/sixbyte/HoundDB && cd HoundDB
cargo build --release
mkdir -p data/demo && ./target/release/gen data/demo 2550 190000     # 合成ログ、約111MB
H=./target/release/hounddb

$H ingest data/demo/signin.log db/demo   # 58.6MBが4.0MBになる
$H find   db/demo 198.51.100.77          # 値を探す。SHOW=1で行を表示
$H verify data/demo/signin.log db/demo   # 元のファイルと1バイト単位で比較
```

次は脅威を探してみます。複数の国から使われたセッションはどれでしょうか。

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

実際の出力はタブ区切りで、ここでは見やすく桁をそろえています。`\n` はリストの値の区切りです。`--json` を付けるとJSONになります。検索言語の全体は[検索ガイド](docs/search.md#日本語)にあります。

## 比較

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/assets/search-ja-dark.svg">
  <img src="docs/assets/search-ja-light.svg" alt="実ログでの検索時間の棒グラフ。HoundDBは0.02〜125ミリ秒、Parquetを読むDuckDBは33〜418ミリ秒" width="100%">
</picture>

比較対象は、zstdで圧縮したParquetを読むDuckDB 2.0.1です。ここでは、Parquetは文字列の列をすべて調べます。探す列が決まっていれば、これより速くなります。

| 観点 | HoundDBか、DuckDB＋Parquetか |
|---|---|
| 行全体からの文字列検索（実ログ） | **HoundDB**が2.4〜7倍速い |
| 希少な値の検索（合成ログ） | **HoundDB**が2〜11倍速い |
| 最大メモリ | **HoundDB**が少ない。取り込み時は71〜99MB（DuckDBは155〜195MB） |
| 集計（4スレッド） | 9種類のうち6種類でHoundDBが速く、3種類で1.1〜1.4倍遅い |
| 保存サイズ | 一長一短。プロキシログは4〜6%小さく、サインインログは同じ、Zeekは37%大きい |
| SQL、周辺ツール、成熟度 | **DuckDB**が明確に優位 |

汎用の分析にはDuckDBとParquetが向いています。HoundDBに意味があるのは、完全一致検索を常時大量に回す場合か、原本を復元できる状態で残す必要がある場合です。すべての数値と計測条件は[計測結果](docs/benchmarks.ja.md)にあります。

## 仕組み

```mermaid
flowchart LR
    L[ログの行] --> W[受信ログ<br/>確定してから<br/>受信確認]
    W --> R{規則を見つける}
    R -->|説明できる| S[規則<br/>行の骨格、定数、依存関係]
    R -->|説明できない| D[差分<br/>型ごとに<br/>圧縮した値]
    R --> M[地図と要約<br/>どこに何が<br/>何件あるか]
    S & D & M --> P[(書き換えない<br/>パート)]
```

- 検索は、まず**地図**を調べ、その値がありそうなセルだけを開きます。どこにもない値なら0.02ミリ秒で終わります。
- 件数の多くは、セルを開かずに**要約**だけで答えます。
- **規則と差分**を合わせると、元のバイト列に戻ります。
- 届いたばかりのログもすぐに検索できます。小さなパートは裏で統合します。

ファイルの構成、書き込みの順序、障害後の動作は[設計](docs/design.ja.md)で説明しています。

## ドキュメント

| 文書 | 内容 |
|---|---|
| [検索](docs/search.md#日本語) | 言語、関数、項目の定義、JSONでの結果、SPLとの違い |
| [運用](docs/operations.ja.md) | TCPでの受信、古いログの削除、ディスク満杯、修復 |
| [配信](docs/feed.md#日本語) | 全行を順番どおりに別のプログラムへ渡す通信の形式 |
| [設計](docs/design.ja.md) | 保存の層、耐障害性、すべての制約 |
| [計測結果](docs/benchmarks.ja.md) | 実ログと合成ログ、メモリ、障害試験、数値の出所 |

## 制約

- 1台構成で、複製機能はありません。複製がなければ、ディスクの故障でストアを失います。
- 受信口と配信口に**認証と暗号化はありません**。localhostか、信頼できるプロキシの内側で使ってください。
- `find` は、区切り文字か `\` で囲まれた単語全体を探します。`corp` で `corp.example` は見つかりません。`search` ではワイルドカード、正規表現、範囲も使えます。
- 数値だけの検索は全セルを読みます。
- PB規模での挙動や、実際のインシデントでの検知精度を示すものではありません。

[すべての制約](docs/design.ja.md#制約)は設計の文書にあります。

## 比較試験

DuckDBとの比較を再実行します。次のPythonパッケージは試験用のスクリプトだけが使い、HoundDB自体には不要です。

```sh
pip install duckdb xxhash && bench/run.sh
```

異常終了、破損、検索の試験も、あわせて実行します。`data/proxy.log` がなければ、約1.08GBの合成ログを作ります。

## ライセンス

[Apache License 2.0](LICENSE)
