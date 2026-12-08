# develop取込み後、独立Runtimeの起動時Worker復元がWorkdir bindingで失敗

## 結論

独立Runtime `arcadia` に残る3 Workerは、今回の再起動で全て`restore Binding: restored Workdir binding failed`となり、調査時には`stopped`だった。共通の問題は、復元中にWorkdir接続を即時openする変更と、HTTP受付開始より前に起動時復元を行う順序との循環依存である。

Workdir接続一覧のServer APIは、呼出元Workerの確認にRuntimeへの逆向き照会を必要とする。しかし、そのRuntimeは復元完了までHTTP処理を開始しない。後続2 Workerの取得失敗・約10秒間隔の復元失敗・全失敗後のlistener稼働告知は、この経路と整合する。先頭Workerについては同じ一覧取得で署名期限切れを直接確認したが、検証まで遅延した個別要因は未確定である。

「Worker identity does not exist」というServerの文言は、保存Workerが消えた証拠ではない。この変換元はRuntime照会の失敗全般であり、対象3本のServer registryとactive segmentファイルは残っている。

## 対象と調査条件

利用者はdevelopを環境に取り込み再起動した後、独立Runtime上のWorkerが軒並みrestoreできないと報告した。調査では再起動やRestoreを追加実行せず、ログ・保存metadata・sourceを読み取った。

- 調査日・ログの日付: 2026-12-04。以下の時刻はUTC。
- source: `d1f99517a8de3e98df358cd6519eb4cadf3e3efd`。調査開始時の作業treeに差分なし。
- 独立Runtime: `arcadia`、保存先`yoi.local/runtime/`、起動時刻02:18:33（process開始時刻）。Serverは02:18:32起動。
- 稼働`worker-runtime` executable SHA-256: `149cae7d31daf8c63031ef3dc81901a33060bd9f5520b5f0f94ded619f053057`。
- 稼働`yoi-server` executable SHA-256: `2710effd20a82dcc001880179f1be72054e4e865676ca01a21ec47db3db21c84`。
- executableとsourceの厳密なbuild時点対応は未確認。ただし稼働Runtime artifactに、今回追加された`open logical Workdir attachment: `の実装文字列があることを確認した。

稼働DBはNodeのSQLite接続の`readOnly: true`で参照した。会話本文・非公開Prompt・認証情報は調査記録へ転載していない。

## 確認した失敗

`yoi.local/runtime/workers/`に現在残る3本が対象。過去に削除・移動されたWorker全てを調べたという意味ではない。

| Worker | 表示名 | 保存診断ID | binding失敗時刻 |
| --- | --- | --- | --- |
| `01a22443-ac5c-7d92-aa73-c3312cdf4df2` | T-921 analysis and measurement Coder | 334 | 02:25:39.258 |
| `01a23232-7c3f-7bc2-8e03-ffaedf4ad820` | T-921 Runtime test workload minimization Coder | 335 | 02:25:49.271 |
| `01a23c84-700a-7aa1-9e7b-80878567dd46` | Review grant lifecycle guidance audit (read-only) | 337 | 02:25:59.563 |

3本とも`Binding`、`resources=WorkerStartup`、`cleanup=Confirmed`。後続2本の起動時復元結果は`RolledBack`。先頭は02:25:09.657にfactory未完了のため`ReconciliationRequired`となり、その後02:25:39.258にbinding失敗・cleanup確認が記録された。調査時の3本の保存状態は`status=stopped`、`execution_state.state=stopped`である。

独立Runtimeのtmuxログでは、これらの失敗より後に初めて今回の`yoi-runtime listening on 127.0.0.1:38800`告知がある。socketのbindとHTTPリクエストを処理できる状態は別であり、ポートを先にbindしていてもこの待ち合わせは成立しない。

### Workdir一覧取得の失敗

Serverログの対象endpointは次である。

`GET /api/w/0197a949-4b6b-7f2a-9d9a-1f87e3a4c5b6/workers/self/workdir-attachments`

- **02:25:39.241:** HTTP 401、`reason=expired`、`signature_verified`。ログのRuntime/Worker ID hashを、実装のdomain-separated SHA-256で既知IDから計算し、`arcadia`と先頭Workerに一致することを確認した。発行02:24:09、期限02:25:09、検証02:25:39で、検証時点では期限を30秒超過している。署名不一致ではない。発行から検証まで90秒かかった内部の待機箇所は今回のログでは特定できない。
- **02:25:49.265 / 02:25:59.555:** HTTP 400、`Worker source identity is invalid: Runtime-bound Worker identity does not exist`。直後に後続2本のbinding失敗がそれぞれ記録された。これらのAPI errorは元のRuntime lookup例外を保持しておらず、個別のtransport errorやtimeoutの直接証跡はない。約10秒の間隔だけをtimeoutの確定証拠とはしない。

対象3本の`worker_registry`には、全て`runtime_id=arcadia`、`retention_state=normal`の行がある。Runtime保存metadataのactive pointerが示すsegmentも3本とも存在する。ファイルの存在確認にとどめており、全履歴の整合性や復元成功までを保証するものではない。

## 原因となる実装の組合せ

### 復元中の接続が遅延handle生成から即時openへ変わった

