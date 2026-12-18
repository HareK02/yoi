# T-921 #284｜最終版の通常時間からServer内の機能・試験へ辿る

**通常16枠の576.518秒のうち、本体574.206秒。** 延べ9,079.521枠秒の86.6%はServer libだが、最後に終わったのはMR store。通常ログには混合分割の個別秒がないため、同一選択でlibtestの時計を採った。診断のServer個別秒では Plugin/Service、Ticket/Assignment、Journal の3群が合計3,269.783秒（42.7%）。これは診断中のケース時間の和で、通常wallへの割振りでも、削除して短くなる秒数でもない。

## 通常成績：#282の無計装Bを再利用

最終版 `05b8b29180f3f7c57c3711e9358129cf06f31149` / tree `fc031725b7dbcd3e923a0c5c40b563623c472d12`（実 `main:hare/develop`）。#282実測B `b5c451f0958e31f22eaed0cce8ab4e3c22a07e88` からの差は報告Markdown 3件だけ。BとB-reverseは `env -u LD_LIBRARY_PATH deno task test --jobs 16`。Linux x86_64・24論理CPU、rustc 1.99.1、Deno 2.9.8、既定feature、隔離、準備済みcache。外側の準備は[#282の比較](followup-282.md)で別計上。本報告では通常走を追加しない。

|記録|wall / 本体（秒）|metadata / build / 列挙 / doc準備 / その他（秒）|本体の延べ枠秒 / 16枠の未占有相当秒¹|
|---|---:|---:|---:|
|通常B|576.518 / 574.206|0.038 / 0.838 / 0.693 / 0.712 / 0.032|9,079.521 / 6.736|
|通常B-reverse|577.875 / 575.546|0.038 / 0.853 / 0.691 / 0.713 / 0.035|9,094.420 / 7.145|
|個別時計の診断（別走）|584.261 / 581.902|0.034 / 0.854 / 0.728 / 0.713 / 0.030|8,934.637 / 23.487|

¹ `本体 − Σ(各suiteの経過、docは準備を除く)/16`。Bは107.770枠秒相当。末尾の空き、各task外の準備、書込み境界等を含み、全てを並べ替えで回収できるわけではない。開始終了推定は保存 `.result.json` と `summary.json` のmtime差およびrunner経過から復元し、dispatchの厳密な時計ではない。16枠はトップレベル上限。Server/Runtime/Workerのlibtestは1 thread、その他の大きい分割は2、残りは内部並列を維持。各ケース自身の非同期処理や子プロセス数は別。

|通常Bの対象|本数・延べ（枠秒）|runner起点の開始〜終了（秒）|
|---|---:|---:|
|Server lib|307 / 7,858.577|2.338–521.814|
|Runtime lib|28 / 426.710|483.621–548.248|
|Standalone lib|6 / 174.806|531.255–565.251|
|Worker lib|46 / 161.276|514.623–538.328|
|Subjektiv lib|6 / 155.946|543.980–576.349|
|Ticket lib|4 / 43.624|548.098–569.212|
|doc / Web unit / component / UX / tools|各1 / 22.279・9.157・8.516・4.740・13.989|doc準備後に並走。doc本体2.312–24.591|
|末尾Subjektiv第2（464）／MR store（509）|各1 / 32.349・16.351|544.000–576.349／560.166–576.517|

同群内の最初〜最後は、全分割が隙間なく同時に走った意味ではない。RuntimeとServerの期間は約38.193秒重なり、Server最終終了後も約54.7秒残る。末尾MRとSubjektiv第2は約16.183秒重なり、終了差は約0.168秒（B-reverseは約0.716秒）。他の時刻を固定すればMRだけ短くしてもSubjektivが残る。実際の再配置後の影響は測っていない。

### 通常の場所と、診断の個別例を同じ分割IDで引く

