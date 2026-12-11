# テストハーネスと公開gate

書式、文書、Clippy、単体試験、ビルド、実QEMUでの検証は、共通のテストハーネスから実行する。
検証の入口は`cargo xtask setup`と`cargo xtask check-host`と`cargo xtask check`の三つだけである。
`xtask`はこの三つに加えて、配布物を組み立てる`dist`とparserをfuzzする`fuzz`を受け付ける。
`setup`、`check-host`、`check`に引数を付けると型付きerrorになる。

## setupは診断だけを行う

`cargo xtask setup`は開発環境を変更せず、必要なtoolの有無とversionだけを診断する。
Rustは1.98.0 stableの完全一致を要求し、`riscv64gc-unknown-none-elf` targetの導入を確認する。
QEMUは8.2.0以上を要求し、Gitはversionの読み取りを確認する。
不足があれば、導入手順つきの診断を出して失敗する。

## checkは20段階を順に実行する

`cargo xtask check`は20段階の検査を番号順に実行し、最初の失敗で停止する。
`cargo xtask check-host`は実QEMUの最終段階を除く19段階を同じ順序で実行する。
依存関係を解決するすべてのCargo phaseは`--locked`で実行する。
各段階は`[n/20]`または`[n/19]`の開始行と経過秒つきの成否行を出し、最後に全体の要約を出す。

| 段階 | 検査 |
| --- | --- |
| 1 | `cargo fmt --all -- --check`による書式検査 |
| 2 | Markdown内のローカルリンクの検査 |
| 3 | 必須文書、禁止内容、ワークフロー、コミットのメールアドレスの検査 |
| 4〜9 | bundle、protocol、runtime、oci、minictr、xtaskの順にClippyを実行 |
| 10〜15 | 同じcrate順に単体テストを実行 |
| 16 | 固定seedによるbounded fuzz smoke (bundle 500、uart 2000、oci 2000入力) |
| 17 | 同梱ゲスト例 (guest-hello) のrelease build |
| 18 | stdin echoのゲスト例 (guest-echo) のrelease build |
| 19 | `cargo build --workspace --locked`によるビルド |
| 20 | 実QEMUによるエンドツーエンド検証 |

Clippyには`--all-targets --locked -- -D warnings`、単体テストには`--locked`を指定する。

安い検査を先に置き、失敗箇所を一つに絞るのが順序の意図である。
`--locked`は、lockfileと食い違う依存解決での検証成功を許さない。

## テストを定期的に棚卸しする

テストは件数ではなく、検出できる退行によって保守する。
マイルストーンの完了時と、既存テストを包含する単体テスト、結合テスト、E2Eを追加したときに棚卸しする。

次の条件に該当し、固有の退行を検出しないテストは削除候補になる。

- 同じ入力、分岐、公開契約を別のテストと重複して確認している。
- 利用者が観測できる振る舞いではなく、変更可能な内部構造だけを固定している。
- 実装を意図的に変更したときだけ失敗し、誤った振る舞いでは失敗しない。
- 上位のテストに完全に包含され、失敗箇所の切り分けや高速な局所検証にも役立たない。

テスト時間や件数だけを理由に削除しない。
境界値、失敗経路、cleanup、セキュリティー、再現性を個別に担うテストは、E2Eと一部が重なっていても残す。
上位のテストが失敗原因を特定できない場合は、同じ契約を短時間で切り分ける単体テストにも役割がある。

削除前に、そのテストが検出していた退行を一文で特定する。
残るテストが同じ退行を検出することを確認し、focused testと`cargo xtask check-host`を実行する。
QEMU、process回収、guest protocolに関わる変更では`cargo xtask check`も実行する。
段階数や公開手順が変わった場合は、この章、README、CIを同じ変更で更新する。

## 公開条件の検査

第3段階では、必須文書とREADMEのライセンス表記、セキュリティー境界を保証しない旨の記載を確認する。
Git管理下のテキストには、特定のローカルパス、メールドメイン、秘密鍵やトークンの既知パターンがないかを調べる。
すべての秘密情報を検出できる検査ではないため、差分の目視確認も必要である。

