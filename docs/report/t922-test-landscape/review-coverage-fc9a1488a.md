# T-921 #239：通常145対象の効率判断（2026-12-16）

**`fc9a1488a` では全体を判断できた対象が93/145（64.14%）、部分9、未確認43。残りは52対象。** [全145 IDの根拠表](inventory/review-coverage-fc9a1488a.json)の `rows` が各判断、`remaining.P` と `remaining.U` が残件の完全なID一覧。本文の番号は `rows[].n` であり、shard番号・旧失敗番号ではない。

| 由来 | 今回の扱い | R | P | U |
|---|---|---:|---:|---:|
| [BRまでの旧143対象](develop-integration-bi.md)のR83 | 差分照合で81を再利用。52・67は変更箇所を再判定 | 83 | 0 | 0 |
| 旧P9 | 有効なのは局所の判断のみ。変更のあった接続は再確認対象 | 0 | 9 | 0 |
| 旧U51 | agenの8対象を新たに精査。選択名0の7対象も分母に残す | 8 | 0 | 43 |
| 追加2 | 生成物の照合と通知診断を新たに精査 | 2 | 0 | 0 |

Rはテストの書き方について、対象全体の故障検出、必要な接続、準備・入力・待ち・重複を評価できたことを指す。**新たな全体判断は10対象（選択名48）**。Rの内訳は変更不要68、改善候補あり23、既採用1、速度より判定補強が先のもの1。弱い検査を発見した場合も、その対象を調べ終えたことと保証が十分なことを分けた。Pは部分判断、Uは対象全体の判断を支える証拠がないもの。実行の成否、時間の説明率、独立レビューや反映の有無とは異なる。今回の新規実装・実測はない。

## 母数を固定した方法

- 判定対象は `fc9a1488a0277b14beafcd90dab73504b03c5266`。所属は[06:40:35の通常実行](rust.md)（`e92ba4235`、Linux、jobs 12）の保存資料を再照合した。`git diff --name-only e92ba4235 fc9a1488a` はこの報告群の `README.md` と `rust.md` だけ。旧表の04:56実行から件数や成否を移していない。
- `inventory.json` の `binary` と `build.stdout` の `executable` を一対一に結び、`package_id` とtarget名・kind・入口パスを `metadata.stdout` と照合。`package/target[kind]`（複数kindは `+`）を復元し、Git上の入口も確認した。`yoi/yoi[bin]` と `yoi/yoi[lib]` は別。IDの重複はなく、各binary内の `selectedNames` に重複なし。140 binary、選択名8,922（ignoredを含む）。各shardの添字対と `summary.json` の `inventoryRef`・名前が一対一で429。残る5件は `tools/test.ts` のdoc・Web 2・UX・tool。**434実行単位 ≠ 145論理対象**。`membership` にrun識別子と4資料のSHA-256を記録した。ローカル原資料の同梱・別環境での参照可能性は前提にしない。
- [旧表](inventory/review-coverage-bi.json)の `rows` にBM→BO（postsの処置更新を含む）→BP→BQ→BRを完全一致IDで適用すると83/9/51。上記の復元集合と突き合わせると欠落0、追加は144・145のみ。旧表の `inventoryCrosswalk` にある追加時のUは「判定前」。今回の `previousStatus: null` は旧143行にないという意味。旧表を更新せず新旧を比較できるようにした。

## 再利用の境界

`compare` は判断の比較元（完全なcommitは `comparisonSources`）。BI `5e4b4510b`、BM `044475ae5`、BO `081e41bc3`、BP `787baad6b`、BQ `df5d131e8` のうち当該行を評価した版を使った。BRの8・11は判断基点 `6b555d28b` と記録版 `bb5634923` の両方、67はBMからの差とBO実装後を確認した。新設は導入時CT `ebab75a1d`、N `17ff8cebf` と比較。各版から `git diff --name-only <比較元> fc9a1488a` で変更範囲を取り、`git show fc9a1488a:<path>` と個別差分を照合した。旧行に入口SHA-256のある78件と、BI再利用5件に挙がる17ファイル分は固定版と一致する。**入口だけでは67の変更は検出できない。**

`testAndHelpers` は入口・内部試験・主要な補助やfixtureの差分。`同一` はこの範囲に限る。`srcDelta` は保存metadataのworkspace内依存を起点自身からたどり、`src/` に差分のあるpackageを列挙したもの。起点ではdev辺も含め、下流のdev辺を除外。任意依存・条件・test専用moduleを絞らないので実際の呼出しより広い。空でもmanifest・生成物・共有設定が同一とは限らない。次の共通確認と各行の `reason` を併せて判断する。再利用81件のうちRust 53件はこの集合が空、27件は差分あり、残り1件はtools。差分があっても必要な接続・検出する故障・準備を減らせる条件が変わらない場合だけ旧判断を使った。再利用は全本文の新規精査でも、過去の成功・所要時間の再認定でもない。

