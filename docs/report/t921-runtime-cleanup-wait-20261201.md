# T-921 Runtime cleanup試験の待機短縮と独立した2失敗再現（2026-12-01）

## 採用候補と範囲

**cleanupが実際に開始されたことを確認して、1試験のtest-local待機だけを2秒→250msへ縮めた。** 基点は `6210459d4bce432de595adf32f3dc5f0ffc3f3a2` / tree `d1cd6ff582212074cd888909b7eb06f9ccaff3bd`。前A/Bは反映済みで再開しない。今回の独立Server2失敗は再現・分類だけで、Runtime変更の成功数へ混ぜず製品修理もしない。

変更は `crates/worker-runtime/src/worker_backend_restore_failure_tests.rs` の `profile_restore_cleanup_timeout_keeps_running_join_and_late_failure_reconciles_without_execution` のみ。短い定数だけで初期復旧前にtimeoutしても成功する回避を防ぐため、初回restore呼出しが返った直後に既存 `cleanup_gate` が実cleanupでtake済みであることもassertする。このgateは `cleanup_failed_restore` がentered通知より前にtakeし、同じ実owned taskがNotifyで待つ。初期復旧中にdeadlineへ達したなら追加assertが失敗する。既存の5秒entered安全上限はそのまま残す。

**製品のtimeout/default/wait/join/cancelも、元の保証も変えていない。** 実cleanup gate/owned task、同request retry2回、pending task同Arc、保存されたinjected primary failure、executions==1、release後Accepted/worker1、同operation_idのresumeとreplay/追加実行なし、stop後pending/hub/workers/failed_resources空を全保持する。新しいproduct hook、共有fixture、skip/ignore、入力縮小、assert削除、SessionStore変更はない。

## 通常比較と有限負荷

**同じ通常profile/features・隔離・exact条件のABAB4回で、局所平均5.127657秒短縮した。** 旧W1219の1d12173fでの6.585367/6.588420秒は候補選定の参考に留め、今回の新比較値へ付け替えない。1d12173f→6210459dのRuntime/依存lock差0と既存通常artifactを照合した。

| 新実行 | command wall秒 | 結果 |
| --- | ---: | --- |
| A1：2秒 | 6.548996997 | 1P |
| B1：250ms+cleanup到達assert | 1.545785454 | 1P |
| A2：2秒 | 6.569752965 | 1P |
| B2：同候補 | 1.317651191 | 1P |

平均6.559374981→1.431718322秒、差 **5.127656658秒/78.172946%（この1caseだけ）**。側別n=2、cache/hostが完全同負荷とは保証しない。3回の2秒待ちを250msへ変えた理論差5.25秒と整合するが、計測差全部を厳密な内部phaseへ配賦しない。準備buildやrunner隔離作成費はcommand時間と別に保存する。全体wallや他ケースへの効果ではない。

- 候補の有限負荷は**独立した2process同時×5batch、計10回**を追加し全10P。各processに独立HOME/Git/YOI config/data/run/temp namespace、libtest1と180秒上限を使用。commandは1.311595〜1.331790秒。無制限反復や人工CPU burnerは加えない。この負荷条件で到達/回収を確認したのであり全環境での非flaky保証ではない。
- 近傍の実負例3名も新実行し全3P：cleanup失敗のowner/cause保持・deferred provider非open（0.567973秒）、実artifact cleanup失敗の同owner/cause保持（2.557739秒）、attachment revocationが古い候補を再活性化しない（2.429837秒）。各元の負例assertを保持する。
- 合計**Runtime17P/4名**＝baseline比較2 + candidate比較2 + candidate負荷10 + candidate近傍3。候補実行15Pであり17すべてをcandidate上の新実行とは呼ばない。ignored/outer timeout/cancel0。通常Runtime全865登録名は基点/candidate一致。

## artifact・準備費・環境

**既存targetを再利用し、準備build費51.276751秒をテスト短縮へ混ぜない。** 基点Runtime binary SHA256 `6ea6ee9327d2a54d2c0685a16dae6a345d3cd85732b2a779913bf2cd9defe8db`。候補 `8263bbff4598faa2ddbe9f2bfd9d7837a68ea0d124d85c7614ecef0b522a50b3`。既存A-restoredの通常workspace artifact/closureに対応するRuntimeを保存し、同feature集合を維持した通常workspace no-runで候補を得た。default/fs-store/http-server/test-support/ws-server、opt0/line-tables-only/assertions+overflowは前後同一。Linux x86_64/rustc1.99.1/Deno2.9.8、外側sccache/KACHE継承、実試験は現行 `tools/test.ts` の `prepareTestIsolation/execute` でcompiler wrapper無効・子だけの環境を準備する。

