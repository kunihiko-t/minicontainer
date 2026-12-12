# 監視起動と保存記録

この章は、`minictr start`でguestを監視役processへ任せて起動し、別のterminalから結果と出力へ再接続する方法を説明する。
`run`と`run --detach`は第8章と第9章を参照する。
契約の正は[監視起動と結果への再接続](../reference/supervised-v1.md)、保存の内部基盤は[監視と永続結果の内部基盤](../reference/run-recording.md)である。

## 三つの起動方法

`minictr`には、guestを起動する方法が三つある。

| 方法 | commandが戻る時点 | guestの終了code | guestの出力 | QEMUの回収 |
| --- | --- | --- | --- | --- |
| `run` | QEMUの終了と後始末の後 | `run`の終了codeになる | 端末へ逐次転送する | `run`自身が行う |
| `run --detach` | guestのREADYを確かめた後 | hostへ届かない | payload directoryの`uart.log` | `stop`で行う |
| `start` | guestのREADYを確かめた後 | `status --wait`で受け取る | storeの保存log | 監視役が行う |

`run`はterminalを占有する代わりに、終了codeと出力をその場で返す。
`run --detach`はsupervisorを残さないため、guestが終了しても結果を受け取る経路がない。
`start`はこの二つの間にあり、commandはすぐ戻るが、監視役processが`run`と同じ処理を最後まで続けて結果を保存する。
保存した結果は同じstoreと記録IDで読めるため、起動したterminalを閉じた後でも別のterminalから確かめられる。

## 一通り試す