| 差分の種類 | 判断への影響 |
|---|---|
| 共通初期化、仕様・入力 | BI以降、通常runner `tools/test.ts`、root manifest、テスト設計・検証規則、`docs/report` 外の `docs/` に差なし。Cargo.lockの差はWorkerのfeature-storage、config-sourceのtempfileという既存packageへのdev辺追加のみ（BR基点以降は後者のみ）。通常feature宣言変更なし。共有の `tests/support/` で変わったのは `notice_checkpoint.rs` の追加だけで、13の `restore_environment.rs` は不変。E2E manifestは通常選択外。外側のbuild費・依存解決の実時間は引き継がない。 |
| 生成物・prompt | `config-source/README.md`・生成先・Web taskの変更は52/144とdoc・Webで扱う。`openapi/feature-permissions-api.json` の認可型追加と114の `feature-permissions.generated.ts` は別。93/99のwire・graph、30/37/38/40の実canonical生成、114の保存TS照合はいずれも必要。内部memory用prompt変更は19で実効catalogへ入力する文面の差。121のprofile importグラフやWIT、guest素材は変わらない。 |
| Worker、Runtime、Server | Checkout拒否、Ticketのtyped認可、Controllerの通知stage順と内部Workerの追随、Runtime復旧試験、Serverの接続/回収・DB準備が変化。1–3・7・9・12・13には全体判断を置かない。8/10/11はHostの永続化・選択・子の実回収そのものが必要で、通知順修理はEOF/回収の候補を消さない。16–20/27/32/110は各行の直接Worker・独自登録・保存状態・投影・構文検査と変更経路を区別。115は起動時の設定拒否・再作成禁止のまま。 |
| 所有DB | `feature-storage/src/lib.rs` のconsumer前後と `owner.rs` の `ConsumerCheck::verify` は接続を再利用してもファイル同一性・fence・削除・bindingを再確認する。89/92では実ファイル、再接続、失効、別DB/同一内容の物理コピー、commit/rollback中のleaseを省けない。21–23の試験用Owner/guestやAPIの型比較にはこの実DB準備を課さない。94のlib全体には広げない。 |
| 変更前の評価を分割した52 | `config-source/src/lib.rs` から4つの `#[ts(export)]` と手書きexport試験・専用importが消えた。旧60から5を外した55選択名。残存する構文・評価・診断の本文と実schema入力に変更なし。`actual_profile_schema()` をbuiltinごとに作る反復は残る。旧「生成先へ直接書込」の指摘はそのまま残さず144で判断。 |
| 変更後の処置に置き換えた67 | `ticket/tests/posts/content_changes.rs` のverifier専用11破損だけが対象。FK有効の独立インメモリSQLiteへmigrateし、正常確認、置換箇所/更新行数の確認、破損後のverifyとmigrateの拒否を残す。残りの編集・保存・rollbackは実Fixtureのまま。`787baad6b` 以後このtest配下に差がなく、C1は既採用。新規Rにも未実装候補にも重ねない。 |

## 追加した2対象の精査

### 144 `config-source/typescript_contract[test]`（4名）

**実生成と比較の接続は残し、正常な基準出力の重複生成だけを候補にする。** `crates/config-source/README.md:19–21` の「明示生成のみが追跡先を更新する」という分担に対し、`crates/config-source/tests/typescript_contract.rs` は明示生成コマンドと同じ `examples/support/typescript.rs` を使う。`generated()` は一時領域でts-rsの依存を含めてexportし、Webの `deno.json` で `deno fmt` を起動、ファイル名→バイト列を読み戻す。`check` は欠落・余分・内容差を分ける。通常試験ではWebの保存先は読取だけ。明示生成の書込責務と異なる。