|ログ接頭辞・分割|通常Bの区間 / 分割秒|診断の分割秒と内訳例（同じ分割、別時刻）|
|---|---|---|
|126・Server第122（両走の最長分割）|193.931–279.723 / 85.792|80.656。Journal履歴引継ぎ30.487（13行）、Plugin復元21.003（9行）、署名Journal14.044（11行）、Job cleanup待機者2.625（7行）。8件中の4件。|
|268・Server第264|418.803–468.600 / 49.797|62.016。`stopped_coder_continues_on_another_worker_without_replacing_ticket_assignment` 52.226（21行）。個別時計が通常の分割全体を超える例で、別走の値を転記できない。|
|294・Server第290（両走ともServer最後）|462.370–521.814 / 59.444|56.787。`external_grant_resources_recover_deleted_unlinked_missing_and_remaining_targets` 44.975（7行）。|

## 個別秒の診断：同じ全選択と分割、report-timeだけ追加

Productと通常runnerは変更せず、固定版 `tools/test.ts` の一時複製で実行時のRust test commandにだけ `-Z unstable-options --format json --report-time` と `RUSTC_BOOTSTRAP=1` を追加した。失敗判定の時間閾値は追加していない。build・列挙・doc/Web/UX/toolsの引数、スケジューラ、隔離、既存timeoutsは通常のまま。起動順ヒントと分割名/選択名/コマンドはinventory照合、実行後は全caseの開始・終端・statusを通常B/B-reverseと突合した。実際のdispatch時刻は並走の結果として変わる。bootstrapはRustテストの子への継承があり得る。

全3走とも通常対象588タスク全て成功、140 binary・583 Rust分割、8,930選択名＝8,872成功＋同じ58既存ignored、doc 13成功＋21既存ignored、Web unit/component・UX・tools 990/975/29/35成功、旧失敗の現担当78/78。診断の8,872成功すべてに個別時計あり。Serverは2,451選択名、2,404成功＋47既存ignored（ignoredは時間なし、0秒観測扱いにしない）。全走で失敗・timeout・取消・未到達なし。明示E2E、browser、他OS/CIは未実施。

診断は外側のRust準備276.070秒、doc warm 20.316秒を除く（doc側のCargo準備0.710秒）。run中140バイナリfreshは**外側のbuild境界のみ**。診断では末尾が `api-macros/compile_fail`（529、552.704–584.260、31.557秒）、次が `agen/compile_fail`（528、551.282–578.964、27.683秒）。通常Bの同じ2本は1.191/1.004秒、B-reverseは1.290/1.156秒。診断のstderrで実際に内部の `Compiling` とCargo完了18.25/11.69秒を確認（通常Bは0.25/0.29秒）。**診断の末尾は通常の末尾ではない。** 内部buildが増えた事実はあるが、bootstrapが原因か、他のcache・負荷差かは固定対照なし。診断−通常のwall差をそのまま計装費にしない。外部標本は約2秒間隔で診断rustc 1/290・Server 0/290・外部Deno 290/290、1分load 4.00–29.62。通常Bのrustc/Server 0/286、外部Deno 286/286。標本は競合やCPU消費の直接測定でない。

### Serverの機能別参照表（診断のみ）

ケース所有の機能を、モジュールと名前のトークン優先順・特定module/名前の上書きで**一度だけ**割り当てた。Journalの中で動く子JobはJournal、後継Workerを扱う公開MR契約はMR/Review、Subject削除でJob試行を消す契約はSubject lifecycle。DriveとConfigの双方を検査する明示的な境界ケースは複合境界。汎用モジュールは規則が見当たらなければ未分類。名前による分類で、他機能の内部費用を抽出したものではない。競合候補は `cases.tsv` に別列で保持（複数規則に当たる1,077名、成功行の延べ4,800.179秒、主分類への加算禁止）。307分割すべてが複数の主分類を含む。表の分割数は出現数なので列合計は307にならない。ログ座標は診断の `<接頭辞>-*.stdout:行`、フルネームと全行は下記のTSV。

