# 複数taskの実行

CLIと候補kernelのビルドから正常2task・fault分離まで実行する手順は
[複数taskのサンプル](../../examples/multi-task/README.md)を参照する。

manifest v2のbundleを`minictr image import`で登録し、通常の`minictr run`で実行できる。
内部builder `minicontainer_bundle::build_multi`は1〜4 imageを入力順で連結し、
ELF領域先頭からの相対offsetを生成する。import時にもELF範囲、重なり、manifestとbundle上限を検証する。
既存のv1 builder、wire ABI 1.2、ABI crate 0.2.0、リリースkernel固定は維持する。

初期imageのPIDは0からimage数未満であり、全PIDの`ProcExit`を必須とする。
実行中にspawnされたPIDの結果も回収し、重複PID、初期PIDの欠落、v1 `Exit`の混入はhost errorになる。
結果はPID順に保持し、CLIの終了codeはPID順で最初の非zero codeを選ぶ。全結果がzeroなら0になる。
`ProcExit`は実行全体の完了ではなく、hostはQEMU終了までUARTを読み続ける。
末尾の`GuestError`やQEMU失敗、後片付け失敗は結果を成功扱いせず、CLIはhost error 125を返す。
ゲスト終了code自体は既存のCLI範囲検査に従う。

各結果は到着時にstderrへ`minictr: process pid=N code=C`と表示する。
この診断文言は安定した公開契約ではない。stdout/stderrは共有streamであり、wireにPIDがないためtask別出力には分離しない。
出力上限1 MiBにはPID結果のwire payload 8 bytesずつも含め、結果数による無制限な蓄積を防ぐ。
stdin/EOFとdeadline、signal、process・一時fileの回収は既存foreground経路を使う。

`image build-multi TAG --image NAME ELF ...`で複数imageを構築できる。
引数の所属と入力規則は[CLI手順](../guide/09-minictr-run.md#複数imageのbundleを構築する)を参照する。
`image inspect`の先頭5行のname/argsとOCI configは先頭imageの情報を使い、bundle layer自体は全imageのbytesを保持する。
`image inspect`はv2のbundleに限り、5行の後へ`images: N`と、初期PID順の`image PID: NAME args=K elf-bytes=B`を足す。
OCI configから複数taskの構造を復元する契約は設けない。

## detached実行と監視起動

`minictr run --detach`と`minictr start`もmanifest v2のbundleを受け付ける。
どちらもforeground実行と同じく、ABI minor 2以上の`Ready`を起動完了の条件とする。
minorが足りないguestは起動失敗として125で終わり、stdoutへinstance IDも記録IDも出さない。

detached実行は`Ready`を確かめた時点で`i-<pid>`を返し、以後のUARTを読まないため、PID別の結果を集約しない。
全taskが終わるとkernelがQEMUを止め、`ps`の行はstaleになり、`stop`で回収する。

`start`の監視役はforeground実行と同じくUARTを最後まで読み、全初期PIDの`ProcExit`を必須とする。
記録のCODEはPID順で最初の非zero codeであり、`status --wait`はこの値を返す。
`status`はPID別の結果も、foreground実行と同じ診断行でstderrへPID順に出す。
保存logは全taskの共有stdout/stderrであり、`logs`はtask別に分けない。

通常の`cargo xtask check`は、リリースkernelで2つのhello taskを持つbundleを`start`し、`status --wait`の42とPID別の結果、2 task分の保存logを確かめる。
同じbundleを`run --detach`で起動し、stale行を`stop`で回収できることも確かめる。

## 選択したMiniOSでの検証

```sh
cargo xtask compat --minios-rev 307613cc0a07368930ce85b871b73c071182f3ba --multi
```

SHAは小文字40桁で明示する。`--multi`はtask-local fault処理を含むMiniOS revision
`805e6cc1c44da516d6a8b66028aa328893341a21`以降を要求する。
検証対象checkoutはcleanかつ指定HEADでなければならず、候補用cacheとCargo target dirはリリース経路から分離する。
通常のv1 E2E（READY、stdin/EOF、stdout/stderr、exit 42、timeout、cleanup）を先に実行し、
公開build-multi/exportのbytes一致と正常2 taskのPID別code 7を確認し、
その後illegal instructionとstore faultのcode 70、survivorの出力とcode 7、最終code 70、cleanupを確認する。
正常2 taskと二つのfault分離は、既定の1 vCPUと`--cpus 2`の両方で実行し、
どのhartがどのtaskを実行しても同じPID別結果とtaskごとの出力順を要求する。
上記の検証SHAのkernelはboot hartだけでprocessを実行するため、`--cpus 2`の回でも追加のhartはOpenSBIに留まる。
Ubuntu CIは上記の検証SHAを明示して継続検査する。候補の更新はリリースkernel更新とは独立である。
物理FPGA、macOS実機でのQEMU動作、task別I/Oはこの検査の対象外である。