- 8行目の本物の保存先との比較は、固定文字列だけでは検出できないRust側の型変更や生成漏れを拾う。14行目からは別ディレクトリで正常→欠落→修復→余分→除去、リテラル内空白差、実際に型を変えた `VirtualPath` の再exportと不一致を確認。単純な空白除去や更新後の自己比較は不可。
- 87行目は構文不正に対する実formatterの失敗伝播。103行目は独立に二度生成して同じ出力先へ書き、再読バイトを比較する。同じバイト列を再度書き込まないことまでは証明しない。
- **239-TS**：全経路を通ると `generated()` は1＋1＋0＋2回、変更型と不正入力の直接 `format` を含めformatter起動は計6回。先頭2件に限り同じbinary内の不変な正常出力を一度作る案なら1回減らせる。比較結果、失敗、書込先は共有せず、独立再生成2回を維持する。別processなら共有できず、単独実行・並行実行の双方で負例と効果の再確認が必要。06:40の対象全体0.939秒はformatter単独の時間ではない。

### 145 `protocol/notice_checkpoint[test]`（8名）

**変更不要。** 導入後に共通化された `tests/support/notice_checkpoint.rs` を `crates/protocol/tests/notice_checkpoint.rs` とServerの `crates/workspace-server/src/server/tests/subject_ticket_mr_connected_tests.rs:2070` が使う。後者は保存snapshotを待ち、元の `delivered` を参照で診断へ渡してから、その元の結果をassertする。試験側はsnapshot読取と出力先だけを置換し、待機・DB・プロセスを持ち込まない。

- 70/83行目：成功時は読取も出力も禁止。失敗時は遅着有無の両方で2役を順に読み、秘匿した1行だけを出し、元の失敗を覆さない。遅着を実時間sleepで作る必要はない。
- 147/175/202行目：rawの真・偽・不明と表示側を区別し、別種entryや他通知は除外。診断には片側一致も含む。19件中16件まで保持しつつ総数と許可fieldを検査。上限内に縮められない。
- 221/267/290行目：読取不能と不正IDを区別し、17件目の不正、役順・受信者重複・別通知混入を拒否。配信判定は**同じ保存済み通知でrawと表示の両方**が一致する場合だけ。別entryに分かれた一致は不可。診断と判定を統合しない。実配送・永続化・モデル処理の成功はこの8名からは分からない。

## 旧Uから精査したagenの8対象

**4つの録画読取、Engineへの受渡し、履歴の再投影、マクロ展開と型制約は別の故障を拾う。** `crates/agen/tests/` の以下8入口（36名）、`common/mod.rs`、録画の構成、UIの入力/期待診断、対応する実装を照合した。実サービスとの通信を確認する範囲ではない。41のlibや53の並列実行全体には広げない。

### 103–106 各4名：同じhelperでも入力と保証は異なる

`common/mod.rs:90–` は先頭のmetadataを飛ばし、各行の `data` から型付きEventを復元する。保存物は生のHTTP/SSEでなく変換後の列。`src/timeline/timeline.rs:502` でStart/Delta/Stopを実際に振り分け、試験用handlerがStopで文字列を取り出す。変換済みの固定文字列を直接渡すだけではこの接続を失う。

| 番号・対象（`agen/` 以下、いずれも `[test]`） | 固定版 `tests/fixtures` の差と残す理由 |
|---|---|
| 103 `anthropic_fixtures` | 3本。通常textのほかToolUseを含む15イベント、Usageが複数。Engine側の個別読取は全録画の復号検査にならない。 |
| 104 `gemini_fixtures` | 3本。longは33イベント中16がUsage、simpleは5イベント。ToolUseも別。最後のUsageだけを見ても途中の列を捨てられない。 |
| 105 `ollama_fixtures` | 3本。longは901イベント、toolはBlockStopなし。長い分割と終端の違いを短い正常列だけで代表させない。 |
| 106 `openai_fixtures` | 4本。longは537イベント。toolと数値名の録画はBlockStopなし。全件読取と代表textの処理を分ける。 |

**239-観測**：4関数の失敗条件は名前より狭い。`assert_events_deserialize` だけが空集合を拒否し、全録画で非空・復号とDebug整形を通す。`assert_event_sequence` は代表1本でtext deltaと非ToolUse時のtext stopを要求するが、順序全体やstart必須ではない。`assert_usage_tokens` は有効な最後のUsageを持つ1本で戻り、なくても警告だけ。`assert_timeline_integration` も回収できたときだけ先頭の非空を要求する。欠落時も常に検出するとはいえない。録画ごとの必須条件を決めないまま重複と見なして削らない。

**239-JSONL**：各関数が独立に列挙・復号し、sequenceとtimelineは未整列の列からパスに `text` を含む最初の1本（なければ先頭）を選ぶ。複数のtext候補では同じ入力の保証もない。全件復号を残し、対象ファイルを明示して両方の観測を固定した上で、同一binary内の不変Event列だけを一度読んで使う余地がある。実dispatch、handler、可変buffer、assertは毎回独立。入力固定で従来通り得るべき長短の経路を落とさないことが前提。06:40の各対象は約0.005–0.015秒で、共有による常駐量増や個別実行時の余分な読取に見合う短縮は未確認。優先度は低い。