|主分類|成功＋既存ignored|ケース延べ秒|含まれる分割数|遅い具体例（秒、座標）|
|---|---:|---:|---:|---|
|Plugin/Service|253＋0|1146.472|252|`service_delegation_source_replaced_in_queue_denies_acquire_ack_and_disclosure` 45.038（191:9）、`service_runtime_same_key_aba_in_queue_never_revives_the_authenticated_old_binding` 41.883（203:14）|
|Ticket/Assignment|293＋3|1077.474|198|`ordinary_two_subjects_builtin_coders_edit_validate_save_evaluate_and_track` 39.296（260:26）、`retired_worker_assignment_rejects_missing_stale_cleared_or_reissued_delegation` 24.749（047:7）|
|Journal|137＋8|1045.837|126|`unnotified_multisession_multisegment_utf8_history_chains_bounded_jobs_without_gaps` 44.403（133:13）、`explicit_erasure_reclaims_over_100_historical_body_inputs_and_waits_for_delivered_copy_ack` 33.697（091:13）|
|Worker/Runtime/Session|381＋0|619.544|227|`session_runtime_reply_rechecks_policy_body_and_observation_before_delivering_data` 20.084（249:5）、`session_open_failure_causes_survive_registry_api_conversion_without_raw_diagnostics` 18.151（005:87）|
|Chat/Messaging|70＋10|446.618|76|`reassignment_during_private_chat_result_evaluation_refuses_old_report_as_execution_authority` 26.460（045:36）、`restricted_chat_records_involvement_connects_and_submits_work_before_saved_result_publication` 26.034（047:26）|
|Config/Profile|167＋0|423.185|128|`missing_empty_excluded_and_revoked_config_defaults_survive_reopen_without_merging` 18.924（100:3）、`workspace_config_actual_remote_and_embedded_clients_use_authenticated_workspace_request_scope` 15.866（124:30）|
|Auth/Admission|179＋0|401.120|133|`policy_mutation_before_reserve_after_bind_and_before_dispatch_excludes_initial_input` 21.967（184:11）、`revocation_then_regrant_without_intermediate_use_never_revives_old_core_grants` 21.065（095:11）|
|Workdir/Repository|238＋2|377.099|166|`handler_terminal_command_overflow_then_worker_removal_has_no_cumulative_runtime_use` 22.466（305:28）、`handler_terminal_command_overflow_then_detach_has_no_cumulative_runtime_use` 22.195（304:18）|
|MR/Review|51＋1|376.811|49|`stopped_coder_continues_on_another_worker_without_replacing_ticket_assignment` 52.226（268:21）、`ordinary_coder_integrates_conflicting_target_and_reviews_changed_source_before_auto_publication` 37.204（263:21）|
|Subject Body|36＋0|350.542|36|`subject_successor_keeps_children_after_old_parent_public_cleanup_refusal` 24.877（221:16）、`subject_embedded_successor_preserves_direct_child_management_and_rejects_old_foreign_revoked` 24.254（217:11）|
|Job|154＋0|315.895|124|`signed_job_host_policy_origin_and_attempt_fences_stop_frozen_input_model_supply` 44.345（243:11）、`backend_job_executing_cleanup_restart_fences_original_writers_at_each_cut` 13.179（110:7）|
|Store/Infrastructure|131＋0|233.574|115|`retained_server_inputs_apply_only_the_missing_tail_and_reopen_without_new_receipts` 15.865（158:17）、`retained_and_current_open_refuse_weakened_guards_without_repair` 13.323（157:22）|
|Memory|47＋22|195.611|53|`signed_memory_receipt_read_does_not_return_protected_dto_after_rotation` 9.887（160:16）、`signed_memory_embedded_rotation_fences_original_binding` 8.892（157:16）|
|Drive|52＋1|192.564|53|`omitted_discovery_limits_use_backend_maximum_pages_in_tools_and_native_wip` 15.666（033:20）、`relocate_keeps_stable_identity_and_recreation_never_revives_deleted_reference` 7.275（034:20）|
|External grant|48＋0|182.481|48|`external_grant_resources_recover_deleted_unlinked_missing_and_remaining_targets` 44.975（294:7）、`legacy_completed_cleanup_observes_resources_without_runtime_dispatch` 19.985（295:12）|
|Subject lifecycle|54＋0|152.342|53|`old_job_removal_reconciles_exact_input_then_erases_copies_across_http_retry_and_restart` 36.445（306:11）、`partially_erased_job_child_reconciles_runtime_and_backend_success_across_retry` 18.214（307:26）|
|未分類|112＋0|104.830|95|`public_subject_create_operation_rejects_changed_connection` 4.633（252:14）、`close_and_reopen_api_preserves_responsibility_but_requires_fresh_routing_identity` 4.338（163:7）|
|複合境界|1＋0|8.598|1|`drive_and_config_preflight_keep_live_authority_owned_and_report_overload_as_availability` 8.598（231:5）|
|**計（重複なし）**|**2404＋47**|**7650.596**|**307**|診断Server runner延べは別に7,658.817枠秒。|

