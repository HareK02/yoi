# T-951追加調査WorkerのWorkdir占有による起動拒否

T-951の追加調査Workerは、現在の `yoi-origin` が別Workerに接続済みだったため、Runtimeへ起動を依頼する前に拒否された。結果不明のまま起動している状態ではなく、Server側の作成予約は補償処理で `removed` に確定している。後続の同じ操作IDによる再送は、終了済み予約の再利用として拒否された。

## 対象と確認した記録

調査時のcheckoutは `12cc1ac72`。稼働binaryとcheckoutの完全な同一性は確認していない。時刻は保存記録とtmuxのUTC表記。

- Workspace: `0197a949-4b6b-7f2a-9d9a-1f87e3a4c5b6`。
- 呼出元: Companion本体、`embedded-worker-runtime/01a20e6d-0ec3-7ef3-933c-ccc80d10f03a`。
- `WorkerSpawn` のoperation ID: `c4-t951-readonly-responsibility-audit-20261209`。
- 表示名: `T-951 read-only Job cleanup responsibility audit`、Runtime `arcadia`、Profile `builtin:coder`。
- 添付要求: alias `source`、Workdir `external-01a25cb0-bf62-7310-b038-2619392520b0`。前件の旧IDではなく、現在の共有ID。
- Tool記録: `yoi.local/server/workspaces/<workspace>/embedded-runtime/workers/<caller>/session/segments/01a25d22-b195-7cd2-a3c5-c10a91386b77.jsonl`。初回の要求・結果は125・127行、後続の要求・結果は191・192行。記録には操作識別子と必要な状態だけを残し、非公開の初期入力・思考・履歴本文は転載しない。

## 初回: 接続済みWorkdirの排他競合

`2026-12-09T23:34:56.545Z` に起動要求を送信し、`23:35:02.876Z` に `409 / result_unavailable` がToolへ返った。対応するtmux Server pane `%0` には次の事実がある。

- `23:35:02.871260Z`: `worker_create_compensation`、phase `workdir_attachment_reserve`、`cleanup_completed=true`。相関IDは `worker-a82145a8b056cb94c9ba56dd13a6106b4f508fdc58b22bdae29922eb84a51b24`。
- `23:35:02.872228Z`: 同Workspaceの `POST /worker-control/workers` が409。理由は `Workdir ... already has an active attachment`。

DBを `readOnly:true` で照合すると、作成予約は `arcadia/01a25d29-1344-7bd2-93ae-fc1721bc2e03`、作成 `23:35:02.724597956Z`、更新 `23:35:02.861689817Z`、状態 `removed`、`startup_failure_json` はNULLだった。対象のServer Worker registry行とRuntime `worker.json` は存在しない。添付予約の残存もない。

[Serverの作成処理](../../crates/workspace-server/src/server.rs)は、7185行付近の添付予約失敗時に作成予約をterminalizeしてreturnする。Runtimeへのdispatchは7277行付近以降にあり、今回の補償phaseと整合する。作成予約IDが存在することをWorker起動の証明にせず、ログ・保存状態・処理順序から起動前の拒否と判断した。

## 占有しているのは別の通常Worker

接続を保持しているのは、`arcadia/01a25cc3-1166-7801-8791-6870ae2fc086`、表示名 `Resident context failure live audit with current shared Workdirs` の通常Coder Workerである。

- `worker_workdir_links` のalias `source`、capabilities `all`、`linked_at=2026-12-09T21:43:37.749Z`、`unlinked_at=NULL`。
- Runtime保存状態は `status=idle`、`execution_state.state=runnable`。
- ServerにもWorker registryがあり、retention `normal`。対象Workerの削除operationは見つからない。
- 共有grant自体は `online`、generation 1、cleanup `not_required`。

[Storeの占有検査](../../crates/workspace-server/src/store.rs)の `reserve_worker_workdir_attachment` は、同Workspace・同Workdirに `unlinked_at IS NULL` のリンクがあるかを見る。Workerがidleであることや、依頼文が読み取り専用であることではこの排他条件は緩和されない。今回の事実だけでは、このリンクを壊れたJob cleanupや孤立データと断定できない。保存状態のidleは現在のプロセス生存・実行継続を直接証明するものでもない。

## 後続: 同じ操作IDの終了済み予約

保存履歴には `23:40:27.024Z` に同じoperation IDで再送した記録もある。`23:40:27.161180Z` のServerログは `original Worker create allocation was terminally removed` による409で、Tool結果は `23:40:27.163Z` の `result_unavailable`。

[保存済み作成情報の読取り](../../crates/workspace-server/src/store/feature_initialization.rs)は、通常のreplayで予約状態 `removed` を見た場合にこの競合を返す。初回の添付競合と後続の終了済み操作拒否は、同じ409でも異なる境界である。

## 診断と次の対応

[Worker Toolの応答変換](../../crates/worker/src/feature/builtin/manage_worker.rs)は、認識できるstartup/control causeがなければ非成功応答を `ResultUnavailable` にfallbackする。初回・後続とも具体的な409理由がSubjectへ残らない点は、[前件の400拒否](external-workdir-stale-spawn-diagnostics.md)と共通している。

運用上は、既存Workerの利用を継続するか、接続を解放してよいことを確認したうえで正規の接続解除を行う必要がある。別Workerを新規に作る場合は、占有を解消した後、終了済み操作のreplayではなく明示的に別の作成操作として扱う。新しい操作IDだけを発行しても占有競合は解消しない。共有の再発行・DB直接修正・強制削除が必要という証拠はない。

調査では再作成、接続解除、Worker停止・復旧、共有変更、運用DBや製品コードの変更を行っていない。製品テスト・実API再送は実施せず、対象の保存記録、限定したメタデータ、tmuxとコードの照合に限った。T-951そのものの要求や断定の妥当性はこの調査の対象外である。
