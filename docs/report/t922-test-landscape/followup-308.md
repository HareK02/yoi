# T-921 #308｜通常の分割から機能・個別の秒数を引く

**通常16枠は約619～626秒。Server libが全タスクの延べの約86%を占めるが、最後はServer外のMR store。** #304/305は通常の経過、Dは同じ対象を実行した別の個別計時。機能の秒数はDのケース延べであり、通常wallから引ける値ではない。[通常3走・保証と限界](followup-296.md#5a232a151) · [旧#284の測定](followup-284.md) · [#285の内部段階](followup-285.md) · [#287の付け外し](followup-287.md)

## 同じ対象、別の時計

Dの固定版は実 `main:hare/develop` の `09464f8bd85129d7705f29de99dc77f8bc4fa806` / tree `59fdd65cdefabfb4db05de036b89cdc244b9dace`。#304/305の実測版 `5a232a151ab288b10a0505453273b93d4157b96c` / tree `b89e6306e7e50e7c2cdede80c00ebece472bc8d0` との差は報告Markdown 2本のみ。3走照合では140実行物・583 Rust分割のコマンド、環境、選択名・順序（Dの診断オプションを除く）と終端が一致。通常ログは分割の時計まで。旧#284の2,451 Server名をすべて含み、#302の失敗出力を検査する小テストが1件増えた（D `219:11`、約35µs）。**既存1,009名で分割IDが変わった**ので、旧混合分割を現版へ転記しない。

本体の前は **metadata → 外側build → Rust列挙 → doctestのCargo準備** の直列。続いて最大16枠。Server libは各分割内1 thread。docの個々の例のcompile・実行は本体に含み、Web/UX/toolsも同時に起動する。Cargoの1 jobは本体16枠とは別。

|走|runner wall（監視込み）|metadata / 外側build / 列挙 / doc Cargo準備|本体|全タスク延べ（枠秒）|本体−延べ/16（秒相当）|
|---|---:|---:|---:|---:|---:|
|#304 通常|619.095（621.006）|0.035 / 1.077 / 0.703 / 0.908|616.332|9737.452|7.741|
|#305 通常|625.861（627.369）|0.035 / 1.042 / 0.734 / 0.910|623.105|9838.597|8.193|
|D 個別計時|693.462（693.787）|0.038 / 1.073 / 0.698 / 0.907|690.713|9882.339|73.067|

全3走・runner exit 0、**588/588**。Rust 8,931選択（8,873成功＋既存58 ignored）。Server lib 307分割、**2,405成功＋既存47 ignored**。doc 13成功＋21既存ignored、Web unit/component・UX・tools 990/975/29/35成功。失敗・runner timeout・取消・通常未到達は0。Dの`528`/`529`ではlibtestの非終端 `timeout` 通知を各1件記録し、その後は同じ名の `ok`、suite `ok`、runner `timedOut=false`。失敗や未到達を成功へ読み替えていない。明示E2E、browser、描画目視、他OS/CIは別、未実行。

### 並行するグループと実際の末尾

[全588タスクの時間表](evidence-308/suites.tsv)の `target` でまとめられる。開始・終了はrunner起点からの推定。下は長い占有または末尾に関係する抜粋（秒）。延べはCPU秒ではなく、重なる区間や分割間の隙間を含む開始–終了幅とも異なる。

|target|本数|#304 開始–終了 / 延べ|#305 開始–終了 / 延べ|
|---|---:|---:|---:|
|Server lib|307|2.782–560.778 / 8399.135|2.777–569.466 / 8505.199|
|Runtime lib|28|514.289–582.390 / 447.310|521.122–591.802 / 487.516|
|Standalone lib|6|567.374–606.115 / 196.937|576.854–611.794 / 180.332|
|Subjektiv lib|6|580.663–617.846 / 181.947|589.897–625.027 / 164.830|
|Worker lib|46|548.863–574.998 / 169.450|559.102–583.813 / 167.232|
|Ticket lib|4|584.623–610.548 / 53.527|593.674–616.723 / 49.731|
|MR store `509`|1|601.559–619.094 / 17.535|607.484–625.859 / 18.375|
|doc本体・Web/UX・tools|5|開始直後、25.506まで|開始直後、26.030まで|

