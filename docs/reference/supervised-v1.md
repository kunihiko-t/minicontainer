# 監視起動と結果への再接続

`minictr start` はMiniBundle（manifest v1とv2）を監視役process経由で起動する。guestのREADYを確認してから、標準出力へ保存記録ID `r-<監視PID>-<開始token>-<連番>` を一行返す。起動commandの終了code 0はREADY確認を表し、guestの正常終了を表さない。`--timeout-ms`（省略時5秒）はREADYを待つ期限であり、監視役が実行全体に課す期限でもある。期限までに確定しない実行はQEMUを止めてfailedとして保存する。入力はEOFとし、共有stdout/stderrはownerだけが読める保存logへ記録する。task別I/Oはまだ対応しない。

```sh
id=$(minictr start --store /path/to/store --kernel /path/to/minios-kernel --timeout-ms 10000 hello)
minictr status --store /path/to/store "$id"
minictr status --store /path/to/store --wait --timeout-ms 12000 "$id"
minictr logs --store /path/to/store "$id"
minictr logs --store /path/to/store --follow "$id"
```

`minictr status` は別のterminalから同じstoreとIDで再接続できる。出力はheaderなしのtab区切り `STATE CODE INSTANCE` 一行。

| STATE | CODE | 意味 |
| --- | --- | --- |
| running | - | 同じidentityの監視役が生存し、結果は未確定 |
| exited | guest code | guest終了、QEMUの実status確認・wait/reap・payloadとstate回収、結果保存が完了 |
| failed | 125 | host/runtimeの失敗を確認し、結果保存を完了 |
| unknown | - | 監視役喪失・未完了記録・従来のstate v1。成功とは推測しない |

INSTANCE列は現boot・登録state・process開始token/commが起動時と一致する場合だけ、従来のQEMU instance ID `i-<pid>` を表示する。終了後、PID再利用、別runへのstate上書き、関連のない旧保存記録では `-`。保存IDから過去のPIDを停止対象として推測しない。

manifest v2のbundleでは、foreground実行と同じくABI minor 2以上のREADYと、全初期PIDの`ProcExit`を要求する。
minorが足りないguestはREADY前の失敗として扱い、`start`は記録IDをstdoutへ出さずに125で終わる。
READY前の失敗でも監視役が記録を作った後なら記録は残り、`start`は標準エラー出力の`minictr: record=<記録ID>`行でその記録を示す。
記録のCODEはforeground実行の終了codeと同じく、PID順で最初の非zero codeであり、全結果がzeroなら0になる。
`status`はexitedのv2記録について、PID別の結果を`minictr: process pid=N code=C`の行でPID順にstderrへ出す。
この診断文言はforeground実行と同じく安定した公開契約ではなく、stdoutの一行は変わらない。
保存logは全taskの共有stdout/stderrであり、`logs`はtask別に分けない。

通常queryはrunning/exitedなら0、failed/unknownや読取失敗なら125で終了する。`--wait` は最大 `--timeout-ms`（省略時2秒）だけ結果を待ち、exitedならguest code（0〜255）を返す。表現できないguest codeは表示値を保ち125を返す。待機期限切れ・SIGINT/SIGTERMはqueryだけを中断し125を返し、実行は継続する。IDや引数の構文不正は2。

`minictr logs` は記録IDの保存logを、guestのstdoutはhostのstdoutへ、stderrはhostのstderrへbyteのまま出して0で終わる。
二つのstreamの前後関係は保存しないため、stdoutを出し切ってからstderrを出す。
exitedとfailedの記録は保存長とlogの長さの一致を確かめてから出し、runningとunknownの記録はその時点までに保存したbyteを出す。
出力はguestの成否を表さないため、結果は `status` で確かめる。
記録の欠落・破損・symlink・他owner・公開permissionは読取失敗として標準出力へ何も出さずに125で終わり、`i-<pid>` やIDの構文不正は2で終わる。
logは利用者が `logs` を明示したときだけ表示し、`start` や `status` が端末へ転送することはない。

`minictr logs --tail N` は、二つのlogのそれぞれで保存分の末尾N行だけを出す。
行は改行で終わり、改行で終わらない最後の行も1行と数える。`--tail 0` は何も出さず、Nが行数以上なら `logs` と同じ内容になる。
二つのlogは別々に保存しているため、行はstreamごとに数え、stdoutとstderrを合わせた末尾N行にはならない。

`minictr logs --follow` は、監視役が記録へ書き込み得る間（runningの間）は約100 msごとに保存logを読み直し、増えた分をstdoutとstderrへ順に出し続ける。
監視役が書き込み得ないと確かめてから最後に一度読むため、結果の確定前に監視役が書いたbyteを取りこぼさず、記録が確定した後（監視役を失った場合はunknownになった後）に0で終わる。
終了直後の `status` は待たずに確定結果を返す。出したbyteの合計は同じ記録への `logs` と一致する。stdoutとstderrの前後関係は周回の単位でしか保たず、同じ周回で増えた分はstdoutを先に出す。
監視役がもう書き込まない記録（exited、failed、監視役を失ったunknown）には `logs` と同じ内容を出してすぐ0で終わる。
`--tail N` と併せると、追従を始める時点の保存分はstreamごとに末尾N行だけを出し、その後に増えた分は全て出す。`--tail 0 --follow` は、追従を始めた後に増えた分だけを出す。
SIGINT/SIGTERMは追従だけを中断して125で終わり、実行は継続する。実行を止めるのは `stop` である。
追従の途中で記録を読めなくなった場合（削除、破損、logが短くなった場合を含む）は、それまでに出したbyteを残して標準エラー出力へ理由を出し、125で終わる。

