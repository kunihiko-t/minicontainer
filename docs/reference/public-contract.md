# 公開契約の監査表

この文書は、MiniContainerの公開契約ごとに保証内容とその検証根拠を対応付けた監査表である。
[#30](https://github.com/kunihiko-t/minicontainer/issues/30)の監査としてv1.0.0で固定したものであり、各契約の技術詳細は対応する文書が正である。
破壊的変更の分類と移行手順は[互換性と移行の方針](compatibility.md)を、安全境界は[脅威モデル](threat-model.md)を参照する。

## 監査の規則

- 「検証根拠」は、その保証を実際に検査するtest、fixture、またはgateを指す。unit testと実QEMU E2Eを区別して記す。
- 検証根拠を持たない保証は書かない。保証できないものは[非保証の一覧](#明示的な非保証)へ記す。
- 契約を変えるPRは、この表と検証根拠を同じPRで更新する。

## CLI command

公開commandは`minictr` binaryだけである。
command名と引数構文は`minictr help`のusage行が正であり、tracked Markdown中のcommand記述は`cli.rs`のtestが`help()`と双方向に照合する。

| command | 保証 | 検証根拠 |
| --- | --- | --- |
| `run` | guestの標準出力をstdoutへ透過し、guestの終了codeをそのまま返す。`--detach`ではinstance id `i-<pid>`を1行で返す | 実QEMU E2E (happy/timeout/sigint/sigterm/crash/detached/detached exit/stdin/stress)、unit test |
| `ps` | state fileのあるinstanceを`INSTANCE`、`PID`、`IMAGE`、`STATE`、`AGE`の5列で出す。liveとstaleとcorruptを区別する | 実QEMU E2E (detached、detached exit、stale行、crash回復、stress終了時の空確認)、unit test |
| `stop` | pid identityを照合してからQEMUを終了させ、payload directoryとstate fileを回収してinstance idを出す。staleとcorruptを区別する。`start`の記録IDでは、その記録が保存した登録だけを止め、監視役が結果を確定させてから記録IDを出す | 実QEMU E2E (detached回収、detached exit回収、crash回収、stress、監視起動の記録IDでの停止)、unit test |
| `doctor` | QEMU version、kernel file、store rootを診断し、`ok`または`fail`と`summary`を出す | CI smoke (ubuntu、macOS)、unit test |
| `image build` | ELFと`--arg`からcanonical bundleをbuildし、digest行`sha256:<hex>`を出す | 実QEMU E2E、CI OCI interop step、unit test |
| `image import` | bundle fileを検証してstoreへ登録する | CI互換性fixture step (ABI v1.0受理)、unit test |
| `image export` | storeのbundleをbyte一致でfileへ出す | 実QEMU E2Eのcli surface pass、unit test |
| `image list` | 登録済みimageを列挙する | 実QEMU E2Eのcli surface pass、unit test |
| `image build-multi` | 入力順にmanifest v2のbundleを構築して登録する | CLI unit test、候補kernelの実QEMU E2E |
| `image inspect` | imageのdigestとmanifest情報を出す | 実QEMU E2E、CI OCI step、unit test |
| `image tag` | tagか`sha256:`付きdigestで解決した検証済みimageへ別のtagを付け、`TARGET sha256:<hex>`を出す。解決できなければstoreを変えない | 実QEMU E2Eのcli surface pass、unit test |
| `image remove` | imageをstoreから消す | 実QEMU E2Eのcli surface pass、unit test |
| `image prune` | 参照されないimageを消す。`--dry-run`と`--force`を持つ | 実QEMU E2Eのcli surface pass、unit test |
| `image export-oci` | storeのbundleをOCI layoutへbyte一致で出す | CI OCI interop step (oras/skopeo往復、byte一致の`cmp`)、unit test |
| `image import-oci` | OCI layoutのbundleを検証してbyte一致でstoreへ登録する | CI OCI interop step、fuzz smokeとcorpus replay、unit test |
| `image pull-oci` | 匿名のdigest pin pullでregistryからbundleを取る | unit test。registry依存のため実実行のsmoke対象外 |
| `help` | 全commandのusage行を出す | 実QEMU E2Eのcli surface pass、unit test |
| `--version` | `minictr <version>`を出す | release archive smoke (ubuntu)、unit test |

## 終了code

| code | 意味 | 検証根拠 |
| --- | --- | --- |
| 0から255 | guestの終了codeの透過 | 実QEMU E2E (42の確認)、unit test |
| 2 | 使い方の誤り (未知command、引数不足、不正値) | unit test |
| 125 | host側の失敗。store解決失敗、runtime失敗、timeout、中断を含む | 実QEMU E2E (timeout、signal、crash、stress)、unit test |
| 1 | `doctor`の診断失敗のみ | CI smoke、unit test |

## stdout契約行

scriptが依存してよいstdout行は、`sha256:<hex>`のdigest行、detached runの`i-<pid>`行、`ps`の列構成である。
`ps`の列は末尾への追加だけを互換とする。
標準エラー出力の診断文言は契約に含めない。
検証根拠は実QEMU E2Eとunit testの出力assertionである。

## MiniBundle format

canonical header layout、digest計算領域、manifest `version`行を固定する。
hostは`abi_major`一致かつ`abi_minor`以下のbundleを受理し、それより新しいminorは`UnsupportedMinor`で拒否する。
importとimport-ociは検証済みのlayer bytesをそのまま格納し、storeとの往復でbundle bytesを変えない。

| 検証根拠 | 保証 |
| --- | --- |
| bundle crateのgolden test | header layoutとdigest領域のbyte列 |
| `tests/fixtures/compat/minibundle-abi-v1.0.mcb` | ABI v1.0 bundleの現行hostでの受理とdigest pin |
| `tests/fixtures/oci-interop/` | 外部tool layoutとのbyte一致の往復 |
| fuzz smokeとcorpus replay | 任意byte列への型付きerror、panicなし |

## Guest ABI

hostとguestは`abi_major`の一致を必須とし、hostは`guest minor ≤ host minor`を受理する。
stdin転送はminor 1以上のguestでだけ有効であり、ABI v1.0のguestへstdin入力を要求したrunは起動前に型付きerrorで失敗する。
manifest v2はforeground実行、`run --detach`、`start`で受理し、ABI minor 2以上の`Ready`を必須とする。
UARTを最後まで読むforeground実行と`start`では、全初期PIDの`ProcExit`も必須とする。
終了codeの集約と制約は[複数task実行](multi-task.md)を参照する。

| 検証根拠 | 保証 |
| --- | --- |
| protocol crateのgolden test | frame encodingのbyte列 |
| 実QEMU E2E (stdin echo、malformed frame) | handshake、stdin frame、異常frameの拒否 |
| fuzz smokeとcorpus replay | 任意byte列のdecoderへの耐性 |

## instance state schema

state file先頭の`minicontainer-state-vN`行でversionを識別し、version不一致はcorruptとして扱う。
同一version内の拡張は行わず、version間の移行は提供しない。
corrupt fileは`ps`が表示し、`stop`は触れずに125で失敗する。

| 検証根拠 | 保証 |
| --- | --- |
| unit test | schemaの書き込み、読み出し、corrupt識別 |
| 実QEMU E2E (crash、stress) | stale回収とstate fileの累積漏れなし |

## QEMU lifecycleとcleanup

QEMUは固定引数のprocess groupで起動し、SIGINTとSIGTERMを転送する。
中断されたrunは2秒のgraceののちSIGKILLで回収し、終了code 125で終わる。
通常の成功・失敗・中断ではQEMU processとpayload directoryを回収する。hostや監視役のSIGKILL後は自動回収を保証せず、既存ps/stopによる回収を検証する。

| 検証根拠 | 保証 |
| --- | --- |
| 実QEMU E2Eのstress節 (短命guest detachedを含む26 iteration) | 反復、timeout、SIGINT、SIGTERM、detached stop、crash後の残滓なし |
| 各caseのbaseline差分 | QEMU pidとpayload directoryの増減ゼロ |

## 対応hostとtool

- 対象guestはRISC-V 64のstatic ELFのみである。
- 必要toolはRust 1.98.0、`riscv64gc-unknown-none-elf` target、QEMU 8.2.0以上、Gitである。
- 継続検証の対象hostはUbuntu 24.04とApple Silicon搭載macOSであり、前者は`cargo xtask check`全20段階、後者は`check-host`の19段階をCIで通す。
- 実QEMU E2Eが動作するのは`qemu-system-riscv64`が利用できるhostだけである。macOS CIは実機検証を持たず、E2EはUbuntu CIと開発者のlocalで担保する。
- その他のLinuxやWindows hostは検証対象外であり、動作は保証しない。

## 公開fileの検査

`cargo xtask check`のpublication policyは、gitのtracked file全体を走査し、local pathとlocal URL、個人mail、秘密鍵、GitHub token、AWS access keyを拒否する。
必須の公開fileの存在、workflowのpinと権限、依存関係の更新方針、version整合を検査する。
検証根拠はpublication policy自体とそのunit testであり、毎回のgateで実行される。

## 明示的な非保証

互換性文書の[v1.0.0が保証しない範囲](compatibility.md#v100が保証しない範囲)に加えて、次を保証しない。

- `image pull-oci`の実registryに対するsmoke。匿名digest pin pullのunit testだけを根拠とし、外部serviceの可用性はgateに含めない。
- 検証対象外hostでの動作。上記の対応hostだけをCIで確認する。
- guest ABI minorが足りないときの個別機能。利用可否はhandshakeでnegotiateされ、不足は型付きerrorになる。
- `cargo xtask`のcommand面。開発と配布のための内部toolであり、利用者向けの公開契約に含めない。

## 文書中のcommandのsmoke test

READMEとguideに記した`minictr` commandは、次の2経路で実行可能性を担保する。

- `cli.rs`の`documented_commands_match_the_public_help_surface`が、tracked Markdownの全command記述を`help()`のusage行と双方向に照合する。記述のないcommand、綴りの違うcommandを機械的に検出する。
- 実QEMU E2Eのcli surface passが、QEMUを必要としない公開command (`version`、`help`、`image list`、`image export`、`image import`、`image tag`、`image remove`、`image prune`) を実storeへ1回ずつ実行する。`pull-oci`はregistry依存のため対象外である。

## 監視起動と保存結果（v1.2.0追加）

`minictr start` はmanifest v1とv2を受理し、READY後に記録IDを返す。起動0をguest成功とは扱わない。`minictr status [--wait]` はrunning/exited/failed/unknownを区別し、waitは回収後のguest codeを返す。監視役喪失と旧stateはunknown。owner専用logとstateを維持し、PID再利用では停止用リンクを表示しない。詳細と検証根拠は [監視起動の契約](supervised-v1.md)、unit test（`registered_state_is_private_and_observable_independent_of_umask`、`status_answers_at_once_and_waits_only_with_wait`、`status_codes_follow_the_documented_table`、`handshake_writes_the_lines_start_accepts`、`control_takes_record_instance_and_ready_once_in_order`、`cancel_monitor_terminates_the_whole_group_and_reaps_the_monitor`、`monitor_args_round_trip_through_the_command_line`、`feed_bundle_gives_up_on_a_full_pipe_at_the_deadline`）と通常実QEMU E2Eにある。旧run/detach/ps/stop、bundle/wire ABI、kernel固定は維持する。task別I/O、監視役喪失時の自動回収は保証しない。

## 保存logの表示

`minictr logs` は `start` の記録IDだけを受理し、保存したguestのstdoutとstderrをそれぞれhostのstdoutとstderrへbyteのまま出して0で終わる。
exitedとfailedの記録は保存長との一致を確かめてから出し、runningとunknownはその時点までの保存分を出す。
読取失敗は標準出力へ何も出さずに125、`i-<pid>` やIDの構文不正は2で終わる。二つのstreamの前後関係は保証しない。
`--tail N` はstdoutとstderrのそれぞれで、保存分の末尾N行だけを出す（改行で終わらない最後の行も1行と数え、`0` なら何も出さない）。
`--follow` は監視役が書き込み得る間は増えた分を出し続け、記録が確定（または監視役を失ってunknownに）した後に0で終わる。出したbyteの合計は `logs` と一致する。`--tail N` と併せると、追従を始める時点の保存分は末尾N行だけを出し、その後に増えた分は全て出す。SIGINT/SIGTERMは追従だけを中断して125で終わり、実行は継続する。追従の途中の読取失敗は、出したbyteを残して125で終わる。
検証根拠は unit test（`logs_split_saved_output_back_onto_stdout_and_stderr`、`tail_keeps_the_last_lines_of_a_log`、`logs_tail_prints_the_last_lines_of_each_stream`、`logs_follow_with_tail_starts_from_the_last_saved_lines`、`logs_fail_without_output_when_the_record_cannot_be_read`、`logs_rejects_other_ids_and_options_before_touching_the_store`、`logs_takes_one_record_id_and_an_optional_store`、`logs_follow_prints_new_output_until_the_supervisor_stops_writing`、`logs_follow_stops_on_a_signal_and_leaves_the_run_alone`、`logs_are_read_from_an_offset_and_never_shrink`）と、通常実QEMU E2E（正常終了とecho終了後の出力一致、実行中の記録の0、instance idの拒否、起動直後からの `--follow` の出力一致と、期限で終わる実行を追従した後の待たない `status` の確定結果、2 taskのv2記録への `--tail 1` がstreamごとに末尾1行を出すこと）である。詳細は [監視起動の契約](supervised-v1.md) にある。

## 監視記録の停止

`minictr stop` は `start` の記録IDも受理する。記録が起動時に保存したQEMUのstateと同じ登録が残っている場合だけ、そのinstanceを `stop i-<pid>` と同じ照合と手順で止めて回収し、監視役が結果を確定させてから記録IDを1行出して0で終わる。終了直後の `status` は待たずに確定結果（監視役が生きていればfailed、失っていればunknown）を返す。保存結果とlogは消さない。
登録が残っていない記録（確定済み、二度目の `stop`、旧記録）とPID再利用で別runの登録へ置き換わった記録には触れず、読取失敗とともに標準出力へ何も出さずに125、IDの構文不正は2で終わる。
検証根拠は unit test（`stop_by_record_collects_its_qemu_and_returns_after_the_supervisor_settles`、`stop_registered_touches_only_the_expected_registration`、`a_registration_left_by_a_dead_qemu_is_registered_but_not_active`、`reused_pid_or_replaced_state_has_no_active_link`、`parses_stop_with_defaults_and_options`、`rejects_invalid_stop_arguments`）と、通常実QEMU E2E（実行中の記録を記録IDで止めた出力、直後の待たない `status` のfailed、二度目の `stop` の125）である。詳細は [監視起動の契約](supervised-v1.md) にある。

## 保存記録の一覧と削除

`minictr record list` は監視記録をheader行 `RECORD STATE CODE INSTANCE IMAGE AGE` に続けて記録IDの文字列順に出し、0で終わる。STATE・CODE・INSTANCEの判定は `status` と同じで、読めない記録は `corrupt`、削除が途中で止まった記録は `removing` と出す。IMAGE（`start` に渡したtag）とAGE（QEMUの登録からの経過時間）は記録がQEMUを登録したときに保存したstateから出すため確定後も残り、登録の無い記録では `-` になる。
`minictr record remove` はexited・failed・監視役を失ったunknownの記録だけを削除し、`<記録ID> removed` を出して0で終わる。
runningの記録（監視役の生死を確かめられない場合を含む）と、INSTANCE列に停止用リンクが出る記録は消さずに125で終わる。読取失敗も125、`i-<pid>` やIDの構文不正は2で終わる。
削除はrenameで記録をIDから外してから中身を消すため、途中で止まった削除は `removing` として見え、同じIDの `record remove` で完了する。保持期間による自動削除は保証しない。
`minictr record prune` は `record remove` が消す記録（途中で止まった削除を含む）を候補とし、既定と `--dry-run` は候補の記録IDを1行ずつ出すだけ、`--force` は削除する時点で同じ検査をやり直して候補を消し、`<記録ID> removed` を出す。runningの記録と停止用リンクのある記録は候補にしない。壊れた記録と削除失敗は標準エラー出力へ出して残りを続け、125で終わる。
検証根拠は unit test（`running_records_and_live_instance_links_are_kept`、`records_without_a_live_supervisor_are_removed`、`finished_records_are_removed_and_an_interrupted_removal_finishes_on_retry`、`corrupt_records_bad_ids_and_symlinks_are_not_removed`、`a_finished_record_keeps_its_linked_state`、`record_list_shows_status_columns_and_marks_unreadable_records`、`record_remove_keeps_running_records_and_removes_settled_ones`、`record_remove_takes_one_canonical_record_id`、`record_prune_lists_then_removes_what_record_remove_would`、`record_prune_takes_the_image_prune_flags`）と、通常実QEMU E2E（実行中と停止用リンクのある記録の拒否とprune候補からの除外、各終了経路の一覧（IMAGE列とAGE列を含む）とprune候補、`record remove` と `record prune --force` による削除、削除後の `status` の125と空の `results/`）である。詳細は [監視起動の契約](supervised-v1.md) にある。
