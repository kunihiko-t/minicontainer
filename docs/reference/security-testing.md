# セキュリティテスト

MiniBundle parser、UART control-frame decoder、OCI Image Layoutのimport経路は
未信頼byte列を扱うため、境界テストと手書きcaseに加えてfuzz harnessで検証する。
harnessは標準libraryのみで動き、seedとcorpusが同じなら同じ入力列を生成する。

## 対象と検出器

対象は次の三つである。

- `bundle`: `minicontainer_bundle::parse`。
- `uart`: `minicontainer_protocol::Decoder`と`minicontainer_runtime::Session`。
  入力から決定性に分割点を導き、一度に渡した結果と、複数chunkに分けて渡した結果を比べる。
  最初のerrorまでのframeとevent、そのerror、errorがなければ終端での判定は、区切り方に依存してはならない。
- `oci`: `minicontainer_oci::import_bundle_with`。OCI layoutのJSON parser、
  descriptorのsizeとdigestの読み取り、configとbundleの照合を、メモリ上のlayoutで実行する。
  registry pullの応答も、同じJSON parserとconfigの照合を通る。

検出するのはpanic、hang、過大allocationの三つである。
parserが返す通常のerrorはfindingにしない。
`uart`で区切り方によって結果が食い違った場合は、harnessがpanicとして報告する。

### `oci`の入力形式

`oci`の入力は、`oci-layout`、`index.json`、manifest、config、layerの五つの文書を、
この順にNUL byteで区切った列である。
JSON文書は生のNULを含められないため、区切りは文書の中身と衝突しない。
四つ目の区切りより後ろは、NULも含めてすべてlayerとして扱う。
区切りが足りない入力では、欠けた文書のfileがlayoutに存在しない。

sizeとdigestは変異でほぼ必ず食い違うため、文書中のplaceholderは、
harnessが実際のbyte列から計算した値へ置き換えてからimportへ渡す。
`@LAYER_SIZE@`と`@LAYER_DIGEST@`はlayer、`@CONFIG_SIZE@`と`@CONFIG_DIGEST@`はconfig、
`@MANIFEST_SIZE@`と`@MANIFEST_DIGEST@`はmanifestを指し、digestは`sha256:<hex>`へ展開する。
layer、config、manifestの順に値を決めるので、どの文書を変異させても参照は整合し、
変異はJSONの解析と意味の検証まで届く。
importが成功した入力では、返り値がlayerのbyte列と一致し、
MiniBundleとしてparseできることも確かめる。
harnessはblobを実際のdigestのpathへ置くため、fileの中身が宣言したdigestと
食い違う改ざんはこの形式で表せない。digest不一致の経路は単体テストが受け持つ。

## 使い方

```sh
cargo xtask fuzz --target bundle
cargo xtask fuzz --target uart --seed 7 --iters 50000 --time-limit 300
cargo xtask fuzz --target oci --iters 50000
```

findingがあると入力を`target/fuzz/`へ保存し、終了code 1で再現commandを表示する。

```sh
cargo xtask fuzz --target uart --input 'target/fuzz/uart-000000000000001b-1234.bin'
```

`--input`は変異なしで一つのfileをそのまま再生する。
CIではchecked-in corpusの決定性replayをxtask単体テスト段階で実行する。
`cargo xtask check`と`check-host`はその後のphaseとして、固定seed・上限付きの
変異smoke (bundle 500入力、uart 2000入力、oci 2000入力、各60秒上限) を実行する。
corpusが同じならsmokeも決定的であり、CIでは毎回同じ入力列を試す。

## 制限

| 項目 | 既定値 | 指定方法 |
| --- | --- | --- |
| 乱数seed | 27 | `--seed` |
| 入力数 | 10000 | `--iters` |
| 入力上限 | 128 KiB | `--max-bytes` |
| 入力あたりtimeout | 5秒 | `--input-timeout` |
| 全体の制限時間 | なし | `--time-limit` |
| 入力あたりallocation上限 | 16 MiB | 固定 |

入力上限は生成入力とcorpus seedの切り詰めに使う。
replayはfileを切り詰めず、そのまま実行する。

## findingを回帰テストへ固定する

1. 表示された再現commandでfindingを再確認する。
2. 入力を可能な範囲で縮小し、`xtask/corpus/<target>/`へ内容由来の名前で追加する。
3. `cargo test -p xtask --locked --test fuzz_corpus`でreplayを確認する。
4. 修正後はfocused testと`cargo xtask check-host`を実行する。

## corpus保存方針

- seedはKB単位の小さなfileに保つ。正常系の最小形と、既知の異常形
  (切詰め、不正magic、不正length、空入力)を両方置く。
- 追加前に内容を確認してから`git add`する。
  公開条件の検査は非UTF-8のfileを読み飛ばすが、目視確認は省略しない。
- 後方互換を保証する旧version入力はcorpusへ残す。
  `xtask/corpus/bundle/abi-v1.0.bin`はABI v1.0のMiniBundleで、
  [互換性ポリシー](compatibility.md)が定める受理範囲を固定する。
  `tests/fixtures/compat/`のfixtureと同じbyte列である。
- protocolの新版で追加されたframe kindは、受理形と拒否形の両方をseedへ置く。
  uart corpusはABI v1.1の`Stdin` (`stdin-*.bin`) とv1.2の`ProcExit`
  (`proc-exit*.bin`) を含む。
- oci corpusは、`minictr image export-oci`が書いたlayoutのsizeとdigestを
  placeholderへ置き換えて作る。importが成功するfileは名前を`valid-`で始め、
  成功する形と各検証で止まる形の両方を置く。`valid-literal-digests.bin`だけは
  placeholderを使わない。digestやsizeの記述そのものへの変異が、参照先fileの
  欠落やsizeの不一致で止まる経路の起点になる。
  `valid-`のfileだけがimportに成功することは、xtaskの単体テストが検査する。

## 対象外

- QEMU全体のfuzz。
- 無期限CI job。
- coverage値の保証。