通常のServer lib終了後は **58.317／56.395秒**。Runtime libは終了前から約46.5／48.3秒の区間で重なる。最長Server分割 `126`（第122、82.720／83.460秒）は末尾ではない。末尾のMR storeとSubjektiv第2 `464` は16.287／17.543秒重なり、終端差は1.248／0.833秒。16枠の区間は推定600.509／606.493秒。表の残差相当秒は起動や末尾の空きも含み、短縮可能量ではない。

Dでは最後が `529`（89.579秒）、次が `528`（76.650秒）。内部Cargoの完了表示は59.01／33.44秒（通常#304で0.27／0.36、#305で0.35／0.25秒）。D本体の約3秒ごとの標本は外部compiler/linker 209/228、同cgroup 43/228、外部RSS和最大2.036 GiB、1分load 2.57～29.83（中央値19.47）、MemAvailable最低38.912 GiB。通常の外部検出203/204、199/206と条件は同一でない。内部build増は観測事実だが、診断追加の純粋負荷、内部cacheの差、CPU・I/O・並走競合の影響を分離していない。**Dの末尾を通常の末尾に、D−通常の差を計装費や短縮量にしない。**

## Server機能と具体的なテスト（Dの時計）

[全Rustケース表](evidence-308/cases.tsv)の `id` で通常の分割と結合し、`server_primary` で一度だけ集計する。`id:行` はDの終端。名称で検索できるよう遅い具体例を各機能1件示す。分割数はその機能が含まれる分割数で重複する。**307分割すべて複数機能を含み、通常の混合分割の時間は按分しない。**

|主分類|成功＋既存ignored|D ケース延べ秒|分割数|代表（D 秒・座標）|
|---|---:|---:|---:|---|
|Plugin/Service|253＋0|1256.147|252|`service_delegation_source_replaced_in_queue_denies_acquire_ack_and_disclosure` 47.827（191:9）|
|Ticket/Assignment|298＋3|1185.866|197|`ordinary_two_subjects_builtin_coders_edit_validate_save_evaluate_and_track` 44.361（261:21）|
|Journal|137＋8|1155.514|126|`unnotified_multisession_multisegment_utf8_history_chains_bounded_jobs_without_gaps` 48.443（134:13）|
|Worker/Runtime/Session|390＋0|705.689|221|`session_runtime_reply_rechecks_policy_body_and_observation_before_delivering_data` 22.634（249:5）|
|Chat/Messaging|70＋10|482.153|77|`reassignment_during_private_chat_result_evaluation_refuses_old_report_as_execution_authority` 29.759（045:36）|
|Workdir/Repository|258＋2|460.135|177|`handler_terminal_command_overflow_then_worker_removal_has_no_cumulative_runtime_use` 25.767（306:23）|
|Config/Profile|174＋0|458.176|135|`missing_empty_excluded_and_revoked_config_defaults_survive_reopen_without_merging` 20.106（100:3）|
|Auth/Admission|193＋0|456.889|143|`policy_mutation_before_reserve_after_bind_and_before_dispatch_excludes_initial_input` 23.666（184:11）|
|MR/Review|52＋1|408.023|49|`stopped_coder_continues_on_another_worker_without_replacing_ticket_assignment` 43.624（269:21）|
|Subject Body|37＋0|369.778|36|`subject_successor_keeps_children_after_old_parent_public_cleanup_refusal` 26.710（222:16）|
|Job|151＋0|350.562|121|`signed_job_host_policy_origin_and_attempt_fences_stop_frozen_input_model_supply` 48.414（244:11）|
|Store/Infrastructure|166＋0|268.189|141|`retained_server_inputs_apply_only_the_missing_tail_and_reopen_without_new_receipts` 15.909（159:22）|
|Memory|48＋22|220.666|54|`signed_memory_embedded_rotation_fences_original_binding` 11.237（157:16）|
|Drive|52＋1|208.073|53|`omitted_discovery_limits_use_backend_maximum_pages_in_tools_and_native_wip` 16.331（034:20）|
|External grant|55＋0|201.348|55|`external_grant_resources_recover_deleted_unlinked_missing_and_remaining_targets` 51.728（294:7）|
|Subject lifecycle|55＋0|150.866|54|`old_job_removal_reconciles_exact_input_then_erases_copies_across_http_retry_and_restart` 37.837（307:26）|
|複合境界|16＋0|41.591|16|`drive_and_config_preflight_keep_live_authority_owned_and_report_overload_as_availability` 8.313（231:5）|
|**計**|**2405＋47**|**8379.667**|**307**|Server libのみ、重複なし|

