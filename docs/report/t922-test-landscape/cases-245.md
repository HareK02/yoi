# T-921 #245：どの処理を短くできたか

**535行の準備だけをまとめ、16枠の代表群でTicket第3分割が平均27.870→12.832秒。全体短縮は未証明。** [変更前](time-now-245.md)はこの分割が最後だったが、近くに他群の終了もある。主な負荷は今もServer。実行順や12→16枠の効果を今回の差に含めない。

## 選定：ケースから処理へ

`b4615b0a7`（A）、通常feature、[前回と同じLinux・24論理・toolchain・環境・cache](cost243.md)、`target/p241/run` の有限timeout・隔離・ログ。Serverは `bash target/p243/part p245hot 104,58,48,57,40,38,29,11,96,56,103,5,8,47,121,1 - 16` と `diag245hot`。前者はstdoutで次の試験名までを25ms間隔で観測した概算、後者は一時的な `Instant` と `--nocapture`（`target/p245/markers.patch`、`target/measure/diag245hot/s*.stderr`）。各256成功。各ケースの秒数と内部秒数は別実行、同期・競合込み、差をマーカーの負荷とは断定しない。

|優先・検出点（sは1始まり）|軽い観測 秒|内部計測 秒・処置|
|---|---:|---|
|次の第一候補：s57 `unchanged_binding_authority_changed_before_effect_receipt_never_consumes_stale_key`|34.577|PeerとFixtureの生成26.893、親設定等と呼出し準備3.175、ゲート到達と権限変更1.128、照合・解放から応答0.704、結果検査・現権限再要求等0.769、明示終了0.036|
|同 s58 `unchanged_binding_authority_changed_before_invocation_receipt_denies_stale_insert`|32.110|同順27.156 / 1.320 / 1.146 / 0.330 / 0.328 / 0.036。各2経路×5条件。次は `server_plugin_runtime_binding_tests.rs:111–112` のどの生成が重いか分離。受理直前の変更・未消費・現権限での成功を保ち、異なる権限や永続状態の共用はしない|
|維持：s104 `rejected_publication_recovers_with_ordinary_git_and_verified_completion`|36.289|接続harness起動まで3.486、workdirとbranch等0.184、Subject・Ticket・割当・会話等4.586、送信と受理0.172。以後 `publication_wait` まで16.438、`coder_done` まで4.657、`body_result` まで3.069、残る検証等1.204。待ちには実処理が含まれ最終dropは未分離。公開拒否と手動復旧を通すため待ちの削除不可|
|未分類：s48 `backend_real_runtime_journal_release_and_next_body_persisted_startup` と `chat_public_receive_busy_messages_commit_before_next_model_input_and_idle_notify_activates`|24.520 / 23.956|JournalとChatだけで同じ分割の過半。旧[内部測定](time-old-245.md)を現行へ転用しない。永続化・解放・次の入力の順序が必要。次は通知投入と起動・回収を分ける|
|後回し：Runtime `profile_restore_prior_effects_from_pending_head_repair_survive_read_only_reprepare_failure`|単独0.457|別計測0.305のうちfixture 0.097、うちGit等0.009。破損headの復旧後の再失敗を残す。これだけのために共通生成を分岐させない|
|今回：Ticket `retirement_preserves_every_row_across_workspaces_without_turning_memos_into_authority`|単独5.231|別計測3.081のうち旧DB準備3.005、**うち535件投入2.745**、移行前読込0.002、移行0.031、検証・close 0.016、再open・再移行・照合0.015。末尾にあり、準備と検出処理を切り離せる|

単独は `target/p245/{Agit,Asolo,Mgit,Msolo}`、各1成功。`local.ts` と計測時の `mark.ts` は通常inventoryの同一binary・対象名・スレッド数・隔離を使用。計測buildは `cargo test --workspace --exclude yoi-e2e --lib --no-run --message-format=json` 327.818秒。計測差分は全撤去。

## 候補と反復

`7cd6b6b1c`（B）は `retire_orchestration_plans_tests.rs::old_database` で回答の確定後に始める旧計画の投入だけを一括確定。旧schema・実ファイル・全行・2 Workspace・未知種別・属性・履歴・再open後の非重複を保持。移行前に確定済みで、2件目の転記失敗による巻戻し・再試行も元の境界で検査。製品の移行や新規DBの作り方は変更していない。

`target/p245/{ticketA,ticketB}` は各通常buildの `ticket-dce1bb946ade0fb3` の退避（SHA-256先頭 `d7c4ad15ed02` / `fd8b6e2ba128`）。`target/p245/compare` と `bash target/p245/tail tailA1 ticketA` 等、A1 B1 B2 A2 A3 B3順、各列秒。新しい隔離先で結果再利用なし。AはBのcheckout上で旧binaryを明示。4本比較は各34成功×4本・内部2スレッド、第2対だけ投入順を反転。16本比較は同じ4本＋Standalone lib 6本＋Subjektiv lib 6本を同時投入、各527成功。通常の時間差つき投入そのものではない。

|対|535件単独|4本の第3分割 / 最長|16本の第3分割 / Ticket延べ / 群wall|
|---|---:|---:|---:|
|A1|5.211|6.370 / 6.370|30.429 / 52.095 / 30.605|
|B1|1.872|8.562 / 8.769|13.106 / 37.338 / 32.619|
|B2|0.382|7.838 / 8.760|13.031 / 36.390 / 29.706|
|A2|1.695|6.933 / 6.933|27.421 / 49.128 / 27.584|
|A3|1.724|5.057 / 5.057|25.760 / 47.513 / 27.059|
|B3|0.496|4.437 / 4.437|12.360 / 34.575 / 24.933|