最初の `cargo test -p worker-runtime --lib --features test-support,http-server --no-run ... --jobs 2` は11.0秒時点でmonitorが自分のsccache daemon配下rustcを別ownerと誤判定し取消、exit130/11.0秒、artifact未採用。元のworkspace feature unificationとも異なるためこの部分buildを比較に使わない。PID/ppid/argvと取消後の実hostを確認し、rustcのpathだけをshared Cargo所有の証拠としないようローカルmonitorを訂正した。以後もcompiler samplesは保存する。実共有Cargoや空き不足を許容する変更ではない。

訂正後の `cargo test --workspace --exclude yoi-e2e --no-run --message-format=json --jobs 2` は40.277506秒/exit0。取消11.0秒を含め準備build計51.276751秒（600秒上限内）。初回費だけを局所差で換算すると約10case反復分だが、将来のcache/loadで変わり、全体build速度改善や調査費用の即時回収ではない。check `cargo check --jobs 2` 0.407476秒、fmt6.118555秒、命名検査0.331040秒、diff-check pass。通常比較4回には認識した外部compiler samples0、保存survivors空。疎なsamplingは等負荷/全子孫/peakRSSの証明ではない。

## 独立したServer2失敗：再現だけ、修理なし

**最新対応ordinary Serverで両方を各2回再現したが、fixture/productの最終責任はunknownとして返す。** 使用binaryは前scopeで6210459dのsource/hash/profileと照合済みの `A-restored-binary` SHA256 `45d25e9eb3ffb207d70365c20ab5a01471c7edb4805fadb809fd290628de43cc`。今回のRuntime変更は依存libraryへ入らないprivate cfg(test)試験だけ。古いbinaryを新sourceと呼ばず、Server no-run/cold cloneを追加しない。各exact/nocapture/libtest1/case180秒、起動前にcheckout内restore-test-environmentの専用YOI config/data/runを実作成した。

1. `server::tests::restored_parent_control_tests::restored_runtime_parent_lists_and_inputs_existing_child`：**4.804855/5.172037秒、各exit101**。両回とも512行 `WorkspaceApi::new_with_execution_backend` の再openで `invalid embedded Worker backend ... Restore observation conflicts with the current operation`。525行以降の明示Restore/child list/inputへ未到達。supplementaryはcleanup Stopの `no retained actual execution termination evidence; map absence is not shutdown proof` とJoinError panic。cold APIが同じretained execution backendを再利用するfixture/product所有境界で再現したことは確定、warm/cold ownerのどちらが誤りか・競合generation値は未観測でunknown。環境不足や今回Runtime回帰と断定しない。
2. `server::tests::external_grant_failure_tests::external_grant_failure_terminal_primary_survives_state_or_audit_failure`：**6.246349/6.292436秒、各exit101**。owner GETでobservation>=1を待つ267行の5秒内部timeout。case全体180秒のtimeoutではない。二回目のみ、自分のtest descendantのFDが指す隔離SQLiteを**read-only**で読み、選択した非秘密列の7snapshotを保存した。実provider `grant-failure-provider`、generation1、pending→online/not_required、observation0、trigger `fail_disconnect_state` を取得。最初の `audit_failure=false` 枝で停止し、audit_failure=true・後段primary+supplementaryの対応/reload/redactionへは未到達。最後のdistinct snapshotをterminal直前と偽らない。primary protocol error後の保存失敗/owner GET投影の因果とfixture/product責任はunknown。観測は診断であり性能値へ混ぜない。

2失敗×2回＝**4F/2名**であり、driver completeは4結果を記録できた意味でpassではない。両Server runのexternal-grant commandには別Workdirのcargo/rustcを1sampleずつ認識したため等負荷比較ではない（ABABには混入なし）。現sourceで失敗を再現した根拠と未到達は確定したが、無関係な製品修理、timeout延長、assert削除、3回目の再現はしない。

## 証拠・未実行・有限境界

全command/raw/env/source/dirty patch/binary/status/resourceとreadonly witnessは同Workdir `target/t921-cleanup-20261201/`。`validation.json` SHA256 **`3b550b7448b51778de01725c19c8e3790addc24afd8907d4283d085576df47b0`** は252file hashesを保持する。`summarize.cjs` がexit0で元assert全保持、profile/features、全865listing、17P/4F、資源・closureを照合した。rawはこのWorkdirでアクセス可能であり任意cloneでの可用性は約束しない。Server部分成績はtyped result `01a2324c-a50f-7ed2-a94c-da15510bf4e1` でもSubjectへ返した。

**標準root/fullcrate/UI E2Eは追加0**。1800秒（15:41:50〜16:11:50Z、review含む）/準備build計600秒/jobs2/case180の選択scopeであり、全体検証の代替ではない。通常全体/全crate/doctest/明示E2E/ignored bodyは今回未実行。旧全体失敗数と6748.698case秒/全時間説明・最終全体受入は未達。別群/SessionStore/T924/T925/依存Ticket/cleanup/closeを開始しない。有効Runtime差分のfresh独立reviewと保存publicationはMRの別証拠で判断する。