[クイックスタート](../../README.md#クイックスタート)と同じ`hello` imageと変数`STORE`、`KERNEL`で、起動から削除までを順に実行する。
sourceから試す場合は、`minictr`を`cargo run -p minictr --locked --`へ読み替える。
`hello`は標準出力へ`hello from guest`、標準エラー出力へ`guest stderr`と書いて42で終わる。

```sh
id="$(minictr start --store "$STORE" --kernel "$KERNEL" hello)"
minictr status --store "$STORE" "$id"
code=0
minictr status --store "$STORE" --wait --timeout-ms 10000 "$id" || code=$?
echo "exit=$code"
minictr logs --store "$STORE" "$id"
minictr record list --store "$STORE"
minictr record remove --store "$STORE" "$id"
```

```text
running	-	i-<QEMUのpid>
exited	42	-
exit=42
hello from guest
guest stderr
RECORD	STATE	CODE	INSTANCE	IMAGE	AGE
r-<監視PID>-<開始token>-0	exited	42	-	hello	<経過秒>s
r-<監視PID>-<開始token>-0 removed
```

最初の`status`はguestの実行中に問い合わせた場合の行であり、guestが既に終わっていれば`exited`の行になる。
`status --wait`はguestの終了code 42を自分の終了codeとして返すため、`set -e`のshellでも止まらないよう`|| code=$?`で受けている。

## 起動の流れ

`start`はtagを解決してbundleを検証してから、自分自身の実行fileを内部用の引数`__minictr-supervise-v1`付きで起動し直し、それを監視役にする。
存在しないtagや壊れたbundleは、この時点で監視役を起こさずに125で終わる。
監視役は`start`とは別のprocess groupで動き、bundleをpipeで受け取る。
guestの出力は保存logへ書き、端末へは転送しない。
監視役自身の標準エラー出力も捨てる。

監視役は準備の段階ごとに、制御用のpipeへ次の三行を順に書く。

1. `record <記録ID>`：storeの`results/`へ記録directoryと未確定の結果を作った。
2. `instance i-<pid>`：QEMUを起動し、storeの`run/`へinstance stateを登録した。
3. `ready`：guestのREADYを受け取った。

`start`はこの三行を順に確かめてから、記録IDだけを標準出力へ一行出して0で終わる。
終了code 0はREADYを確かめたことを表し、guestの成功を表さない。
監視役はその後もUARTを最後まで読み、QEMUの終了statusの確認、reap、payloadとstateの回収を終えてから結果を確定させる。
QEMUのinstance stateは`run`コマンドと同じくstoreの`run/`へ登録するため、実行中は`ps`にも`live`の行として出る。

記録ID `r-<監視PID>-<開始token>-<連番>`の`<監視PID>`は監視役processのPID、`<開始token>`はそのprocessの開始時刻を表す値である。
二つを組み合わせることで、PIDが再利用されても別のprocessと取り違えない。
`<連番>`は同じ監視役が作った記録の通し番号であり、`start`では通常0になる。
guestのstdinは常にEOFであり、`start`には入力を転送する経路がない。

## 二つの期限

`start`の`--timeout-ms`（既定5000）は、READYを待つ期限であると同時に、監視役が実行全体に課す期限でもある。
期限までに終わらない実行は、監視役がQEMUを止めて`failed`（125）として保存する。
長く動くguestを`start`で起動するときは、実行に必要な時間を`--timeout-ms`へ指定する。

`status --wait`の`--timeout-ms`（既定2000）は、結果を待つ問い合わせだけの期限である。
この期限が切れても実行は止まらず、`status`は`running`の行を出して125で終わる。

## 結果の確認

`status`は記録IDを一つ取り、headerなしのtab区切りで`STATE CODE INSTANCE`の一行を出す。

| STATE | CODE | 意味 | `--wait`なしの終了code |
| --- | --- | --- | --- |
| `running` | `-` | 監視役が生きており、結果はまだ確定していない | 0 |
| `exited` | guestの終了code | guestが終了し、QEMUの回収と結果の保存を終えた | 0 |
| `failed` | 125 | timeout、`stop`による停止、protocol破損、QEMUの失敗など、host側の失敗を保存した | 125 |
| `unknown` | `-` | 監視役を失い、結果が確定していない | 125 |

`running`は監視役が生きていることだけを示し、guestの進み具合や成功を保証しない。
`unknown`は成功とも失敗とも推測しない状態であり、UARTに終了通知が出ていても成功へ変えない。
INSTANCE列は、記録が登録したQEMUが同じprocessとして残っている間だけ`i-<pid>`を出し、それ以外は`-`を出す。

`--wait`を付けると、結果が`running`以外になるまで待つ。
`exited`ならguestの終了code（0〜255）を自分の終了codeとして返し、`failed`と`unknown`は125を返す。
0〜255に収まらないguestの終了codeは、CODE列にそのまま出したうえで125を返す。

## 出力の表示と追従

`logs`は記録の保存logを、guestの標準出力はhostの標準出力へ、標準エラー出力はhostの標準エラー出力へ、byteのまま出す。
二つのstreamの前後関係は保存していないため、標準出力を出し切ってから標準エラー出力を出す。
保存logは二つのstreamの合計で1 MiBまでであり、利用者が`logs`を実行したときだけ表示する。
出力はguestの成否を表さないため、結果は`status`で確かめる。

```sh
minictr logs --store "$STORE" --tail 20 "$id"
minictr logs --store "$STORE" --follow "$id"
minictr logs --store "$STORE" --follow --tail 0 "$id"
```

`--tail N`は、二つのlogのそれぞれで末尾N行だけを出す。
行はstreamごとに数えるため、標準出力と標準エラー出力を合わせた末尾N行にはならない。

`--follow`は、記録が`running`の間は約100 msごとに保存logを読み直して増えた分を出し続け、結果が確定した後に0で終わる。
既に確定した記録には、`logs`と同じ内容を出してすぐ終わる。
`--tail N`と併せると、追従を始める時点の保存分は末尾N行だけを出し、その後に増えた分は全て出す。
このため`--follow --tail 0`は、これから出る分だけを表示する。
Ctrl-Cなどのsignalで止まるのは追従だけであり、`logs`は125で終わるが実行は続く。

## 実行を止める

実行中の記録は、記録IDを`stop`へ渡して止める。

```sh
minictr stop --store "$STORE" "$id"
```

`stop`は記録が起動時に登録したQEMUを、`i-<pid>`の`stop`と同じ照合と手順で止める。
SIGTERMを送り、`--timeout-ms`（既定2000）のgraceの後も残っていればSIGKILLし、payloadとstateを回収する。
その後、監視役が結果を確定させるまで最大5秒待ってから、記録IDの一行を出して0で終わる。
止めた直後の`status`は待たずに確定した結果を返し、監視役が生きていれば`failed`、監視役を失っていれば`unknown`になる。
保存した結果とlogは消さない。

止めるQEMUの登録が無い記録、たとえば既に`exited`になった記録や二度目の`stop`は、何も止めずに125で終わる。

```text
minictr: 記録r-<監視PID>-<開始token>-0には止めるQEMUの登録がない（exited）
```

## 記録の一覧と削除

記録は明示的に消すまで`results/`に残り、保持期間による自動削除はない。
`record list`はheader行の後に、記録IDの文字列順で1記録1行を出す。
STATE、CODE、INSTANCEの判定は`status`と同じであり、読めない記録は`corrupt`、削除が途中で止まった記録は`removing`として出す。
IMAGEは`start`に渡したtag、AGEはQEMUを登録してからの経過時間で、`ps`の同名の列と同じ表記である。
この二つは記録がQEMUを登録したときに保存した値から作るため、確定した記録にも残る。
消す前に、どのimageをいつ動かした記録かを確かめられる。

```sh
minictr record list --store "$STORE"
minictr record remove --store "$STORE" "$id"
minictr record prune --store "$STORE"
minictr record prune --store "$STORE" --force
```

`record remove`が消すのは、`exited`と`failed`の記録と、監視役を失った`unknown`の記録だけである。
`running`の記録と、INSTANCE列に`i-<pid>`が出る記録は消さずに125で終わる。
後者は消すと止める対象を辿れなくなるため、先に`stop`で回収する。

`record prune`は、`record remove`が今消せる記録をまとめて扱う。
`--force`が無ければ候補の記録IDを1行ずつ出すだけで何も消さず、`--force`を付けたときだけ消して`<記録ID> removed`を1行ずつ出す。

## 監視役を失ったとき

監視役は通常のユーザーprocessであり、SIGKILLやhostの再起動で失われ得る。
監視役を失った記録は`unknown`になり、残ったQEMUの自動回収は保証しない。
QEMUが残っていれば、記録IDの`stop`か、`ps`で確かめた`i-<pid>`の`stop`で回収する。
QEMUが既に終わってstateだけが残っていた場合、`stop`はstateを回収し、標準エラー出力へ`already gone`を含む行を出して0で終わる。
回収を終えた`unknown`の記録は、`record remove`で消せる。

## 複数taskのbundle

manifest v2のbundleも`start`で起動できる。
READYにはABI minor 2以上を要求し、minorが足りないguestは記録IDを出さずに125で終わる。
記録のCODEはforeground実行と同じく、PID順で最初の非zero codeであり、全taskが0なら0になる。
`status`はexitedのv2の記録について、PID別の結果を`minictr: process pid=N code=C`の行でPID順に標準エラー出力へ出す。
この診断文言は安定した公開契約ではない。
保存logは全taskで共有するstreamであり、`logs`はtask別に分けない。
詳しくは[複数taskの実行](../reference/multi-task.md)を参照する。

## よくある失敗

- `start`の終了code 0を見て、guestが成功したと判断する。0はREADYの確認だけを表すため、結果は`status --wait`で確かめる。
- 長く動くguestの記録が`failed`になる。`start`の`--timeout-ms`は実行全体の期限でもあり、既定は5秒である。
- `status --wait`が`running`を出して125で終わる。待つ期限（既定2秒）が切れただけで、実行は続いている。`--timeout-ms`を延ばして問い合わせ直す。
- `logs`の出力順が実行時の順と違う。二つのstreamは別々に保存しており、`logs`は標準出力を出し切ってから標準エラー出力を出す。
- READYの前に失敗した`start`の記録が残る。監視役が記録を作った後の失敗では記録が`results/`に残り（通常は`failed`）、標準エラー出力の`minictr: record=<記録ID>`の行がその記録を指す。`status`で確かめ、`record remove`か`record prune --force`で消す。
- `record remove`が125で終わる。記録が`running`か、INSTANCE列に`i-<pid>`が出ている。終了を待つか、`stop`で回収してから消す。
- `stop`が125で終わる。記録には止めるQEMUの登録が無く、実行は既に終わっている。結果は`status`で読める。
- `logs`へ`i-<pid>`を渡す。`logs`は記録IDだけを受け付け、構文の誤りとして2で終わる。`run --detach`のinstanceには保存結果も保存logも無く、`status`へ渡しても125で終わる。