ワークフローでは、外部のGitHub ActionsがコミットSHAに固定されていることなどを確認する。
Dependabot設定も検査対象になる。
Git履歴の作者とcommitterのメールアドレスは公開プロフィール上のidentityになり得るため、このgateでは制限しない。
詳細は[公開条件の実装](../../xtask/src/publication.rs)で確認できる。

内容検査は`git ls-files`に列挙されるファイルが対象であり、未追跡の新規ファイルを含まない。
追加する文書は内容を確認してから`git add`し、その後に検査する。
検査は作業ツリーの内容を読むため、ステージ後に編集した場合はコミット対象との差も確認する。

## CIは同じgateを実行する

Ubuntu 24.04のCIは、`cargo xtask setup`に続けて`cargo xtask check`を実行する。
`check`の後、Ubuntu CIは配布archiveのsmokeを実行する。`cargo xtask dist`でarchiveを組み立て、checksumの検査と展開を経て、展開した`minictr`で同梱ゲストを起動して`hello from guest`と終了code 42を確認する。
`check`の後、Ubuntu CIはOCI相互運用の検証を実行する。fixtureのchecksum検査、ORASとSkopeoの導入、fixtureのimport、再exportの一致、実行可能guestの外部tool複写とimportと実行を確認する。
Apple SiliconのmacOS CIはQEMUを導入せず、`cargo xtask check-host`を実行する。
同じ検査を共有するが、OS、QEMUのバージョン、権限、ネットワークなどの差によって結果は変わり得る。
ローカルでの成功に加え、対象コミットのCI結果も確認する。
Pull Requestの統合条件は[コントリビュート](../../CONTRIBUTING.md)を参照する。

## E2Eは最終段階である

第20段階は、pin留めしたminiOS revisionからguest kernelをbuildし、同梱ゲストを公開CLIの`image build`、`image inspect`、`run`へ一続きで通して、標準出力、標準エラー出力、終了code 42を確認する。
resources経路では`--memory 256 --cpus 2`の非既定値でも同じ出力と終了codeになり、QEMUと一時領域の残留がないことを確認する。
timeout経路、malformed-frame経路、出力上限経路では、非0終了に加えてQEMUと一時領域の残留がないことを確認する。
timeout経路とmalformed-frame経路では失敗時にguest出力を転送しない。
出力上限経路では拒否までに1 MiB以内の出力が逐次転送されるため、125終了と診断の一致に加えて転送量が1 MiB以内であることを確認する。
割り込み経路では、回転中のguestへprocess group宛のSIGINTを送り、`minictr`が125で終わりQEMUと一時領域の残留がないことを確認する。
SIGTERM経路では`minictr`のPIDだけへsignalを送り、125終了と同じ非残留を確認する。
crash経路では`minictr`をSIGKILLしてcleanupを回避させ、孤児QEMUを殺したあと`ps`がそのinstanceをstaleと表示することを確認する。
detached経路では`run --detach`が`i-<pid>`だけを出力し、`stop`がQEMUとpayloadとstate fileを回収することを確認する。
detached exit経路では、すぐ終了するguestを`run --detach`し、QEMUが停止した後の`ps`が`stale`を出し、`stop`がidをechoしてstate fileを回収することを確認する。
stdin echo経路では、pipeしたbinary入力がguest-echoからそのまま戻り、EOF後に終了code 42になることを確認する。
cli surface passでは、QEMUを要しない公開commandを一時storeへ一回ずつ実行する。`--version`と`help`の出力、`image list`の列、`image export`から`image import`への往復、`image remove`後の一覧と`image prune`の候補表示と実削除を確認する。`image pull-oci`だけは実registryを要するため対象外であり、unit testが担保する。
プロセス残存検査には`ps`が必要であり、実行制限のあるサンドボックスでは権限エラーになることがある。
通常は`target/e2e/minios`へ固定リビジョンを取得するため、初回はネットワーク接続も必要になる。
既存の取得済みソースを使う場合は、`MINICTR_E2E_MINIOS_DIR`に固定リビジョンと一致する、未変更のチェックアウトを指定する。
失敗の分類は[第10章](10-failure-diagnostics.md)を参照する。

