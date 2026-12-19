# T-921 #253｜期限切れ後の監査と旧原因の確認限界

**旧3項目の記録は今も必要だが、同じ grant の監査行を確認する検査が失われていた。** [#251 の未確認点](accept-251.md)に対し、実 Controller と復旧を通る通常試験に2時点の再読取りを加えた。製品の認可・解放・再試行・監査仕様は変えていない。

## #96 の失敗位置と担当の変更

- `c6ee2522b` の `crates/workspace-server/src/server.rs:43716`（#96、028）は `session_open_expiry_persists_cleanup_retry_without_deadlocking` が pending を確認した後、cleanup operation がなく `unwrap` で停止した。末尾の `audit_events` 3項目の検査に届く前で、監査欠落を観測した例ではない。
- `f50643c91` 以降の `session_open_expiry_retains_unknown_runtime_observation_without_dispatch` は、実行中の経路を観測できない構成。観測不能を不在とみなして解除してはならない。Workerロック保持下で1秒以内に失効拒否し、原因と処理意図・リンク・再試行担当を保持し、解除操作未作成・再調整0を確認する。ここに完了を要求すると不正な解除を期待することになる。当時の `None` だけで内側の観測理由は特定できない。
- 解除と復旧は `server/logical_provider_factory_tests.rs` の `expired_external_provider_recovers_same_cleanup_after_durable_release` が担当する。署名付きアクセスで期限切れを検出し、実世代で永続リンク解放後に故障、同一の要求と失敗履歴で再試行して登録を廃止する。receipt・接続履歴・再共有の保護を確認しても、監査表の別行が残った証拠にはならない。`external_grant_failure_tests.rs` の監査書込を拒否するトリガーも、正常に保存された3行の照合ではない。

## 監査ごとの検出点

`4bbd2dd81` の `assert_expiry_audit` が `store.rs:11904` の書込先を Workspace・`external_workdir_grant`・元 grant ID で絞る。旧試験と同様に時刻順や総件数への依存はない。失敗直後は復旧前、完了後は登録の物理的な廃止を確認した後、別 grant で再共有する前である。

|action と製品の記録位置|失敗直後|完了後|
|---|---|---|
|`external_workdir_grant_expired`（`server.rs:30514`）|`expired` を要求|同じ失効履歴を要求|
|`external_workdir_cleanup_attention_required`（`server/grant_cleanup.rs:801`）|`attention_required` と当該 cleanup の操作IDを要求|同じ操作への要確認記録が残ることを要求|
|`external_workdir_cleanup_completed`（同:771）|完了行があれば失敗|`completed` を要求|

**負例は4件とも意図した検査で失敗した。** `d53faef64` に対する一時診断 `target/p253/diag.patch`（SHA-256 `53de7761652d6293fc8676480cfaa45a6c557682f684bfc60801f928b4f4b274`）で、隔離した各試験DBの挿入後トリガーにより3種類のうち1種類ずつ別IDへ付け替えた。順に `:1340`、`:1343`、`:1352` で欠落を検出。別に要確認時点で完了行を追加し `:1354` で検出した。`target/p253neg.out` は4失敗・exit 101、通常成功に混ぜない。診断差分は除き、既存1名の強化のみを残した。

## 実コード変更後の確認

2026-12-16 UTC、`4bbd2dd817a880f4ffbf5f03ebf618dc822a736b`、[前回の通常環境](warm-251.md)。再ビルド後の検証であり追加の性能比較ではない。

- `cargo test --workspace --exclude yoi-e2e --no-run --message-format=json` 準備272.028秒（外側監視込み）。`bash target/p249/server p253expiry expired_external_provider_recovers_same_cleanup_after_durable_release session_open_expiry_retains_unknown_runtime_observation_without_dispatch external_grant_failure_tests::` は再構築した同じServer libを隔離・1 threadで実行、39成功（61.26秒）。
- `env -u LD_LIBRARY_PATH deno task test` 既定16枠で434/434、wall 573.363秒（build 0.429、列挙0.692、doc準備0.725、実行571.451）。Serverは延べ7839.156秒。`target/normal-tests/2026-12-16T20-04-41.884Z-81dd395e-243b-47c5-a4a4-82bc6bcca4e5/` の `summary.json`、`inventory.json`、個別結果。上記2名はそれぞれ `026`・`015`。旧55担当等78名と#96後継等を個別照合。通常Rust 140 binary・429分割・8926名とignoredの選択は#251から不変。Rust 8868成功/58 ignored、doc 13/21、Web unit 990・component 975、UX 29、tools 35成功。失敗・取消・timeout・通常未到達なし。明示E2E等は未実行。
- `cargo check`、`cargo fmt --all -- --check`、命名検査成功。作業時資料 `target/p253{negprep,neg,prep,expiry,final,check,fmt}.*`。新規target、依存、生成、移行、runner、共有起動の変更なし。

## 当時の原因をさらに区別するのに必要な一次情報

現行の成功は旧実行の内側の失敗を復元しない。以下は[以前の照合](accept-251.md)に対する不足情報で、当時の値は未確定のまま。

|対象|必要な当時の証拠|
|---|---|
|[F16–21・27・42](erased-253.md)|同一Worker・操作ごとの在庫取得の変換前エラー、親IDの決定元と消去印・所有記録、Workerの世代と読取成否。前6件は旧要求の受領証・再実行エラーも必要。F24の別エラーで代用不可。|
|F11・30|両要求ID別の不在確認・予約・公開の順序。作成IDとcallback到達前のHTTP応答・入場判定。|
|F33・D1|旧409の本文と観測tokenの世代。後発は同一Shutdown操作の受付、終了報告、join、受信失敗の変換前の結果。|
|F43・44|旧Restoreの観測と保存中の操作・Controller世代。旧timeout時のframe受信、会員再照合・切断・返信の順序。|
|F50・55|初回停止から削除完了までの操作別cleanup呼出位置。旧trybuildの個別actual/expected stderrとtoolchain。#97の別pathのlockfile衝突は比較到達前。|
|#96 expiry・後発Restore・通知|経路観測と意図保存の当時の失敗原因。Restoreの単発故障を消費した処理と永続化の順。通知の受理・保存・解放・配送を同じentryで結ぶ記録。|
|X4・P4ほか|fork/execとlock解放の順、パイプ各read長とqueue占有、AMの取消・解放順、AYの当時の通知内容と対象の対応。別実行の反例は当時の順序を証明しない。|
