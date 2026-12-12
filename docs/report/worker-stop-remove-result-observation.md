# W-1434削除とW-1436停止の結果取得エラー

W-1434の削除は、元のTool応答が503でも、同一操作のRuntime完了receiptとServerの `succeeded` によって後から完了を確認できた。W-1436の停止は成功を確認できず、保存記録と停止後の照会はいずれも `idle / active` のままである。両者をWorkdir削除エラーや、同じ失敗段階として扱わない。

## 調査範囲と対象

調査時のcheckoutは `e3b26a8fb`。稼働binaryとの完全なsource対応は未確認。時刻は保存記録・ログのUTC表記。運用データは読取り専用で調べ、Tool記録からは必要な呼出し識別子・状態・エラーのみを抽出した。

- Workspace: `0197a949-4b6b-7f2a-9d9a-1f87e3a4c5b6`。
- 呼出元Producer: `embedded-worker-runtime/01a20c90-6de1-72b0-bbcc-3c4be26bdf9f`。
- T-953 / W-1434: `arcadia/01a25d84-1d88-7fd2-af54-c3cd564b40f4`。
- T-954 / W-1436: `arcadia/01a25d9d-237d-7d80-94f8-2a2b94716ad6`。
- 対象Tool記録: `yoi.local/server/workspaces/<workspace>/embedded-runtime/workers/<caller>/session/segments/01a25fcc-2129-7333-8424-509f734970dc.jsonl`。

## W-1434: 削除結果を保存receiptで確認

| UTC時刻（2026-12-10） | 観測 |
| --- | --- |
| 12:33:14.782 | `WorkerStop` 発行。call `call_420dce5250f2457b86e7ef42faccf9ac`、保存415行。 |
| 12:33:36.902 | Stop応答 `accepted`。Runtimeが `stopped` と応答した診断あり。保存419行。 |
| 12:34:30.787 | `WorkerDetails` のstateとlifecycleが `stopped`。保存426行。 |
| 12:34:48.265 | `WorkerRemove` 発行。call `call_26f747adb41a4b27afdda5e3d578ceed`、保存431行。 |
| 12:34:50.700522630 | Server削除operation作成。 |
| 12:35:01.333 | Runtime削除receiptファイルのmtime。 |
| 12:35:01.459 | Toolへ `observation / runtime_control / unknown / result_unavailable`、`result.status=503`。保存433行。 |
| 12:35:30.100 | WorkerDetailsは404。保存441行。 |
| 12:46:42.035589024 | Server削除operationの現在の更新時刻。stateは `succeeded`。 |
| 12:47:56.597 | 再照会でもWorkerDetailsは404。保存513行。 |

削除operationは `wro_eb57d13863f5a8f0a8946c5cc7cc267d`、planは `wrp_eb57d13863f5a8f0a8946c5cc7cc267d`、input fingerprintは `252840c25edc3573642fb27cdea2e5bc40f5dbeaee06be0c17392d25fe8d819e`。

`yoi.local/runtime/retention/operations/wro_eb57d13863f5a8f0a8946c5cc7cc267d.json` のrequest/resultは、Serverと同じWorker・operation・fingerprintを持ち、`source_removed=true` を保存している。shutdown receiptもあり、scopeは `controller`、shutdown command IDは17、feature failureは0件。これを全ての背景作用の停止証明へ一般化はしない。

archive IDは `wra_eb57d13863f5a8f0a8946c5cc7cc267d`。manifest上は38ファイル・46,486,747 bytesで、`yoi.local/runtime/archives/workers/<archive_id>` の実在を確認した。archive内容やSession本文は読んでいない。Serverの対象Worker registryとWorkdir linkは現在存在しない。

したがって、現在の削除完了は一覧から消えたという観測だけでなく、保存された同一操作の結果で確認できる。ただし、元のHTTP完了応答を回収したわけではない。

### 503の境界と限界

