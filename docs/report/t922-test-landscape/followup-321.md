# T-921 #319–321｜固定通常全件と Server 2代表の段階

## 固定通常全件（#319）

**`main:hare/develop` に反映済みの `21123d36bdeb5a9dec084e600af6721d5f3eac5f` / tree `9f1a749f0a2fdfcfe6d8d1da2999750b49400019` の準備済み通常走は601.128秒、588/588成功。** Linux x86_64・24論理CPU、rustc/Cargo 1.99.1/1.99.0、Deno 2.9.8、既定features、offline、Cargo 4 jobs、test debuginfo 0・strip symbols・incremental/wrapperなし。通常隔離・軽量記録で `env -u LD_LIBRARY_PATH deno task test --jobs 16`。metadata・外側build・列挙・doctest Cargo準備等の直列2.433秒、本体598.694秒（丸めあり）。実行物140/140 fresh、前置きの別buildなし。本体中の外部コンパイラ等は約3秒間隔198/198標本に存在。負荷の寄与は未分離。

Rust 8,931選択（8,873成功・58既存ignored）、doc 13成功・21既存ignored、Web unit/component・UX・tool 990/975/29/35成功。欠落・重複・非ignored未到達・失敗・runner timeout・取消0。旧55行の主担当・補足・追加境界は78/78。任意E2E、browser・描画目視、他OS/CIは未実行。#287 Bの引継ぎ失敗1件は原因不明の履歴。#317は現版の旧除外名による部分選択、#318は旧順の5件を同一processで確認した診断で、ともに成功したが旧並走条件までは再現していない。失敗を修理済みや成功へ移さず、通常全件の証拠は #319 に置く。

**一次資料**：T-921 結果 #319 `01a289f4-7568-7dd1-a268-2463902bc841`。計測Workdirの `target/p319/A2.normal.id` → `target/normal-tests/2026-12-18T16-07-18.754Z-39edc734-8e7c-4d66-94d6-45b6850b0692/`（`inventory.json`、`summary.json`、`*.result.json`、`.stdout/.stderr`、`build.stdout`）。`target/p319/` の `A2.normal.{meta,load}`、`timeline.json`、`legacy-coverage.json`、`audit.cjs` と命名検査結果を参照。ログはGit非同梱。以降の文書追記で通常全件を再実行したという意味ではない。

## 通常分割と個別表の対応（#320）

[全588タスク表](evidence-308/suites.tsv)と通常/個別計時Dの結果をログstemで結合。140実行物・583 Rust分割は完全名・選択順・コマンド・環境・引数が同じ（Dの個別時計オプションを除く）。[個別表](evidence-308/cases.tsv)のRust全8,931行（Server 2,452行）は、同じ分割の通常stdoutの名と状態、D stdoutの終端行・状態・個別秒に一致。残り5タスクはdoc/Web/UX/toolのsuite結果を照合。Dの基点 `09464f8bd` から #319 への追跡差は報告Markdown 2本とTSV 3本。計時と負荷は異なる。Serverの全307分割は混合で、通常の秒を機能へ割り当てない。

| #319の役割／log ID | 通常・推定開始→終了／経過秒 | Dの代表ケース（通常stdout行／D終端行、D秒） |
|---|---:|---|
| 全体最長 `126` Server第122/307 | 197.988→276.621／78.633 | `recovery_holds_stale_or_ambiguous_intents_without_blocking_independent_removal`（8/13、30.141）、Plugin/Service `embedded_pure_and_https_revoked_restore_refuses_warm_and_cold_saved_plan_without_controller`（6/9、23.629）、Journal `signed_journal_same_key_reactivation_denies_waiting_mutation_and_protected_read`（7/11、15.528） |
| Server終端 `307` 第303/307 | 495.728→545.078／49.350 | `old_job_removal_reconciles_exact_input_then_erases_copies_across_http_retry_and_restart`（22/26、37.837） |
| 全体終了次点 `464` `subjektiv/subjektiv` 第2/6 | 562.995→600.620／37.624 | `subject_grant_listing_is_scoped_retained_ordered_and_fails_on_overflow`（34/65、18.339） |
| 全体最後 `509` `merge-request/store` | 582.728→601.126／18.397 | `concurrent_open_serializes_the_conflict_snapshot_instead_of_upgrading_read_locks`（65/127、17.626） |