Serverのrunner延べ **7,658.817** − 個別時計 **7,650.596** ＝ **8.221枠秒**の残差。うち libtest suite 時計7,652.365との間が1.769（ハーネス内）、runnerとの差6.451（起動・出力・回収等を含む外側）。機能へ配賦しない。これは診断内の直列分割同士の差で、通常Bとの199.760枠秒差や、全体wallの未占有相当秒とは別。未分類112件・104.830秒は個別時計があるが機能が未特定で、残差に入れない。

### Server外で取得できた個別時計

全Rustのタイミングは同じ `cases.tsv` でtarget・フルケース名ごとに検索可。下は通常のtarget延べと診断のケースを区別した参照。診断でも非直列targetはケース同士が重なり、ケース合計がsuite経過を超える。例：MR storeの診断17.286枠秒にケース延べ170.052秒。Web/UX/toolsとdocはsuite時間と成績まで、Rustの個別時計と同一指標にしない。

|target|通常B／診断のrunner延べ（枠秒）|診断の遅いケース（秒）|
|---|---:|---|
|Runtime lib|426.710／416.824|`runtime_reopen_isolates_unreadable_spawned_child_and_preserves_parent_and_sibling` 17.312|
|Standalone lib|174.806／158.225|`explicit_erase_retires_every_historical_body_across_job_history_pages` 11.582|
|Worker lib|161.276／154.525|`consumer_identity_uses_host_entry_not_provider_call_or_live_batch` 8.006|
|Subjektiv lib|155.946／140.548|`subject_grant_listing_is_scoped_retained_ordered_and_fails_on_overflow` 16.830|
|Ticket lib|43.624／40.843|`ticket_list_tool_default_and_max_limits_are_bounded` 9.035|
|MR store|16.351／17.286|`concurrent_open_serializes_the_conflict_snapshot_instead_of_upgrading_read_locks` 17.280|
|Workspace Drive lib|11.979／11.874|`interrupted_full_permission_and_sync_failed_uploads_do_not_publish_metadata_or_receipt` 9.615|
|FeatureStorage lib|9.093／9.619|`review_r1_interrupted_copy_keeps_exact_source_and_blocks_competing_or_erased_source_reuse` 9.611|

## 何を優先するか：ケース時間と内部測定を混ぜない