### 88 `agen/engine_fixtures[test]`（6名）

**239-Engine：準備を削る前に、実行しても検出できない失敗を分ける。** `MockLlmClient` はリクエストを記録し、応答列を順に返し、枯渇時はエラーを返す。録画からの非空確認と直接渡した3イベントの件数はhelper自体の対照。単純textの録画と手製の分割textは実 `Engine::run` の `Finished` を見るが本文一致までは見ない。別の `ToolCallCollector` 試験は実Timelineで分割したJSONから1件のID・名前・引数が復元されることを確認する。これはEngineからの実ツール起動回数の証明ではない。

- `engine_fixtures.rs:87,127,153` の録画3本は固定版に存在するが、欠けると早期returnする。欠損時に失敗させるか、任意入力として明示するかは別判断。登録やokだけでは分からない。
- `test_engine_tool_call` の録画は `get_weather` のToolUseを含む。`src/engine.rs:2910` 以降の収集・履歴追加から実行へ進む境界に対し、試験は戻り値を捨て、counterも表示のみ。コメントと違いこの試験にturn上限の設定はなく、生成時は `max_turns: None`。0回/重複呼出しの検出と応答枯渇時の扱いを明確にし、必要な後続応答と終端を定めるのが先。上限で単に打ち切る案や、未観測の再試行時間を節約扱いする案は採らない。

### その他の3対象

| 番号・完全ID | 全体判断（変更不要） |
|---|---|
| 86 `agen/reasoning_round_trip_test[test]`（4名） | `reasoning_block` の短いStart/Delta/Stop列から `engine.rs:1394` の `build_assistant_items` を経て、署名、summary・暗号文・ID、textを先に受けたときの保存順を確認。復元例は `build_request` の履歴投影後をCapturingClientで観測する逆方向の検査。実DBや実モデルを足さず、独立した履歴を残す。 |
| 97 `agen/tool_macro_test[test]`（9名） | `crates/agen-macros/src/lib.rs` の `tool_registry` が作る定義から実 `execute` へ。説明・schema・出力、複数/無引数、不正引数、Result正負、同期、実行context、meta一貫性を確認。同期の3呼出しは共有counter、定義の再作成は安定性そのもの。小さい入力でEngine起動・固定待機なし。 |
| 101 `agen/compile_fail[test]`（1名） | 1つのtrybuildに2入力と期待診断。`engine.rs:3718,3787,4115` のMutable限定をLockedで破るE0599、`tool_server.rs:66` のcrate限定を外部Handleから破るE0624は別の抜け道。実compilerによる失敗点の比較が必要。通常の実行時assertや単なる非zeroでは代替不能。06:40の約0.958秒は内部build単独ではない。 |

## 候補と残る判断

**速度効果は未測定。** 候補は対象を数え、同一機構はまとめた。表の `candidateIds` は旧報告の短縮名を含む（BH・BOの英語接尾辞はこの版の識別用）。[初期の判定](review-coverage-3308.md)と[BM以降の根拠](develop-integration-bi.md)を参照。新設・旧Uの候補は上記の239-TSと239-JSONL（計5対象）。旧Rの18対象と合わせて23。`openObservations` はこれと別の検出上の懸念。

| 候補と対象番号 | 残す境界・変更できるかもしれない箇所 |
|---|---|
| BH-executor 22、BH-ticket 23 | 同6種の素材生成12→6、同じEngineとcompiled pairの準備2→1。拒否・上限・新規Store・Owner・receiptは共有しない。 |
| BM-C3 52、BO-client 42 | 不変schemaの組立て、同じ設定のclient構築48→3。実解析と各要求の結果不明・非漏洩、接続poolの隔離を検証する必要あり。 |
| BO-order 65、BO-page 76、BO-map 102 | 生成時刻を離す2msを順序付き正規IDで置換、複数pageを保って入力短縮、編集済みmapの不変準備だけ共通化。原子性、別cursor拒否、復元自体は残す。 |
| BP-OC1 30/37/38/40（ほかP26） | canonical graphの再構築・JSON往復の重複。全graph、freshな決定性、TS入力は残す。実行ファイル間でメモリ共有を仮定しない。 |
| BP-E3/BP-E4 54、BP-E5 19 | startupの不変準備と深さ上限超過量、builtin mapのみ。全codecの組合せ、実renderと圧縮後の再利用検査は残す。 |
| BQ-M1 64、BQ-A1/BQ-A2 81、BQ-F1 95 | MCPの正待ちを応答同期へ、UTF8を上限直上へ、usage待ちを実観測へ、Flowの定義準備だけ再利用。EOFでの失敗伝播（BQ-M2）、FlowのMet/Indeterminate説明との差（FS1）は未解決で速度案と別。 |
| BR-H1 8、BR-J1 11 | RunEnd前のEOF/errorを明示失敗、異常終了する子の回収に上限。実プロセス・exit 23・復元を残し、timeout延長で代替しない。 |