時刻は `.result.json` の保存時刻をsummaryに揃えた推定。Server libは延べ8,112.229枠秒（全9,476.213枠秒中）、推定2.470→545.078、runner終了まで残り56.050秒。`307` は `294`（476.460→540.672、64.212秒）より短いが遅く投入。末尾2分割は17.891秒重なり、`509`のみの残りは約0.506秒。いずれも削ればそのまま短縮する秒ではない。[#281別走](followup-282.md#281通常と同じ16枠での段階計時)のMR実DB準備14.480秒、Subjektivの実API 1,000 bind 15.358秒は次の比較候補の根拠であり、通常の経過やDの個別秒に代入しない。#320結果 `01a28a02-75a9-7a31-9350-06fe6c8e2194` と `target/p321/verify-normal.cjs`（`normal-check.json`）で全件と4行を再検算できる。Dは `target/p308/diag.id` が指す `target/normal-tests/` の別走。

## 代表2件の局所計時（#321）

**両ケースで保留走査や確認用assertだけを削る根拠はない。** 以下は固定基点のテストを変えず時計だけを付け、各1回、別processで直列実行した値。#319のcase秒、通常分割からの差引き、計装単体の費用、無競合時の値ではない。並行処理の内側の区間は外側に足さない。

### Journal `126`：保留と独立削除

[試験本体](../../../crates/workspace-server/src/server/tests/journal_removal_tests.rs#L1297)の `stale / ambiguous` の順、秒。各variant全体は **11.619 / 9.301**。準備 **4.517 / 3.602**（fixture・最初のBody **2.867 / 1.717**、次のBody作成・停止 **0.988 / 0.956**、intent等の準備 **0.638 / 0.906**、残る履歴seed **0.025 / 0.023**）。独立した保存状態と両方の負例は必要。最初に比較する準備の候補は不変の初期化だけで、Body/DBを共有して済ませない。

- **独立削除**：`recover` の保留判定・continuation投入 **1.8 / 2.3ms**、投入点→Host内処理入口 **0.15 / 0.10ms**。入口→continuation復帰 **2.271 / 1.143秒**。内側のhandoff **0.810 / 0.228秒**（freeze **0.083 / 0.011**、archive公開呼出 **0.337 / 0.088**、capture **0.0015 / 0.0015**、有限Job admission呼出 **0.013 / 0.006** 等）と、その後のソース処理を含む復帰まで **1.431 / 0.904秒**。後者の処理・commit・通知等は未分離。計時したwriter解放のgate取得は **11 / 7µs** で、保留走査やこのロック待ちを優先する理由はない。`recover` 呼出からregistry消失の試験観測までは **2.281 / 1.147秒**。continuation復帰から観測は **8.1 / 1.0ms** だが、catalog commitそのものからの遅延ではない。
- **記録・回収**：Job admission呼出の復帰はソース側continuationの復帰より **1.640 / 0.981秒**先。責務の時間窓は重なるが、最初の記録script観測はソース側復帰の **0.424 / 0.247秒後**。並行した実行量は未測定。最初→最後のscript要求観測（4回）は **2.647 / 2.349秒**、最後のscript応答生成直前→Worker cleanup入口 **0.499 / 0.730秒**。script内の同期観測区間は4回計 **31 / 42µs**（応答生成やTool往復は別）。呼出間の実処理・同期は分け切れず、固定待ちとは断定しない。cleanup入口→Job最終化Store復帰 **1.177 / 1.144秒**（Worker removal呼出 **0.966 / 0.954**、cleanup状態保存後のinput退役と最終化 **0.099 / 0.081** を含む）。最終化Store呼出/復帰で挟んだ全owner観測まで **74–84ms**。元の25ms poll単体の費用ではない。全owner観測後の記録/teardown assert **約7ms**、保留Workerへの最終assert **約3ms**。
- **差引きと判断**：test本体の2variantとscope落ち等 **0.017秒**を含め時計幅20.937秒、libtest **20.947秒**（外側残差 **0.011**）。観測した外側区間は加算で再構成できるが、async区間はCPU／待機の内訳まで分離したわけではない。次の有限比較は、ソース側retentionと記録Jobの起動・Tool往復・回収の固定費、または不変のfixture準備。正確なarchive/有限入力引継ぎ、保留の行・registry・session非変更、独立側の削除、記録完了とJob効果終了を維持する。poll・期限・負例を先に削らない。

### 旧Job `307`：元の照合とコピーの追加削除

[試験本体](../../../crates/workspace-server/src/server/tests/subject_deletion_tests.rs#L796)の六つの障害点を元の順で直列実行。以下は同じ6区間の合計（秒）。**最初のHTTPまでの準備11.539秒**には実API/一時DB **4.075**、origin作成 **1.478**、実Job開始 **2.106**、Stop呼出 **0.385**、旧効果の事前実行・障害注入等 **1.125**、その他seed・旧計画・状態読出し等 **2.368** を含む。**処理側**は最初のHTTP（意図した未完了を含む） **0.847**、DB再open **0.790**、faultを残した追加HTTP retry 2回 **2.189**、restart recovery **6.882**。完了応答・コピー等の確認・厳密な再送 **0.500**、保留の検査 **0.082**、境界の隙間 **0.034**、各variantの暗黙drop等 **0.125**。libtest **22.989秒**、時計幅22.988、外側残差 **0.001**。停止とdropの時計を完全なプロセス終了証明の代用にしない。

| 既存の故障点 | 最初のHTTPまで | fault中の追加retry | restart recovery全体 | うち旧操作のexecute呼出／追加purge呼出 |
|---|---:|---:|---:|---:|
| `planned` | 2.692 | — | 1.405 | 0.459 / 0.039 |
| `executing` | 1.696 | — | 1.357 | 0.424 / 0.034 |
| `failed` | 1.571 | — | 1.360 | 0.414 / 0.036 |
| `response_lost` | 2.098 | — | 2.314 | 0.025 / 0.037 |
| `catalog_failure` | 1.947 | 0.836 | 0.265 | 0.026 / 0.040 |
| `purge_ack_commit_failure` | 1.535 | 1.353 | 0.181 | 0.002 / 0.021 |

- **待ちと残差**：restart recovery呼出からresume入口まで（Host起動/queue/走査含む） **計0.018秒**、初期保存/fence準備 **0.021**、二つのWorkerをたどる処理 **6.704**、末尾のJob row/domain receipt更新 **0.135**、その他 **0.003**。Worker区間内訳はRuntime fence呼出 **1.353**、旧execute **1.350**（Host側の実行・保存を含む）、旧結果再読 **0.077**、追加purge呼出 **0.207**、照合receipt保存 **0.034**、内部残差 **3.682**。うち **3.673** は1件目のRuntime fence復帰から2件目のfence開始の間（`response_lost` だけで **1.437**）。この間の実処理・同期・回収を配賦していない。fault中retryとrestart回復はこの試験では直列で、内部の区間と二重加算しない。
- **優先と維持**：追加purgeの削除量やHTTP回数より、まず六つの初期化に再利用できる**不変の準備**と、`response_lost` の二つのfenceの間を有限比較する。残差はロック待ちともコピー削除とも未確定。独立DB、6つの保存境界、元のcanonical inputとArchive結果、別のpurge receipt、未完了/厳密な再試行・同一入力の完了再送、別Subject保持と物理コピーの検査は省かない。

### 条件・再現・一次資料

`target/p321/`（計測Workdir、非追跡）の `diagnostic.patch`（SHA-256 `881e7f8e0acdda4eeffecbe2621ffa085e1baec2d79757a36c4793a88ce6b289`）を隔離した #319基点に適用。ローカル診断 `a634eba4af04a3660709bde928eef01864fc3f1a` / tree `f09e3aeb9fe99c3a9573ee775b64f949aa392463` は6ファイルに時計だけ（既存のassert、入力、並び、隔離、期限は不変）。候補には含まない。`bash target/p321/build.sh` の `cargo test --workspace --exclude yoi-e2e --no-run --message-format=json`（#319同設定、4 jobs、成果物再利用、対象Server test libは再build）は **443.616秒**、exit 0、計測外。再現時は `build.sh` のローカルbranch/base確認と未作成の出力先を維持し、保存済み証拠を上書きしない。

`env -u LD_LIBRARY_PATH TMPDIR="$PWD/target/t" deno run --allow-all target/p321/local.ts target/p321/diagnostic` は #319 inventory の完全名・環境を使い、未変更runnerの隔離と180秒のprocess期限を再利用。`--exact --test-threads 1`・libtest JSON個別時計・`--nocapture`、Tokio 6/4 threadsは元のまま。両方1/1、exit 0・失敗/timeout/取消0（process **20.981 / 23.007秒**）。外部compiler等は約3秒間隔 **7/7・8/8** 標本で存在、load1 **4.86–5.20 / 4.63–4.86**。処理はソース・間隔ごとの時計であり、CPU/lock/負荷の因果・計装の純費用・全体短縮効果は未測定。`build.{meta,stdout,stderr}`、`binary.sha256`、`{journal,subject}.{invocation.json,load.json,result.json,stdout,stderr}` が一次資料。`node target/p321/verify-phases.cjs` で monotonic marker を再集計（`phases.json`）、`node target/p321/verify-normal.cjs` で通常とDの照合。テストの再実行は検算に不要。

## 固定IDと判断範囲

[テスト地図と固定ID](../../development/test-map.md#固定idチェックリスト)に対し、**RUST-L / RUNNER-L** は #319の通常選択・分割・ignored・結果の全件照合の範囲、**RUST-M / RUNNER-M** は通常の直列/並列、#308の別時計、#321の2ケース段階の範囲。**RUST-J / RUNNER-J** は下の比較候補・採否保留の根拠まで。任意選択・他環境や全機能の内訳を含まず、今回I/V/R/Pの改善を追加しない。

- **#17**：[旧8枠](time-old-245.md)と[#287の診断](followup-287.md)は別の証拠。旧1183.623秒の同run生ログがなく厳密な群別時系列は未復元、#287の一括除外は選択・投入・負荷差と失敗を含む。この固定版の群別on/off、直接費用と競合の因果は未確認。今回の局所値を旧→現行の差や群別短縮量に割り当てない。
- **#18**：Serverは上記の準備と未分離の実処理/回収、全体末尾を狙うなら既存の #281 証拠からMR/Subjektivの準備を**両方の終端を見て**比較する。現行通常でのケース別秒、同条件の保証付きA/B、再スケジュール込みの短縮は未証明。時間記入は採用判断ではない。