`未分類` だった112件をテスト本文のassertから再判定し、97件を機能へ、15件を複合境界へ（現Dで計109.821秒、うち複合33.279秒）。従来の複合1件を合わせると16件・41.591秒。例えば `163:7` はTicketの閉鎖・再開だけでなくWorker routing identityの失効と再割当を一緒に検査するため分離しない。[個別の判断と固定版のソース行](evidence-308/classification.tsv)には112件のほか、追加の純粋診断1件と確認できた旧分類の補正11件を載せた（例：DbExecutor内の `job` は製品Jobでない）。残りは[旧分類の規則](evidence-284/classify.cjs)を引き継いだ主責務ラベルで、全既分類のassert再監査や内部費用の分解ではない。分類更新もあるため旧#284との伸減率は計算しない。

**D内の残差：** Server libの分割経過の和8388.166枠秒、libtest suiteの和8381.420秒、個別の和8379.667秒。差は合計 **8.498秒**（丸め前で外側6.746／libtest内1.752）。起動、出力・回収等を含む残差を機能へ配賦しない。`ignored` は時計なし。Server以外では同一分割のケースが並行することもあるため、個別の和は経過の分解ではない（例：`509`のD runnerは17.633秒）。

## 短縮を検討する順番と、まだ測っていないもの

