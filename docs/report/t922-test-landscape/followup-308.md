# T-921 #308｜通常の分割から機能・個別の秒数を引く

[現行入力 `43431649a` の通常全選択と省略対照（#313）](#31343431649a-の通常待ち時間と-git-作業領域省略の対照)は後段。

**#304/305の通常16枠は約619～626秒。Server libが全タスクの延べの約86%を占めるが、最後はServer外のMR store。** #304/305は通常の経過、Dは同じ対象を実行した別の個別計時。機能の秒数はDのケース延べであり、通常wallから引ける値ではない。[通常3走・保証と限界](followup-296.md#5a232a151) · [旧#284の測定](followup-284.md) · [#285の内部段階](followup-285.md) · [#287の付け外し](followup-287.md)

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

## #310｜2代表の処理と完了検出を分ける

**TicketはCoderを配置してWorkdirを照合する経路、Journalは子の記録処理・起動と回収が短縮の比較候補。試験側の完了待ちは先に削らない。** #285→#308の対応は Service `191 → 191:9`、Ticket `260 → 261:21`、Journal `133 → 134:13`。完全名と3件の定義ファイルのGit blobは一致するが、同じ分割に残った名前は代表自身を含め5/8・4/8・3/8。#285は16枠で外部compiler検出なし、Dは16枠で209/228標本に検出、下の#310は単独実行。それぞれ別の時計であり、差を短縮量・計装費にしない。

- **Serviceは再計時不要。** [#285](followup-285.md)の44.569秒のうちfixture/owner準備 **26.397** 秒、検査用入力準備 **12.338** 秒、dispatch→ゲート **5.148** 秒、ゲート到達→差替えと解放直前 **0.286** 秒、そこから応答・join **0.131** 秒。残差0.231秒。短縮は認可に影響しない不変準備の再利用だけを比較し、9境界、実署名、独立DB、queue内の差替え後にlease・ack・開示・副作用がない検査を保つ。
- **Ticket `261:21`、#310で33.834秒。** harness/2主体の準備は **3.076 / 6.008** 秒。最初の送信開始→両評価を受信は **17.067** 秒（2主体の送信〜受信の時間窓は16.858秒重複）。両送信0.378、そこから両編集受信11.607、両評価受信までさらに5.082秒。主体別ではCoder spawn要求→Workdir等の照合を経て入力送信要求まで **6.035–6.201** 秒（そのうち接続照合開始→送信 **4.823–5.016**）。barrier通過→編集・validate/Git保存・結果receiptは **0.980–1.030** 秒、receipt側準備→評価・tracking側準備 **5.082–5.105** 秒（うち評価query→tracking更新要求 **1.966–1.967**）。各receipt/評価が送信側で準備できてから試験の既存受信まで **32–39µs**。DBのcommit時刻との差ではない。片方のbarrierは0.519秒で、重なりを検証するため維持する。Stop要求→held future drop 0.148、drop→応答0.390秒（終了証明の保存時刻は未計時）。Stop outcome後の復帰・保存結果の再読 **5.573** 秒、再読→残る拒否検査等1.011秒、本文外残差0.123秒。validate、受信待ち、終了証明を削るより、まず配置・接続の複数往復に再利用できる不変作業があるかを比較する。2主体、署名、独立Workdir、編集・保存・評価・Stop証明、再開と旧割当の拒否は維持する。
- **Journal `134:13`、#310で34.892秒。** fixture/seed **2.882 / 0.115** 秒、remove応答まで **2.088**、そこから capture・削除検出 **0.316**。最初の記録許可→最初の子の `Completed` 検出 **6.648**、全許可→全記録と回収の検査成立 **22.774** 秒。2 Host・6子（各1 attempt）。子別のdispatch claim後→初回script **0.926–1.571** 秒、最初→最後の観測script呼出の許可点 **2.638–5.427** 秒（実Tool往復を含む。もう一方の初回ゲートだけ別に5.425秒、元の試験の意図的な保持）、既存のrun-teardown順序待ち **0.015–0.225**、実Worker回収入口→cleanup保存呼出直前 **1.058–1.136** 秒。最後の観測script許可→cleanup前処理 **0.078–0.866** 秒は、最終応答のマーカーが到達せず、結果受付・同期を未分離のまま残す。

  子 `Completed` のStore呼出前後で可視化点を挟むと、最初のHost再観測までの幅は Host Aの3子で **0.899–1.208秒**、Host Bの3子で **9.3–29.0ms**（各差の下端はStore成功復帰から、上端はStore呼出前から）。Aの次子dispatchはこの観測より後だが、**最後に完了したHostはB**。Aの遅れを削ればこの走の末尾も同じだけ縮むとはいえない。最初の子確定→試験検出 **14.7–26.5ms**、最後のHost結果確定→全ownerの試験検出 **4.7–9.4ms**（UPDATE前→commit成功後で挟む）。その後の確認は11.2ms、残りの原文/アーカイブ検査は0.051秒。子のdispatch→Host検出を全許可以降に切って得た和集合は **22.720** 秒（加算すると重複16.328秒）。起動・初回ゲート・script観測窓・cleanup開始から子確定・Host検出までとHost書込の和集合は **22.004** 秒、残差 **0.771** 秒（観測しなかった隙間・後段の検査等。本文外0.013秒）。先に比較するのは末尾側の子の起動・記録・回収の反復と、Aの完了からHostを再起動するまでの経路。遅れをpollだけの費用とせず、25msの試験pollを短くする根拠にはしない。UTF-8/chunk、全原文・位置・重複排除、既存の実Controller teardownと資源回収は保つ。

[#287の付け外し](followup-287.md)は旧source、旧主分類694名・16枠の同時負荷つき比較（A/B/Bʳ/Aʳのwallは679.747/582.517/471.115/681.185秒、成功588/587/588/588タスク、各588タスク中）。Bの残した引継ぎ失敗1件は保持する。#310はその比較をやり直さず、個別経路の秒を通常wallや除外寄与へ割り当てない。

**#310の一次証拠と条件**：基点 `ddbae12a954b2b19ca9084b56fad744786150ef3` / tree `d374923e3722ccc0cea495f414dc23daed430b1c`。ローカル時計のみ `79d3adc4e5b825931c1ea8b0a0b0a0561164fefa` / tree `98977b5b47c71588aba0add60f2e8e3b5254eac9`（`target/p310/diagnostic.patch`、SHA-256 `3d71fffd7b7bcfa87febf9de095a364111a8b9135d8b517efc5c31de112aa4f9`）。製品ビルドでは無効なテスト時計だけを追加し、入力・順序・assert・回収を変更しない。Linux 7.3.8 x86_64、24論理CPU、rustc/Cargo 1.99.1/1.99.0・Deno 2.9.8、既定features、同Workdirのcache、test profile opt=1/debug infoなし。外側の準備 `cargo test --workspace --exclude yoi-e2e --no-run --message-format=json`（Cargo 8 jobs、offline、`build.meta`）は306秒、測定外。未変更の `tools/test.ts` の隔離と実行管理を `target/p310/local.ts` から再利用し、保存inventoryの完全名を `--exact --test-threads 1` で別processに各1件直列実行（既存Tokio内8/6 threads、libtest JSON計時）。各1/1、process経過33.862/34.913秒、失敗・timeout・取消0。3秒標本の外部compiler検出は0/12、4/12、完全無競合とはいえない。`target/p310/{exact.meta,ticket.*,journal.*}`（stdout/stderr/result/条件、別々の単調時計。`verify-{ticket,journal}.cjs` でID対応・差・和集合を検算）。資料以外の差分を公開せず、通常全体・Service・除外・任意E2Eは再走しない。観測は1件1回であり、短縮効果や実CPU秒は未測定。

## #313｜43431649a の通常待ち時間と Git 作業領域省略の対照

**採用版は準備済み16枠で約583～591秒。#282で省いたGit初期化32件を現行入力でも確認したが、全体の観測差は省略単独の効果にできない。** A（採用版）は `43431649a70b7fd013b1d42ef44fb7629d8e23ff` / tree `3f0bac99d34c139556f1c355ba9938fd65d6a501`。通常#304/305の `5a232a151` からの差は資料のみ。B（作成を戻すローカル対照）は `f7aca0dc16c5edc396019c1a07764ed3f9cebecb` / tree `7beb1d43c315a680d8432120a53d01f540b3173b`。以下は両版ともテストを改変して時計を加えた走ではなく、標準runnerの軽量記録。

### 準備済み全選択の順逆比較

|順|metadata / runner内build / 列挙 / doc Cargo準備（秒）|本体（秒）|runner wall（監視込み、秒）|Server第290 `294`（秒）|該当13分割の延べ（秒）|本体の外部build検出|成功/全タスク|
|---|---:|---:|---:|---:|---:|---:|---:|
|A1w|0.035 / 0.880 / 0.681 / 0.723|581.049|583.399（585.116）|67.672|350.613|101/192|588/588|
|B1|0.037 / 0.411 / 0.726 / 0.773|607.235|609.214（609.544）|67.607|354.578|110/200|588/588|
|B2|0.039 / 0.912 / 0.739 / 0.792|599.904|602.418（603.497）|68.102|372.901|152/198|588/588|
|A2|0.036 / 0.434 / 0.689 / 0.729|588.674|590.595（591.175）|63.246|354.821|166/194|588/588|

- **省いた作業と時間差は別。** 13分割のstdoutのGit初期化表示は各組ともB 51→A 19（第290は16→1、他の1件を含む）。順／逆の **A−B** は総wall **−25.815／−11.823秒**、本体 −26.186／−11.230秒、13分割の延べ −3.965／−18.080秒、代表第290 **+0.065／−4.856秒**。13分割は他ケースも含む占有の和。実際の末尾は4走ともMR store `509`（Aの実行自体は14.775／14.983秒）。Aのdoc例のcompile・実行は22.155／22.861秒で本体に含まれ、Web/UX/toolsやRustと重なる。
- **並走は分離し切れない。** 外部Cargo/コンパイラ/リンカは測定コマンドと別のcgroupにいるものを約3秒間隔で数えた。本体のRSS和の標本最大は実行順に3.243／4.409／2.028／1.996 GiB、1分load範囲は10.60–28.43／5.45–28.75／18.98–31.01／3.74–29.17。標本はCPU/I/O・lock待ちやその因果を示さない。代表分割は方向不一致。現行で低競合時の局所・全体の短縮量や準備費を含む差引きは未確定。採用根拠の反復実測は別条件の[#282（当時はAが元、Bが省略版）](followup-282.md#比較無計装の固定ab)を参照。
- **準備費は上表の外。** source切替時の外側buildはA初回378.836秒、B切替372.713秒、A再切替396.917秒（監視込み、全exit 0）。既存成果物を再利用し、非freshはServer lib testと一部の補助Wasm。B2はB1直後のcache。別途、初回通常A `A1` も588/588だがdocのCargo準備143.898秒、本体610.556秒、wall755.746秒で、準備済みの対照には入れない。4比較走は140 Rust実行物が全fresh（全artifactは896／897／896／897件がfresh、各897件中）。初回doc・source切替buildの差を短縮量に足さない。

### 成否と短縮判断の参照先

#304と選択名・順序・分割コマンド一致。4走ともexit 0、欠落・重複・失敗・runner timeout・取消・通常未到達は0。583 Rust分割で8,873成功＋既存58 ignored、docは13成功＋既存21 ignored、Web unit/component・UX・toolsは990／975／29／35成功。[旧49 suite・55行の主担当と補足](../t921-history55-20261216.md)と追加境界は計78/78、[後発の台帳](failures-279.md)・[Job通知の正負検査](followup-296.md#保証未実行過去の不明点)とは履歴の原因と現行の検査を分ける。明示[Server/Runtime E2E](e2e.md)、browser・目視・他OS/CIは未実行。

- **#302と#287は別の証拠。** 純粋診断 `handoff_failure_prints_only_observed_stages_and_safe_outcome`（通常stdout `219:7`）と、不在中保存spawnの回復・失効spawnの拒否・交代中完了spawnの採用（`224:7–12`、`225:7–12`、`226:12–17`）は全走成功。実失敗時の `HANDOFF_FAILURE` は未観測。[#287の旧source・3群一括除外B](followup-287.md)の `225` は同名の後継検査がHTTP timeout・ACK `Elapsed(())`・重なりのassertで失敗。期限の前後、spawnの終端種別と原因は旧ログから分からない。現行通常で再現せず、現行故障を示す証拠はないが、昔の原因の解明・修理の証拠でもない。除外差を個別機能や現行通常の短縮量にしない。
- **#312は不採用。** Serviceの独立DB・署名とqueue内の失効検査を残して初期policy保存の重複だけを除いた案。代表は各1/1成功、B（試作）−A（採用済み現行）の順逆4対は −0.172／+1.149／+0.212／+1.262秒、中央値34.801対34.682秒。速いのは1対のみ。通常全体への効果は未測定（T-921結果 `01a28957-6f5a-7e00-a1d7-285dbc74d66c`、`target/p312/audit.out`）。
- **#18の時間要因と残る候補。** [同じ選択の通常分割・個別表](#同じ対象別の時計)と[機能別件数・重いケース](#server機能と具体的なテストdの時計)、[#285の内部段階](followup-285.md)、[上の#310](#3102代表の処理と完了検出を分ける)を使う。Serviceの独立性を保った不変準備、Ticketの配置・接続照合、Journalの子起動・記録・回収、末尾の[MR DB準備とSubjektiv bind](followup-282.md)が候補。完了検出や固定待ちを先に削る根拠はない。[採用済みの他の反復比較](followup-279.md#採用済みの短縮と適用範囲秒)は各版の局所／通常全体を分ける。#313の通常時計は各分割まで。別走の個別・段階秒は割り当てないため、現行の並走下で個々の準備・処理・同期・回収が総wallに占める量や、外部負荷から分離した現行の省略効果は未確定。これは現行の失敗や保証の欠落を観測したという意味ではない。

### #313の再現・検算

**Bの再構成**：Aから、`crates/workspace-server/src/server/tests/external_grant_failure_tests.rs` の `grant_cleanup_fixture()` 内だけを次の差分にする。`with_source_workdir()` は内側で同じ `persistent_remote()` を使い、共有fixtureに渡す前にbindingをdropする。alias差し替え用の実Workdir、独立DB・署名・Runtime・Session、検査・回収、runner・選択は同じ。ローカルBのcommitがなくても、適用後にGitのtreeを上記Bの値と照合できる。

```diff
-    grant_cleanup_fixture_with_runtime(LaunchFixture::persistent_remote().await).await
+    let (source, binding) = LaunchFixture::with_source_workdir().await;
+    drop(binding);
+    grant_cleanup_fixture_with_runtime(source).await
```

**当時の条件**：Linux 7.3.8 x86_64、24論理CPU、rustc 1.99.1／Cargo 1.99.0／Deno 2.9.8、既定features、Server lib test opt=1・debug infoなし。同一Workdir・共通cache・通常隔離、Server各分割内1 thread。全走で `RUSTC_WRAPPER='' CARGO_INCREMENTAL=0 CARGO_BUILD_JOBS=4 CARGO_PROFILE_TEST_DEBUG=0 CARGO_PROFILE_TEST_STRIP=symbols CARGO_PROFILE_DEV_DEBUG=0 CARGO_NET_OFFLINE=true TMPDIR=$PWD/target/t`。外側準備は `env -u LD_LIBRARY_PATH cargo test --workspace --exclude yoi-e2e --no-run --message-format=json`、通常全選択は `env -u LD_LIBRARY_PATH deno task test --jobs 16`。直列の準備段階と並列本体・総wallを分け、初回doc準備を含む走は別記。外部buildの終了待ちを繰り返さず記録に残した。

**一次証拠**：T-921結果 `01a289a4-376b-7e21-a810-ebefa2ed8dc6` と専用Workdir `target/p313/`（生ログはGit非同梱）。`refs.env`・`restore-workdir.patch{,.sha256}`、`{A1,B1,A2}.prep.*`、`{A1,A1w,B1,B2,A2}.normal.{id,meta,load,out,err}`。各 `.normal.id` → `target/normal-tests/<run-id>/` の `summary.json`（`preparation`・`executionSeconds`・`wallSeconds`）、`inventory.json`、`build.stdout`、各 `.result.json` と元stdout/stderr。監視wall・exitは `.normal.meta`。`*.grants.tsv` にある13分割のstdoutで `Initialized empty Git repository` の出現行を数え、`executionSeconds ?? seconds` を合計する。末尾と本体の負荷標本は[下記のmtime式](#検算再現)で推定（元mtimeが必要）。#313の保存検算 `audit.cjs`／`audit.out` と `*.checks.json` はこれらへの索引。旧Bの一次参照は `target/p287/off.id` → 同じログ形式の `225-*.stdout`。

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