## 新しいMiniOS revisionとの互換性検査

リリース用kernelのpinは維持したまま、開発者が選んだcommitを同じ実QEMU E2Eで検証できる。

```sh
revision=$(git -C ../minios rev-parse HEAD)
cargo xtask compat --minios-rev "$revision"
```

`--minios-rev`は小文字の16進数40桁の完全なcommit SHAを必須とし、branch名や短縮SHAは受け付けない。
まず`check-host`の19段階を実行し、成功後に選択したrevisionのkernelをbuildする。
ソースcacheは`target/compat/<revision>/minios`で、通常の`target/e2e/minios`と共有しない。
transcriptには対象revision、期待するABI tag、QEMU versionと各経路の結果が残る。
helloとechoのバンドル登録、READYを経由する起動、stdinとEOF、stdoutとstderr、exit 42、timeout、processと一時領域の回収を含め、通常のE2E全体を再利用する。
raw supervisor kernelによるmalformed-frame検査は選択したMiniOSを経由しない。

`MINICTR_E2E_MINIOS_DIR`を併用する場合も、checkoutのHEADが選択したSHAに一致し、変更がないことを検証する。
このcheckoutへfetch、checkout、in-place buildは行わず、build成果物を`target/compat/<revision>/override-target`へ隔離する。
通常の`check`では引き続き固定revisionとの一致を求める。
成功はそのcommitと現行MiniContainerの互換性を示すもので、リリースpinやABI依存を更新する操作ではない。

Linux containerのPID 1には孤児processを回収するinitを用意する。
回収されないゾンビが残る環境ではprocess生存検査が失敗し、互換性成功とは判定できない。

## E2E末尾のstress節

単発経路のあと、一つの共有storeに対して反復と中断のscenarioをbounded回だけ実行する。
`hello`と`spin`の二つのtagを同じstoreへ登録し、全scenarioが同じ`run/` state directoryを使う。
短命guestのdetached exitだけはiterationごとに独立storeを使い、既存の終了・回収検査を再利用する。
反復数は次のとおりであり、全体で数十秒に収まる。

- foreground: 5回。`run hello`が終了code 42を返す。
- timeout: 5回。`run spin`が800 msの期限で125を返す。
- SIGINTとSIGTERM: 各3回。回転中のrunへsignalを送り、125とsignal名の診断を確認する。
- detach: 3回。`run --detach`のidを`stop`で回収する。
- detached exit: 5回。短命の`hello`を`run --detach`で起動し、READYによる起動成功、stale instanceと`stop`による回収を確認する。
- crash: 2回。`minictr`をSIGKILLし、孤児QEMUを殺したあと`stop`がstale instanceを回収する。

各iterationのあとでQEMU processと`minicontainer-run-*` payload directoryの残留を検査する。
失敗は`stress <scenario> iteration <n> failed: <原因>`の形で、scenario名・iteration番号・残留対象つきで報告する。
節の終わりに、共有storeの`run/`にinstance state fileが残っていないこと、`ps`がinstance行を出さないこと、QEMUとpayloadの差分が開始時snapshotからゼロであることを確認する。

## 明示リビジョンでの複数task検査

`cargo xtask compat --minios-rev 307613cc0a07368930ce85b871b73c071182f3ba --multi`は、
通常のhost検査とv1 E2Eに加え、公開CLIの`image build-multi`で作った正常2 taskの実行、
`image export`とbuilderのbytes一致、illegal instructionとstore faultでPID 0がcode 70になった後も
PID 1が出力を継続してcode 7で終了することを公開CLI経由で検査する。
これらの複数task検査は、既定の1 vCPUと`--cpus 2`の両方で実行する。
QEMUと一時fileの回収も検査する。Ubuntu CIはこの明示SHAを検証用に固定する。
リリースkernelの固定SHAは変更しない。詳細は[複数task実行](../reference/multi-task.md)を参照する。