**P9のうち候補があるのは12・13・26。** 12はBP-E1（旧表BP-C1）のJournal入力をbyte上限直上へ寄せる案。`compact_events_test.rs:3631` は20バイトの語を `STARTUP_MAX_BYTES` 回繰り返すため、32 KiBの上限に対してフィールドだけで640 KiB。fallbackと非漏洩を保つ。13はBP-E2で正待ちだけを該当submissionの確定に同期する案。初期IdleやRunEnd、取消の陰性窓では代替不可。26は上記BP-OC1。残る1/2/7/9/29/53も局所判断を超えない。U43はRust 39（選択0の7を含む）とdoc・Web 2・UX。各行に未確認箇所を記した。候補の有無でP/UをRへ繰り上げず、旧BMのmigration比較案C2は不採用のままとした。

## F01・F33の検出範囲

[旧55件の対応表](../t921-history55-20261216.md)の個別 `ok` は既存実行の記録。以下は失敗版 `931019f6c` と `fc9a1488a` のソース照合で、再実行ではない。

**F01｜検出するのは receipt の読取失敗。書込失敗ではない。** 導入時 `b3189d8e8` は `is_file()` が偽なら未作成扱いだったが、`dc540103a` で `NotFound` だけに限定。失敗版でも `api_logging_tests.rs:216–219` の期待は `commit pending` のままなのに、`retention/operations` を通常ファイルにすると子の `symlink_metadata` が先に失敗する（旧 `runtime.rs:6889`、`retention.rs:2136–2153`）。

- `cleanup_retention_failures_preserve_cause_on_execution_and_recovery`（`api_logging_tests.rs:126–266`）は正規 Session で `POST cleanup-executions` → `WorkerRemovalService` → 組込み Runtime の `execute_worker_retention` → `completed_for` → `normalized_receipt` → `read_operation_receipt` を通す。初回・復旧の HTTP 400 本文と各1件の `api_error` で段階・読取時の OS 原因・Worker・同一操作 ID・ルートパス非露出を照合。登録・Worker ディレクトリ・Session manifest を保持し、障害除去後はサービス直接再試行で 200・登録消失まで見る。
- `pending_receipt_recovers_delete_to_receipt_crash_window` は削除後に既存 receipt を未完了へ戻す試験。削除前の `atomic_write_json`（`worker-runtime/src/retention.rs:2272–2276`）だけを読取成功後に失敗させ、原因伝播・削除抑止・同一操作での復旧を確かめる負例は別に必要。

**F33｜有効な観測での停止と古い観測の拒否を分担。旧 409 の原因は未確定。** 旧 `subject_ticket_normal_connected_tests.rs:442` は共通 `ok` の HTTP 200 期待。評価通知は `done()` より前（338–343）で、GET → Stop（770–780）まで状態を固定しない。記録上の Stop Conflict だけでは当時のトークン更新・拒否分岐を特定できず、後発の受信失敗とも別。

- `ordinary_two_subjects_builtin_coders_edit_validate_save_evaluate_and_track`（同ファイル:565、851–916）は2 Subject の編集・検証・保存結果と評価を照合。片方を EndTurn 前に保持し、Running と GET 前後の `state_sequence` 一致を確認。`subject_body::stop` → `stop_current_subject` → `coordinate_worker_stop` → `stop_worker` を通し、`accepted` だけでなく `/stop/outcome` の `stopped`、復元後の結果再読・保存1件まで要求する。
- `body_model_signal_before_run_completion_does_not_keep_stop_token_current`（`subject_body_connected_tests.rs:334–523`）は逆に GET 後に Notify を完了させ、同じ本体で Idle・連番増加・トークン変更を確認。旧トークンで一度だけ Stop し、409 `not_accepted`・outcome `not_found`・所有者／writer／リンク／履歴不変を検査する。新規要求のトークン照合（`worker-runtime/src/runtime.rs:5073–5105`）を狙う負例で、旧実行順の再現ではない。