[Worker削除処理](../../crates/workspace-server/src/server.rs)では、Runtime retentionの呼出し失敗に対してServer操作へ `runtime_retention_failed` を保存し、503を返す経路がある。Runtimeが後から完了しても、この応答待ちの失敗と実処理の結果は独立する。[Toolの変換](../../crates/worker/src/feature/builtin/manage_worker.rs)では、取得した非成功Workspace応答のcauseを解釈できない場合、statusだけを残して `ResultUnavailable` にfallbackする。

今回の503本文や当時の下位errorはTool結果に残っていない。現在のServer操作は `succeeded` でfailure categoryもNULLであり、途中の失敗状態の履歴ではない。このため、具体的な通信timeout、応答decode失敗、別の503生成箇所のどれだったかを、現存する結果だけで断定しない。元の呼出しは約13.194秒、Server操作作成からRuntime receiptのmtimeまでは約10.632秒だった。時間的な近さだけをtimeoutの証明にしない。

Server側が12:46:42に確定した具体的な要求元・復旧起点も、今回取得した記録では特定できていない。Producerの対象セッションでは、元のRemove以降、同じWorkerへのRemove再送は見つからない。単に「自動復旧した」とは断定しない。

## W-1436: HTTP statusが残らない停止結果取得失敗

W-1436への `WorkerStop` は、W-1434とほぼ同時の `12:33:14.803Z` に発行された。call IDは `call_1db14c6ac0524436b53e9200b5e278a5`、保存416行。`12:33:24.900Z` の保存418行には同じ `result_unavailable` があるが、こちらは `result:null` で、HTTP statusの観測を伴わない。

tmux Server pane `%0` には `12:33:24.898416Z` に `Runtime Workspace request failed`、stage `text_request`、kind `timeout`、elapsed `10064ms` がある。Tool失敗の約2ms前で、発行から結果までも約10.097秒。別のtimeoutがServer・Runtime両paneの近傍にもあるため、要求path・Worker・相関IDのないこのログを、特定の下流HTTP hopに帰属させない。

Toolの `WorkerStop` は制御serviceのエラーを `control_tool_error` へ渡す。この変換では、`WorkspaceClientError::Request` の型付き下位原因を保持せず、`ResultUnavailable` と空の観測結果へ写す。その他の認可結果不明も同じ出力になり得るので、`result:null` だけで通信timeoutを一意に判定できない。[Runtime側のWorkspace client](../../crates/worker-runtime/src/worker_source.rs)はtransportのtimeout分類をログへ残した後、非認可要求のエラーを `WorkspaceClientError::Request` へ変換する。この経路は今回の時間と出力に整合するが、対象要求との相関を復元する情報は不足している。

停止後のWorkerDetailsは、`12:34:31.497Z`（保存427行）と `12:47:56.710Z`（保存514行）でともに `idle / lifecycle active`。Runtime `worker.json` も `idle / runnable`、mtimeは停止要求より前の `12:29:28.057Z`。Server observationは `12:29:31.404718226Z` のidle・state sequence 15・last command ID 0である。

停止完了receiptは確認できず、Worker削除operationもない。`main`・`upstream`・`reference` の3 Workdir linkはいずれも未解除のまま。従って、停止済みや削除可能と扱う根拠はない。一方、保存状態の不変だけで「要求が一度もdispatchされなかった」とも断定しない。

## 対応と調査の限界

W-1434について再削除や手動の一覧修正は不要であり、同一操作の保存結果を確認するのが適切。W-1436は停止結果の照合・復旧を担う正規の制御経路で扱う必要があり、今回の不明応答を停止成功として次の削除へ進めない。

改善すべき境界は、制御操作の開始・実行・結果照会を結び付ける識別情報、HTTP hopとWorkerを特定できるtimeout診断、非成功応答の型付きcause保持である。固定待ち時間だけを延長したり、同じ操作を無条件に再送したりする対応を結論にしない。

調査でStop/Remove/WorkdirDeleteの再送、復旧、DB変更、プロセス変更、製品コード修正、テスト実行はしていない。T-953の別のWorkdirDeleteが成功したという報告を、WorkerRemoveの元の応答成功としては扱っていない。
