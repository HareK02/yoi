# 外部Workdirの旧IDによるWorker作成拒否と診断の欠落

調査対象のWorker作成は、廃止済みのWorkdir IDを含むためServerで起動前に拒否された。現在の `yoi-origin` / `yoi-data` の共有状態は保存上どちらも `online` であり、再共有が必要という証拠はない。具体的な入力拒否がToolでは `result_unavailable` に変わり、Subjectが原因を把握できない問題も確認した。

## 対象と証拠

観測時のcheckoutは `12cc1ac72`。以下の時刻は保存記録・ログのUTC表記である。稼働binaryとcheckoutの完全な同一性は確認していない。

- Workspace: `0197a949-4b6b-7f2a-9d9a-1f87e3a4c5b6`。
- 呼出元: Companion本体、`embedded-worker-runtime/01a20e6d-0ec3-7ef3-933c-ccc80d10f03a`。
- `2026-12-09T21:26:48.215Z` の `WorkerSpawn`。operation IDは `c4-subject-resident-failure-yoi-origin-data-readonly-20261209-v1`、call IDは `call_87b53f105e4047d0b20a2e3d006f8b42`。
- Toolの保存結果は `21:26:55.868Z`、HTTP status `400`、`boundary=observation`、`reason=result_unavailable`。
- tmux Server pane `%0` は `21:26:55.866216Z` に同Workspaceの `POST /worker-control/workers` を `400 bad_request`、`invalid input: unknown Workdir in this Workspace` と記録した。
- 対象のTool入出力は、`yoi.local/server/workspaces/<workspace>/embedded-runtime/workers/<caller>/session/segments/01a25c70-4e89-7823-bc91-ff07a3818228.jsonl` の584・586行。調査では操作名、操作ID、添付ID、エラーだけを抽出し、非公開入力や思考内容を転載していない。
- DB確認は `yoi.local/server/server.db` をNode `DatabaseSync` の `readOnly:true` で開いて実施した。

## 要求に渡されたIDと現在の共有

要求の `source` は `external-01a25747-d6ab-7670-b0d2-023a398dd469`。対応する旧 `yoi-origin` grantは `expired`、Workdirのmaterializationは `unknown`、cleanupは `pending` だった。

要求の `data` は `external-01a21dd5-21a0-71b3-92f6-a9e2c5a42aac`。このIDは現行のWorkdir・grant両表に存在せず、`external_workdir_cleanup_receipts` に `2026-12-09T16:00:58.454284580Z` の廃止記録がある。したがって、要求の入力は現在の共有を参照していない。

調査時点で現在の共有は次のとおりだった。同名であることは旧IDの再有効化や権限の引継ぎを意味しない。

| 名前 | 現在のWorkdir ID | 保存状態 | 作成時刻 |
| --- | --- | --- | --- |
| `yoi-origin` | `external-01a25cb0-bf62-7310-b038-2619392520b0` | `online` / `present` | `2026-12-09T21:23:36.930082594Z` |
| `yoi-data` | `external-01a25cb0-bfec-7920-90b0-e25ce1d9d459` | `online` / `present` | `2026-12-09T21:23:37.068190193Z` |

現在のgrantは両方ともgeneration 1、cleanup `not_required`。`yoi-origin` の期限は翌日21:23:36UTC、`yoi-data` の期限は未設定。これらは保存状態の観測であり、今回の調査で新しい接続を開いたりコード・データ本体を読み取ったりした証拠ではない。

## 拒否の境界と診断欠落

[Serverの作成処理](../../crates/workspace-server/src/server.rs)では、`spawn_workspace_worker_inner` が作成予約・Runtimeへのdispatchより前に `validate_worker_spawn_repository_scope` を呼ぶ。後者は各添付を現行Workdir registryで引き、存在しなければ今回の `InvalidInput` を返す。

対象operationに対応する `worker_create_reservations` と `worker_create_operation_bindings` は存在せず、要求時刻以降の同Workspaceの作成予約も0件だった。具体的な入力拒否と処理順序を併せると、今回の要求による調査Workerは起動前に拒否されたと判断できる。単に一覧に見えないことだけを根拠にはしていない。

[Worker Toolの応答変換](../../crates/worker/src/feature/builtin/manage_worker.rs)の `tool_output` は、Spawn失敗でstartup problemをdecodeできない場合、control problemと共通APIエラーのcontrol causeを読む。対応するcauseを得られなければ `ResultUnavailable` にfallbackし、HTTP statusだけを残す。今回の保存結果もこの形で、Serverが返した具体的なWorkdir入力拒否がモデル向け結果に残っていない。

必要な対応は、現在のWorkdirを発見・選択して要求を構成し直すことと、起動前の入力拒否を結果不明と混同しない型付き診断を接続すること。履歴上のIDを同名の新しいgrantへ黙って置換したり、別の権限として再利用したりしない。

## 別の観測と調査限界

tmux Serverの保持ログには、約5秒間隔の `external_workdir_grant_cleanup_persistence_failed` も反復していた。今回の作成拒否ログとは別で、対象grantや下位DBエラーが当該行にないため、今回の廃止済みIDや特定のcleanup未完了行へは帰属させていない。

製品コード、運用DB、共有、Worker、プロセスの変更・再起動・作成再試行は行っていない。HTTP実再送や製品テストも実施せず、保存済みの対象操作と現行メタデータ、Serverログ、コード経路を照合した調査である。