単独・通常と同じ16枠の当該分割・Ticket延べは3対とも改善し採用。4本では2対悪化し、16本の群wallも2対悪化。遅い側が変わるため、この局所差だけでは全体を説明できない。通常全体での寄与は下記。別に[12→16枠](build-runner.md#239serverの準備と並列数)は以前の通常平均762.640→662.990秒、[過去の同並列の改善](time-old-245.md)や #234・236の所有照合の局所改善と足し算しない。

## 後発失敗と修理

- Bの通常2回目で `worker-runtime` s26 の `profile_restore_failure_settlement_write_retry_preserves_completed_cause_without_execution` が `ReconciliationRequired` の代わりに `RolledBack`。`b7a22146a` の検査は明示再送で単発の確定失敗を観測するが、`ceb01f6ea` の自律継続も同じ確定を進められる。`target/p245/race.patch` で解放後に同一操作の自律完了を先に待つと同じ失敗（`p245race.out`、101）。当日の競合順までは未記録。Aでは実再現なし、BのTicket変更はRuntimeの当該ソースを変えない。
- `413393d48`（C）は当該試験だけ既存 `test_pause_restore_continuation` で自律側を明示再試行まで止め、次の復旧前に解放。rename前後の失敗・完了原因・資源解放・実行1回・新規復旧と旧再送の検査はそのまま。自律完了を禁止する製品変更ではない。`bash target/p243/runtime p245fixed profile_restore_failure_settlement_write_retry autonomous_` で自律遅着失敗などの対照込み6成功。全競合順の網羅ではない。
- 付け外し初回は診断コピーの相対rootが `target/` を指し、JS起動4本とrestore隔離条件に関わる30本が失敗（246成功・34失敗、`target/target/p245/offS/`）。診断driverのrootを修正して再実行。通常runnerや隔離条件は変更しない。

## 受入条件ごとの到達

1. 主因と採用：上記と[現行群別表](time-now-245.md)。Serverの負荷が最大。今回の局所改善は通常経路に組込み、診断コードは含めない。
2. 反復・build：16枠と4枠は別表列。外側準備 `cargo test --workspace --exclude yoi-e2e --no-run --message-format=json` B 303.230秒、C 93.554秒、別に反例用lib build 93.395秒。直前の計測差分撤去や再リンク込み、fresh比較ではなく追加build差は特定不可。warm buildは下表。Aは前回の通常実行コード `5712419c8` を再利用（基点との差は報告のみ）。
3. 最終inventory：`env -u LD_LIBRARY_PATH deno task test --jobs 16`、通常上限2500秒。`target/normal-tests/2026-12-16T<UTC>*` の `inventory.json`、`summary.json` と各stdout/stderr、`target/p245full{1..4}.*`。秒。通常140 binary・429分割・8924名は前回と同じ。C完走でRust 8866/0/58 ignored、doc 13/0/21、Web unit 990・component 975・UX 29・tools 35成功、timeout・未到達なし。明示E2E等は対象外。

|版 UTC|build / 列挙 / doc準備|実行 / wall|Server延べ / Ticket第3|suite成功/失敗|
|---|---:|---:|---:|---:|
|A 14-01|0.850 / 0.732 / 0.727|614.204 / 616.579|8378.10 / 33.007|434/0|
|B 15-16|0.437 / 0.835 / 0.776|597.969 / 600.095|8201.60 / 13.782|434/0|
|B 15-26|0.883 / 0.715 / 0.742|598.537 / 600.948|8229.74 / 15.050|433/1|
|C 15-41|0.406 / 0.732 / 0.753|641.204 / 643.168|8803.73 / 17.133|434/0|

Cでは当該分割が15.874秒短い一方、wallは26.589秒長い。Server延べ増425.63秒を16で割ると26.60秒。負荷・競合・時間帯等の因果は未分類。追加のC 15-51はHost出力取得時に `replay_authority_unavailable`、141 PASS表示後の終端・summaryなし。中断として別記し、同じ実行を再発行していない。開始時16,275,988,480 bytes、前回最大増分約706MB、今回監視観測最大17,268,875,264 bytes。17.5GiBより手前の17,500,000,000 bytesで停止する監視を維持。容量停止の記録なし。

4. 故障検出と検証：上記2つのtest-only変更のみ。通常全体のほか `cargo check`、`cargo fmt --all -- --check`、`deno run --allow-read --allow-run=git tools/check-state-contract-names.ts` 成功。runner・依存・生成・移行・共有起動に変更なし。
5. 独立レビューと公開：当該sourceに対するMR上の判定と反映イベントで確認する。過去の承認は転用しない。
6. [旧49 suite・55行の意図、履歴、判断、担当](../t921-history55-20261216.md)の73名に[F01](f01-241.md)と[F33](stop243.md)の追加2名を加え、Bの2回とC完走で個別okを確認（`target/p245/{audit,names}.cjs`）。Bの後発1失敗は別。失われた旧入力・当時の失敗順、F33の旧409・D1や通知競合の当時の同因までは復元できない。現行の拒否・成功・再送を検出できることと、当時と同じ故障が再発しないことは別。別案件の未修理を成功として加算しない。
