# T-921 #267–269｜復元の所有確認、停止の終了証明、通常16枠

**復元の試験には順序依存があった。停止は、受付済みでも終了を証明できなければ409になることを確認した。** [#265で別々に失敗した2回](timeout-265.md)のうち、停止は当時の内部原因が分からない。いずれも製品の期限・終了条件を変更せず、試験の観測を直した。以下12月17日UTC、時間は秒。

## Runtime第12：復元（RUST-X2/X3）

10:02の `3bc72b33e` は `postcommit_activation_timeout_autonomously_publishes_same_controller_and_paired_streams` の `worker_backend_restore_publication_tests.rs:179`。意図は、確定した操作の未公開候補を同じ生きたタスクが持ち、まだ終端receiptがなく、同じController・対のストリームで自律公開されること。瞬間的にロックが空いている契約はない。`eb44e2c0d` のStop後の置換・永続receipt待ちや[#249](order-249.md)の書込故障とは別。

- `375111790` の試験に既存の `prepared_gate` と診断を一時追加。最初の250msの待機を準備中に終わらせ、`ReconciliationRequired` と未確定を確認して準備だけを解放。継続処理が確定・起動し、効果のゲートは閉じたまま。`restore-continuation` が依頼したアダプタの `PendingRuntimeRestore::wait` が、同一操作の `task=Some`・`activation_started=true` でロックを取得。この処理はJoinHandleの完了か時間切れまで保持する。旧試験はここで同じ `TryLockError`、exit 101。10:02の記録には保持者がなく、同じ順序だったとまでは言えない。
- `activate_restored_worker` はタスクの生成・ハンドル登録・待機を同じWorkerの操作ロック内で行う。試験側がその境界を通過してから、閉じたゲート下で従来の `try_lock` と中身、実行中、唯一の実行、未公開、永続状態を全て確認する。起動タスクの合流を試験が肩代わりしない。同じ強制順で1件成功。通常版は準備ゲート追加・診断を除き、元の直接起動の順序も残した。

## Server第256：停止（F33、RUST-X2/X3）

09:48の同版は `ordinary_two_subjects_builtin_coders_edit_validate_save_evaluate_and_track`、`subject_ticket_normal_connected_tests.rs:886`。alphaの第1世代、評価を返す前の保留、Running、GET前後の系列一致まで到達。`ordinary-stop` の外側 `unknown`、内側409 `execution_rejected`。古い観測の拒否でも、終了確定後の後処理失敗という表示でもない。`commit_stopped_worker` はWorker・操作・実行に合う終了証明がないと観測を無効化し得る。`running/unavailable` から取消の成否は読めない。[旧409・D1](stop241.md)、`fc52f7f6a` の評価完了とIdleの区別、[#243](stop243.md)の通知遅延による受付観測喪失とは区別する。

- 診断版の実接続1件では、要求開始後約0.00019で受付を確認、0.370で報告・join確認後。Remote変換前にStop操作とWorker、実行IDが一致するController証明、Shutdown番号1、Feature失敗なし。全件ではなくこの1件の本体37.60。
- 負例では同じ実接続、実Shutdown、実取消のまま、試験のモデルFutureの破棄だけを応答が返るまでチャネルで保留（非常時は既存60秒上限）。ControllerはCancellingへ移り、受付を返して取消を送る。送信側での受付観測は破棄開始より後にもなり得る。実測は破棄開始→受付観測（約0.00014）→報告待ちとjoinを経て `controller task did not stop before timeout`。同一Worker・Stop操作の変換前結果はErrored、終了証明なし。第1世代のまま409/unknown、保留解放、元のaccepted期待が失敗（39.25、exit 101）。ACKだけでは止まったことにならない。これは負例であり、元のモデルにはこの破棄待ちはない。
- 採用版ではGETと開始時・停止応答の対象世代を比較。保留した評価がPOST前には残り応答受信時には破棄済みで、実Runtimeから同じWorkerのController終了証明・Shutdown番号・Feature失敗なしを確認。元のaccepted、outcome、復元・正本の再読・重複なし・権限も維持。失敗時は破棄と証明有無を併記。公開応答や永続形式を変えない。**09:48の直接原因・製品修理は未確定**。次に自然発生時の同一操作で受付・報告・未joinタスク・Feature失敗のどこまで通ったかを変換前で採る必要がある。今回の負例を根拠に終了待ちを省略・延長できない。

## 固定版と時間（#18・#260、RUNNER-X1–3、BUILD-X1）

`70f8338fb`（tree `1a4c17251`）、Linux x86_64、24論理CPU、rustc 1.99.1、Cargo 1.99.0、Deno 2.9.8。通常cache・既定features、`CARGO_INCREMENTAL=0`、test/dev debug=0、test strip=symbols、Cargo 8 jobs・offline・wrapper空、`TMPDIR=$PWD/target/t`。外側 `cargo test --workspace --exclude yoi-e2e --no-run --message-format=json` は一時診断撤去後、監視込み374.565（差分build費の対照なし）。単独doc実行は26.455、標準隔離下の再compileを防げなかった。通常 `env -u LD_LIBRARY_PATH deno task test --jobs 16`、各180秒、軽量記録あり。2回とも標準Rust binaryは140/140再利用。

|開始・条件|metadata|build|列挙|doc準備|実行|全体|Server lib延べ / 最長|外部rustc / 標本|
|---|---:|---:|---:|---:|---:|---:|---:|---:|
|10:18 保存対照 `8eb52bf5f`（基点まで報告のみ）|0.039|1.582|0.834|0.879|650.901|654.272|8962.708 / 97.835|324/324|
|11:45 固定版、docでRuntime・config-source-wasm・Serverを再compile|0.037|0.461|0.861|137.585|656.124|795.103|9150.465 / 94.749|387/394|
|13:02 同版準備済み|0.039|1.145|0.820|0.806|628.905|631.748|8568.869 / 90.419|313/313|

残差は計時境界等。約2秒間隔で別実行群を標本観測。再開時にビルドが見えず負荷平均0.89、起動直前には外部rustcが現れた。外部Server名は11:45に86標本、13:02に0。**無競合値ではない**。同版のwall差163.355のうち136.779はdoc準備差。保存対照との準備済みwall差−22.524も修正効果ではない。Runtime lib延べは今回434.016→456.705と逆向き。前後の負荷、診断の有無を固定できず、固定並列での全体短縮や準備費回収を主張しない。

- n1のServer libが準備済み16枠×実行時間の約85%を占める（CPU率ではない）。試験外から逐次stdoutの名前初出→次名か結果を観測し概算。出力のまとまり・遅延を含み、内部処理の時計ではない。第256は63.452→62.305、うちF33約47.726→44.738。第12は10.316→10.350、対象復元約0.907→1.460。復元の短縮より、実停止で何が完了したかの分離を優先。
- 3回とも最長は第122。準備済みでは未受付履歴の引継ぎ34.315、失効済みPlugin復元24.262、署名Journal再有効化16.121。単一の固定待ちとは確認できない。個別最大は第290の外部付与復旧55.522、次は第239の署名Jobポリシー50.923。次の比較は第122を優先し、履歴の準備と引継ぎ、Pluginの初回/再openと失効判定、署名再検査と待機を区切る。未受付の引継ぎ・再認可・旧操作拒否を保てる重複準備だけを候補にする。

## 受入6項目への差分

1. [時間の分解と通常採用](accept-251.md)に上記を追補。第122等の内部配賦は未了。[旧37/58](split-263.md)と[旧40](service-255.md)の分解は8件分割の同番号に転記しない。
2. 同条件反復は旧40の3件計平均154.044→145.519、旧58の履歴単独4.983→2.979等の局所証拠を再利用。12→16枠の効果、新規DBだけの[起動短縮](start-257.md)、8件化で得た時間上限への余裕とは別。無競合の全体対照は残る。
3. 今回各588/588、exit 0。Rust 583分割8927名に欠落・重複なし、8869成功・同じ58 ignored。保存対照とも分割コマンド一致。doc 13成功・21 ignored、Web unit/component 990/975、UX 29、tools 35成功。失敗・timeout・取消・通常未到達なし。任意E2E、browser、他OS・外部CIは未実行。
4. 上記2件と停止後の置換・故障・未join・遅延拒否・古い観測・会話限定拒否を含む部分確認Runtime 10件10.75、Server 3件48.92。通常toolsは列挙・失敗伝播・取消・孫回収を含む。`cargo check`、`cargo fmt --all -- --check`、状態名検査成功。runner変更なし。
5. 今回の試験と計測の独立判定、反映先はこの版のMR証拠で確認する。旧承認で代替しない。
6. [旧49 suite・55行](../t921-history55-20261216.md)と追加の現担当計78名を両回で個別照合、全成功。旧26/30の未完分も含む。現行失敗0と履歴の説明は別。旧503の内訳、F11・30・33・43・44・50・55等の欠けた証拠は[旧行別判定](accept-251.md)を維持し、今回の09:48と10:02の当時の順序も後続成功から補わない。

一次記録は専用域 `target/p267/`。`probes.patch`＋`red1`、`rprobe.patch`＋`green`、`stop1`、`drop2.patch`＋`resumeBuild`・`negative`。初回診断の `red` は編集用コマンド不在で元版、`drop` は別fixture初期化不足でcompile失敗、`drop2` は通信断で終端不明（差分一致・残存処理/負例記録なしを確認し未完分から再開）。`prepared`、`rtcheck`、`srvcheck`、`doc`、`joint`、`warm` の各 `.meta/.err/.out/.load`、`summary.cjs`・`results`、`times`・`warmtimes`。`jointid`・`warmid` が指す `target/normal-tests/` の `inventory.json`、`summary.json` と各ログ。再起動で途切れた `prewarm` は負荷観測だけ。診断用差分・生ログはGit非同梱。