`24a80b772e30bf8518e0467fbe14aeec702dbd0b`（`wip(t928): checkpoint source-bound workdir management continuation`、2026-12-03 13:58:37 UTC）の差分で、[`restored_workdir_router`](../../crates/worker-runtime/src/worker_backend.rs)のlogical attachment処理が変わった。現在の2290–2301行に相当する。

変更前は`WorkspaceAttachedWorkdirSession::handle_for_workdir_with_capabilities`でhandleを構築していた。変更後は`router.open_attachment(...)`を復元中に実行する。`git blame`、当該commitの親との差分、以前調査したsource `7fd76d995c477e0589ffc16c8b86ec2d4ce9ddbb`の同関数を照合した。旧sourceではこの位置に即時openはない。当該commitが現HEADの祖先であることも確認した。

[`WorkspaceAttachmentOpener::open`](../../crates/worker-runtime/src/attached_workdir.rs) 118–205行は、まずServerへ呼出元のWorkdir一覧を問い合わせ、成功した場合にprovider sessionをopenする。今回の失敗は一覧取得段階に達している。`worker_backend.rs` 3688–3696行は、このrouter構築で発生したエラーの詳細を`restored Workdir binding failed`へ縮退させる。

### Runtimeは起動時復元が終わるまでHTTP処理を開始しない

[`main.rs`](../../crates/worker-runtime/src/main.rs) 115–139行はcurrent-thread Tokio Runtimeで、listenerをbindし、同期的な`build_runtime`を呼び、その後にHTTP serveを開始する。同ファイル367–388行で、filesystem Runtimeの構築・復元がRuntime identityのbindより前にある。

[`Runtime::with_fs_store_inner`](../../crates/worker-runtime/src/runtime.rs) 665–686行はcatalogをロードした直後、返却前に`restore_persisted_worker_executions`を実行する。したがって起動時の接続openからHTTP受付へ進むことはできない。

### Serverが一覧取得元のRuntimeへ逆向き照会する

[`current_worker_workdir_attachment_list`](../../crates/workspace-server/src/server.rs) 15820–15856行は、一覧を読む前に`current_worker_identity`を呼ぶ。同ファイル22796–22822行はその検査で`api.runtime.worker(&worker)`を呼び、エラー全般を`Runtime-bound Worker identity does not exist`へ変換する。

[`RuntimeRegistry::worker`](../../crates/workspace-server/src/hosts.rs) 2440–2449行は対象Runtimeのlookupを呼ぶ。Remote hostの7029–7035行はHTTP clientの`get_worker`へ進むため、独立RuntimeのHTTP受付を必要とする。

結果として、次の循環になる。

```text
独立Runtimeの構築
  → 起動時Worker restore
  → logical Workdirの即時open
  → Serverへ呼出元Workerの接続一覧を要求
  → Serverが呼出元RuntimeへWorker確認
  → そのRuntimeはrestore完了までHTTP処理を開始しない
```

これは保存schemaを読めない失敗や、セッション消失による失敗とは異なる。共通の到達段階と新しい外部依存、HTTP受付開始順序を特定している。ただし先頭の署名期限切れの遅延要因までこの循環だけで説明し切ったとはしない。

## 対応方針と未確認範囲

修正対象は、起動時復元が稼働済みWorker向けの逆向き確認へ依存してしまう順序である。復元時の正当なWorkdir binding準備とRuntime受付開始の依存関係を整理し、現行grant・connection・scopeの検査を維持したまま循環を解消する必要がある。認証を外す、存在確認を一律成功にする、保存済みの認可結果へfallbackする修正にはしない。期限延長だけでは後続2本の問題を解消しない。

復旧の候補は、RuntimeがHTTP受付を開始した後の既存Workerへの正規の明示Restoreである。今回の起動中とは条件が異なるが、成功は未検証で、他のbinding・権限・source整合性に関する障害が残る可能性がある。停止状態は通常の起動時自動復元候補の`status.is_active()`条件から外れるため、もう一度Runtimeを再起動するだけで全て自動復帰すると案内しない。Workerや履歴の削除・再作成も必要と判断していない。

修正時には、Runtime自身がまだHTTP処理を開始していない条件と、実Serverの署名検証・呼出元確認を含む起動時restoreを隔離環境で検証する必要がある。今回、旧artifactによる同条件再現や修正後の再起動試験は行っていない。

## 証拠と操作範囲

- tmux `0:0.1`: 独立Runtimeの起動時復元失敗、Worker ID、listener稼働告知の順序。
- tmux `0:0.0`: 同時刻のWorkdir一覧取得に対する401/400。
- `yoi.local/runtime/runtime.json`: 診断334–338。
- `yoi.local/runtime/workers/<Worker ID>/worker.json`と`metadata.json`: 保存状態とactive pointer。
- `yoi.local/server/server.db`: 対象3本のWorker registry（読取り専用）。

これらは調査時点の観測であり、後続の追記・retention・利用者操作による変化は別途確認する。調査ではRuntime/Server/Workerの停止・再起動・Restore、通知送信、稼働DBや保存metadataの変更、実装修正をしていない。変更は本報告の追加のみで、製品テストとbaseline比較は未実行。文書検証は`git diff --check HEAD`、新規文書の空白・相対リンク確認、状態契約命名検査を対象とする。
