# Producer削除が既存Journal記録Jobの失敗で拒否された

今回の削除は、履歴コピーで長時間処理した前回とは異なり、既存Journal記録Jobが完了していないため物理削除前の検査で拒否された。対象Sessionの先頭記録Jobは11月24日にtimeoutで失敗しており、単に現在の実行が終わるのを待てばよい状態ではない。調査は2026年12月15日20:23–20:26 UTCにtmuxとread-only SQLiteの限定照会、ソース照合で行い、再試行・修復・稼働データ変更はしていない。

## 今回の応答と保存状態

Server tmux `%0` の20:22:23.476002 UTCに、`POST /api/w/0197a949-4b6b-7f2a-9d9a-1f87e3a4c5b6/runtimes/embedded-worker-runtime/cleanup-executions` がHTTP 400で失敗した。記録された内側のcodeは `journal_retention_unconfirmed`、理由は `Repository conflict: Journal recording Job has not completed`。

- 対象WorkerはProducer `01a20c90-6de1-72b0-bbcc-3c4be26bdf9f`、Sessionは `01a20c90-6f60-7753-873b-4b6b5aa22e92`。
- Server DBの削除operationは前回と同じ `wro_1d306a7e5005bf3051a66bdf9dc0031e` だけで、`executing` / `released`、failure categoryなし。今回の要求で新しいoperationへ置き換わっていない。保存上の最終更新は15:58:40.082774689 UTCのまま。
- このSessionの記録ownerは2,139件すべて `failed`。内訳は `timeout` 1件、先行記録の失敗を表す `recording_prefix_failed` 2,138件。
- 先行失敗として後続Jobが参照するownerは `recording-scope:0f1ab060241aad1b513aab86b36496275543e55f6817f0f5f025e4642f91a1c1`。入力範囲は `(0,0)` から `(19,0)`。
- その子Job `:prefix:2` のattemptは11月24日08:12:41.984601854 UTCに `failed` / `timeout`。保存理由は、正確なRuntime/domain receiptの照合中にattempt期限を超過したこと。cleanupは `completed` だが、記録成功の証拠ではない。

Subjektiv DBのphysical identityは削除操作の保存bindingと同じ `01a1b84f-aedf-7261-8cdf-c1b463987f1c`。対象Journal `journal-01a20c91-db41-70a3-8809-dfa9a4d5382b` の記録位置は `(17,0)`、最終更新は11月24日08:02:36.145 UTCだった。保存済みの旧removal freeze末尾 `(28278,0)` には達しておらず、先頭owner自身の末尾 `(19,0)` にも届いていない。

## 早く失敗する理由と残件

[削除進行処理](../../crates/workspace-server/src/server/worker_input_handoff.rs) は、旧operationの `released` を見て再freeze・入力準備を省略する。その後、[削除前検証](../../crates/workspace-server/src/server/subjektiv_journal.rs) が既存記録ownerを読み、`Completed` 以外を拒否する。[削除サービス](../../crates/workspace-server/src/server.rs) は `journal_retention_unconfirmed` を返し、Runtimeの物理retention実行へは進まない。この保存状態と今回の実エラーは整合している。稼働binaryとcheckoutの完全な同一性を別途証明したものではない。

したがって、今回は削除の再試行や待ち時間の延長では記録未完了を解消できない。対応対象は先頭で失敗した既存記録Jobの復旧であり、成功扱いへの書換えやJournal保護の迂回ではない。timeout時にreceipt照合のどの下位条件が成立しなかったか、既存Jobをどの正規経路で復旧できるかは未調査。

旧 `released` operationでは待機応答を作る入口を省略し、後段の検証で拒否するため、利用者には「記録待機」ではなく失敗として見える。この観測上の違いと、Journal未完了という削除阻害条件は区別する。前回のコピー方式による長時間化は[前回報告](2026-12-15-producer-removal-history-replay-delay.md)を参照。