実行を止めるには `minictr stop` へ記録IDを渡す。保存結果とlogは削除しない。

```sh
minictr stop --store /path/to/store "$id"
```

記録IDの `stop` は、記録が起動時に保存したQEMUのstateと同じ登録が残っている場合だけ、そのinstanceを従来の `stop` と同じ照合（pid・開始token・comm）と手順（SIGTERM、`--timeout-ms` のgrace後のSIGKILL、payloadとstateの回収）で止める。
止めた後は監視役が結果を確定させるまで最大5秒待ってから、記録IDの一行を出して0で終わる。終了直後の `status` は待たずに確定結果を返し、監視役が生きていればfailed（125）、監視役を失っていればunknownである。
監視役を失った記録のQEMUも止め、QEMUが既に終わって残ったstateは回収だけして標準エラー出力へ `already gone` を出す。
現bootで登録が残っていない記録（確定済みの記録、二度目の `stop`、旧記録）と、PIDの再利用で別runの登録へ置き換わった記録には触れず、標準出力へ何も出さずに125で終わる。
記録の欠落・破損・symlink・他owner・公開permissionも125、IDの構文不正は2で終わる。期限内に結果が確定しない場合は、QEMUを止めた後でも125で終わる。
INSTANCE列を使った従来の `minictr stop i-<pid>` もそのまま使える。

保存記録は明示的に消すまで `results/` に残る。`minictr record list` は記録を一覧し、`minictr record remove` は一つの記録を削除し、`minictr record prune` は消せる記録をまとめて削除する。

```sh
minictr record list --store /path/to/store
minictr record remove --store /path/to/store "$id"
minictr record prune --store /path/to/store
minictr record prune --store /path/to/store --force
```

`record list` はheader行 `RECORD STATE CODE INSTANCE IMAGE AGE` に続けて、記録IDの文字列順（開始順ではない）に1記録1行のtab区切りを出して0で終わる。
STATE・CODE・INSTANCEは `status` と同じ判定で、読めない記録は `corrupt`、削除が途中で止まった記録は `removing` とし、残りの列を `-` にする。
IMAGEとAGEは記録がQEMUを登録したときに保存したstateから作るため、確定した記録や監視役を失った記録にも出る。
IMAGEは `start` に渡したtag、AGEはQEMUの登録からの経過時間を `ps` のAGE列と同じく `s`、`m`、`h`、`d` へ畳んだ値であり、QEMUを登録する前に終わった記録では両方を `-` にする。
一覧の途中で削除された記録は出さない。`results/` 自体を読めない場合は標準出力へ何も出さずに125で終わる。

`record remove` は削除した記録を `<記録ID> removed` と一行出して0で終わる。
消すのはexited・failedの記録と、監視役を失ったunknownの記録だけである。
runningの記録は消さず、監視役の生死を確かめられない記録もrunningと同じに扱う。
INSTANCE列に `i-<pid>` が出る記録は、消すと停止対象を辿れなくなるため消さず、先に `stop` で回収させる。
これらの拒否と、記録の欠落・破損・symlink・他owner・公開permissionは標準出力へ何も出さずに125、`i-<pid>` やIDの構文不正は2で終わる。
削除は記録directoryを `results/.removing-<記録ID>` へrenameしてIDから外してから中身を消す。
途中で止まった削除は `record list` に `removing` として出て、同じIDの `record remove` が残りを消して完了させる。

`record prune` は `record remove` が今消す記録、つまりexited・failed・監視役を失ったunknownの記録と、削除が途中で止まった記録をまとめて扱う。
既定と `--dry-run` は候補の記録IDを文字列順に1行ずつ出すだけで何も消さず、`--force` の指定時だけ候補を消して `<記録ID> removed` を1行ずつ出す。
runningの記録とINSTANCE列に `i-<pid>` が出る記録は候補にせず、何も出さない。
`--force` は候補表示を使い回さず、各記録を削除する時点で `record remove` と同じ検査をやり直す。
一覧の後に別の削除で消えた記録は飛ばす。壊れた記録と削除に失敗した記録は標準エラー出力へ理由を出して残りを続け、最後に125で終わる。
候補がなければ何も出さずに0で終わり、`results/` 自体を読めない場合は何も出さずに125で終わる。

従来の `minictr run --detach` とps/stopの振る舞いは変更しない。従来の `i-<pid>` に対するstatusはunknownであり、staleを終了code0へ変換しない。

監視役は通常のユーザーprocessで、サービス登録や追加権限を必要としない。起動前のsignalや期限切れは監視役のprocess groupへSIGTERMを送り、既存runtimeによる回収と監視役の終了を最大3秒待つ。SIGKILL・host再起動などで監視役が失われた場合、自動QEMU回収は保証しない。unknownになった記録は記録IDの `stop` で、またはunknownと記録されたINSTANCEか既存psを確認して `stop i-<pid>` で、残るQEMU・state・payloadを回収する。記録の破損・symlink・他owner・公開permissionは読取失敗として扱う。

内部の保存基盤は [run-recording.md](run-recording.md) を参照。`results/<id>/instance` は起動時の完全stateを保存するowner専用のQEMU関連sidecarで、既存snapshot形式は変更しない。共有logの合計上限は1 MiBで、`logs` も同じ上限で読む。保存記録は `record remove` か `record prune --force` で明示的に削除し、保持期間による自動削除はまだない。