|優先・対象|確認済み要因（各リンク先の別走・別条件）|次に比較するなら／変えない検出|
|---|---|---|
|先に見る：多数分割で反復するServer準備|通常Bの占有86.6%。外部grantは[#281](followup-282.md)で51.143秒中fixture 47.039、Worker lockは15条件計216µs。#282の別の部分診断はfixture 32.622秒中、DB open 9.505・API初期化13.174・追加Git/Workdir 2.231・Worker生成4.057。無計装の順逆4組で第290が1.512–8.252秒短縮したのは追加Git省略の採用範囲。|回収待ちではなく、反復で観測対象でない準備が先。実署名・独立DB/世代・alias差替えの実sessionを残す。通常全体差1.697/4.125秒は2組の観測で、後続の全体短縮量を予測しない。既存DB案は再比較しない。|
|上位3群の共通候補：Plugin/Service、Ticket/MR・Assignment、Journal|診断でケース時間と頻度を確定。Serviceは[既存の不変梱包再利用](service-255.md)の16枠3件計152.067→147.819／156.021→143.219秒、混合wallは反転。これは今回の上位2件の内部秒ではない。`stopped_coder_continues…` は実接続・停止・後継への移行・公開までを持つが段階秒は今回未分解。|次の候補選定では共有準備か個別検査かを先に区別。queue中の失効、実署名、レビュー/公開の証拠とWorker割当は削らない。上位3群や第264の全ケースを掘り直す必要はない。|
|JournalとJob：第122および回復|[第122の隔離段階計時](followup-273.md)は3 prefix側の第2/3子のみ。dispatch→初回script 0.928–1.670秒、初回返答→最後2.555–3.247秒、最後→cleanup入口0.576–0.826秒、Host最終確認まで1.171–3.010秒。確定後の試験側検出2–4msで25ms poll短縮の根拠なし。[別の付け外し・入力調整](time-old-245.md)はJournal release単独ABAB 62.193→42.354／60.341→42.832秒。[#275](followup-275.md)はJobの投影と実行所有者、終了・回収の境界を直したもので、短縮の根拠にしない。|子起動/終了と次のHost観測の分離は必要なら代表だけ。Jobの署名・現ポリシー・試行世代と終了証明、Journal複数Session/チャンク・原文・位置・重複排除・回収は維持。Job最大44.345秒の内部準備対実行の割合は未測定。|
|Drive：境界を保つ|15.666秒の最大例は新規fixture、実Drive ownerで201行＋blob/receiptを投入し、署名付きtool/WIPの既定page境界を読む（`worker_drive_tests.rs::omitted_discovery_limits…`）。診断の時計は全体のみ、投入fsyncと読み出し秒は未分離。Drive+Config拒否試験は8.598秒を複合へ。|page境界201を削らない。必要ならこの1例で投入と読取を先に切る。Drive libとServer Driveは別target。個別時計から製品Drive処理の速度を断定しない。|
|末尾は2本をまとめて評価|[#281](followup-282.md)の別診断：MR store競合15.796秒中、20回の実DB fixture 14.480秒（barrier退出→遅い呼出完了1.254秒はjoin内）。Subjektiv 16.476秒中1,000回のbind 15.358秒、列挙境界検査は計0.013秒。通常Bでもほぼ同時終了。|barrier・join・境界検査より必要な事前状態の費用を限定して見る。20反復と独立2接続、1成功／1 Conflict、上限+1と失効履歴・他Subject/Workspace拒否は維持。FeatureStorage等が別に残るので片方のみの短縮を全体に転用しない。|
|内部buildの限界|#284診断で2本のtrybuildの内部再compileを捕捉。通常Bでは末尾を決めない。その他のguest／Wasmtime／schema生成の構造は[共有コスト](shared-cost-map.md)、別々の実測と採否は[時間分析](followup-279.md)へ。|同一の内部cache/profileでないと通常全体の悪化原因にはできない。今回実行の全内部build費用・CPU/lock待ちは未分離。|

### 既存の付け外しで分かったこと（最終版での再実験ではない）

- [旧8枠](time-old-245.md)の同候補では full 1,113.267 → Serverなし144.793 → Serverのみ1,000.409 → full 1,100.093秒。Serverを外すとTicketが約16分早く投入されても、その処理の差は約1秒。旧走には失敗到達の差もある。
- [別版#245・16枠](time-now-245.md)では全選択on 616.373、Server libなし96.589（−519.783）、Runtime libなし582.674秒（−33.699）。Server除外時、残存群の延べは**+72.858枠秒**で、全群が速くなったわけではない。Runtime除外時のServer延べ減の大半は通常のRuntime開始**前**に終わる分割で、直接の重なり解消とは断定できない。投入時刻とそのsuiteの処理秒を分ける。除外は診断のみ。
- 今回の時系列はその読み方を最終版Bに適用したもの。現版で機能ごとのon/offを追加していない。混合分割での選択変更は条件も変えるので、個別時計の単純な差引きを代用しない。

## 既存チェックリストから見た到達点

C-3 #1013/#1016の完了条件は T-921 #17–18（付け外し、要因・優先度）と #284（最終版の機能/ケース帰属）に保存された要求に対応。C-3原スレッドを直接照合した証拠ではない。下表は[固定64段階と24問](README.md)への追加根拠。初回snapshotや完了数は付け替えない。

|既存ID|ここから確認できること|残件・非主張|
|---|---|---|
|RUST-X1 / RUNNER-X1|固定版相当の通常選択の全8,930名のstatusと全583 Rust分割、個別診断と対応。Server 307分割を全て突合。|別feature/任意テスト、他OS/CIは含まない。|
|RUST-X2/X4 / RUNNER-X2|Server機能・ケースの延べと通常wall/開始終了/重なり。代表の準備・実行・待機・回収は#279–282等へ。旧版on/off結果は別枠。|全ケースの内部秒、112件の機能帰属、複合契約内部の配分、現版の機能別on/off因果は未測定。|
|RUST-X3 / RUNNER-X3|通常/診断の終端、結果不一致・未到達なし。回復・Stopと古い失敗は[旧55行と後発](failures-279.md)・[#275](followup-275.md)に対応。|旧55行のうち16行は当時の原因・順序の証拠不足。通常成功をその原因解明へ付け替えない。全異常終了の子回収を新たに証明しない。|
|BUILD-X1–3 / DOC-X1–2|外側build・列挙・doc準備と本体、診断のtrybuild内部再compileを区別。|内部build・生成・cache/lock全内訳、doc例ごとのcompile/実行は未測定。|
|WEB-X1–3 / UX-X1–3 / TOOL-X1–2 / E2E-X1–4|通常4タスクの選択と成功、明示E2E/browserとの境界。|JS個別時計、UI目視、任意E2E、外部CIは今回の計測/変更なし。|

今回の作業は資料作成・診断のみ。#282の既公開変更と独立承認は再操作せず、最終版の保証やTicket全体の完了をこの資料だけで宣言しない。

## 再現・証拠の位置

専用作業域の `target/p284/`：`B-normal-timeline.out` / `B-reverse-timeline.out` / `diag-timeline.out` を別々に保持。`tasks.tsv` は588行の同一ログIDに通常2走と診断の区間・残差（直列のみ）・機能件数を結合。`cases.tsv` は8,930行でtarget/分割/ログ行/成否/診断実測秒/機能規則を検索できる。`diag.id` と `target/p282/B-{normal,reverse}.id` → `target/normal-tests/<id>/` に元の `inventory.json`、`summary.json`、`.result.json`・stdout/stderr。`analyze.cjs` と `classify.cjs` が結合・分類・照合を再現。`capture.sha256` と `*.meta/.load` に実ファイル、環境・標本を保持。測定のmtimeは同じ作業域の原本または保存した `result-mtime.tsv` を使う。

隔離作業域で上の固定版をcheckout。同じ条件は `measure.sh` の既定feature/準備設定（`RUSTC_WRAPPER='' CARGO_INCREMENTAL=0 CARGO_BUILD_JOBS=8 CARGO_PROFILE_TEST_DEBUG=0 CARGO_PROFILE_TEST_STRIP=symbols CARGO_PROFILE_DEV_DEBUG=0 CARGO_NET_OFFLINE=true TMPDIR=$PWD/target/t`）。`*.meta` に実コマンドがある。`runner.patch` は一時複製との差、`runner.ts` は診断用の実体で、報告候補に含まれない。ログを上書きせず別ラベルで次を行う。

```sh
bash target/p284/measure.sh repro-build 1500 env -u LD_LIBRARY_PATH cargo test --workspace --exclude yoi-e2e --no-run --message-format=json
bash target/p284/measure.sh repro-doc 2050 env -u LD_LIBRARY_PATH deno run --cached-only --allow-read --allow-write=target --allow-run --allow-env --allow-sys=uid target/p284/doc.ts repro-doc-logs
# 既存ファイルのないことを確認して一時配置。ルート判定のため tools/ 直下。
test ! -e tools/test-p284.ts && cp target/p284/runner.ts tools/test-p284.ts
bash target/p284/measure.sh repro-diag 2200 env -u LD_LIBRARY_PATH deno run --cached-only --allow-read --allow-write=target --allow-run --allow-env --allow-sys=uid tools/test-p284.ts --jobs 16
rm tools/test-p284.ts
# 保存した元の3走を再解析する場合
node target/p284/analyze.cjs
```