1. **Serverで優先するのは反復準備。** 上位3群でケース延べの約43%。[#285の旧版の段階計時](followup-285.md)で `service_delegation_source_replaced_in_queue_denies_acquire_ack_and_disclosure` は44.569秒中fixture/owner準備26.397秒。現Dは47.827秒だが、旧比率を掛けない。9境界・独立DB・実署名・queue中の失効と非開示を残し、不変準備だけを候補にする。単体で最長の外部grant `294:7`（51.728秒）は15条件の実接続・回復境界。既採用の[#282の反復短縮](followup-282.md)の範囲を越えて接続や失効条件を省く根拠はない。
2. **Ticket・Journal・Jobは別の待ち。** Ticket `261:21`（44.361秒）とJournal `134:13`（48.443秒）は#285で段階を測った名前と同じでも現分割・負荷は別。旧Ticketの2主体の編集・評価まで22.431秒、旧Journalの後続記録・終了観測27.910秒は処理と待ちが共存する。Job `244:11`（48.414秒）は署名された供給のhost policy/origin/attemptフェンスを検査する別機能。この3群で追計時を選ぶなら、まずJournalの後続子の起動・実処理・終了とHostの観測を代表1件で分ける。Jobのフェンス検査は内訳未計時のまま、待ちや準備のどちらが主因ともいわない。#273の別履歴例で確定後の試験検出は2～4ms、pollや回収を先に削る根拠はない。
3. **通常末尾を狙うならMRとSubjektivを一緒に見る。** [#281の別走](followup-282.md)はMRの実DB準備14.480秒・Subjektivの1,000 bind 15.358秒。現Dのケース秒を通常の末尾に置き換えない。独立2接続での競合／上限・失効を維持して比較する。Dだけ重い内部trybuildは現時点では通常の末尾でない。

[#17の旧8枠・16枠on/off](followup-279.md)と[#287の3群一括除外](followup-287.md)は、投入時刻・残した群の経過も変わることの証拠。#287の97.230／210.070秒の差は選択・負荷差を含み、片方のBには引継ぎ失敗がある。現在の個別時計から除外寄与や現版全体の改善率を逆算できない。今回、現版の個別・分割時計を揃えたが、追加の内部計時はしない。大きそうな区間は上の候補に限定し、現在の測定だけでは隔離した費用や短縮の採否を決められない。

## 検算・再現

- **参照の引き方**：`cases.tsv` の一意キーは `id`＋名前（`suites.tsv` の `target`＋名前でも一意）。ケースの通常2列（列名は `*_stdout_start_line`）は各元stdoutにおける親libtestの名前表示行で、開始イベントではない。D列はJSON終端行。`400` の `subject_process_child` は通常2走とも親の3行目を指し、`--exact` で起動した子の同名表示（8・18行目）は座標にも親の9件にも加えない。`suites.tsv` の `log` は元の `.result.json`／`.stdout` の接頭辞、`one_thread_explicit` は診断Rustの `--test-threads 1`。全Rustケースを載せ、doc/Web/UX/toolsの時計はsuiteまで。`server_primary` が空なのはServer lib以外。成功行の `diag_case_seconds` を機能別に合計、`id` で数えれば出現分割数。表には公開コードのテスト名・結果種別・秒・照合用座標のみを収録し、生ログはGitに含めない。
- **一次証拠**：専用Workdirの `target/p304/normal.id`、`target/p305/normal.id`、`target/p308/diag.id` → `target/normal-tests/<run-id>/`。UTC IDは順に `2026-12-18T10-51-13.848Z-60848f8e-4a4f-4e29-abc8-1a38376ebfee`、`2026-12-18T11-18-22.945Z-68614f01-4fa9-40bc-b5e2-2752e9f700bb`、`2026-12-18T11-54-26.734Z-0f279fb9-74ce-44c4-88a6-bd8660817722`。`summary.json`、`inventory.json`、各resultと元stdout/stderr、`build.stdout`、`normal/diag.meta` と `.load`。終了推定は `wallSeconds + (mtime(result) − mtime(summary))/1000`（mtimeはms）、開始は終了−`executionSeconds ?? seconds`。本体区間で開始/終了の差分を重ねると占有分布になる。元mtimeが必要で、個別caseの開始時刻とは違う。負荷は `.load` のrunning標本のうち `mtime(summary) − executionSeconds` 以降（単位を揃える）。
- **再現条件**：Linux 7.3.8 x86_64・24論理CPU、rustc 1.99.1 / Cargo 1.99.0 / Deno 2.9.8、既定features・通常隔離。[#284の一時複製手順](evidence-284/README.md)でDは正常系を全選択。基点だけ上記 `09464f8bd` に替え、`RUSTC_WRAPPER='' CARGO_INCREMENTAL=0 CARGO_BUILD_JOBS=1 CARGO_PROFILE_TEST_DEBUG=0 CARGO_PROFILE_TEST_STRIP=symbols CARGO_PROFILE_DEV_DEBUG=0 CARGO_NET_OFFLINE=true TMPDIR=$PWD/target/t`。準備済みの専用Workdirで一時 `tools/test-p284.ts` を作成、`env -u LD_LIBRARY_PATH deno run --cached-only --allow-read --allow-write=target --allow-run --allow-env --allow-sys=uid tools/test-p284.ts --jobs 16`。Rust実行だけ `-Z unstable-options --format json --report-time` と `RUSTC_BOOTSTRAP=1` を追加（子へ継承あり）、選択・timeout・通常runnerは不変。外側実行物140/140 fresh、全artifact896/897 fresh（補助Wasmのみ非fresh）。事前・事後の140実行物のSHA-256一致。一時複製は終了後に削除。内部cache・並走負荷は移植できない。通常は測定版の保存結果を再利用し、繰り返していない。

リポジトリルートで公開表だけから数える例（`未分類` の旧名を引くときもServer行だけを対象にする）。

```sh
awk -F '\t' 'NR>1 && $7!="" {
  g=$7; ok[g]+=($5=="ok"); ig[g]+=($5=="ignored"); s[g]+=$6
  if (!seen[g,$1]++) shards[g]++
} END {
  for (g in s) printf "%s\t%d+%d\t%.3f\t%d\n",g,ok[g],ig[g],s[g],shards[g]
}' docs/report/t922-test-landscape/evidence-308/cases.tsv
```
