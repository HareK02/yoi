# T-958のReviewer再作成を止めたHost認可タイムアウト

検索とコマンドが止まった直接原因は、RuntimeからWorkspace Hostへの認可HTTP要求が10秒でタイムアウトしたことである。同じoperation IDのRuntimeログとCoderの保存結果を照合した。権限不足や署名不正を確認したものではない。同時間帯にServerのSQLite競合とリプレイ防止記録の保存障害があり、認可応答遅延の有力な背景だが、この2件を待たせたSQL・ロック保持者までは特定できていない。

## 対象操作と実測

Coderは `arcadia/01a261cc-84f1-7620-be37-205d2df6107a`、MRは `01a261f4-6bd3-7981-85e9-da7de804a4b4`。時刻は2026-12-11 UTC（日本時間は+9時間）。保存先は `yoi.local/runtime/workers/<Coder ID>/session/segments/01a261e9-379a-7462-9a94-e53f4a4c4368.jsonl`。

- 626行、01:19:09.752のGrep（call `call_720a57366f9a46739654067054390469`）は、631行、01:19:19.794にHost認可結果不明を返す。operationは `01a262ae-c1cd-7861-85db-302b43e6c6bd`、correlationは `01a262ae-c1cd-7861-85db-3010257db92f`。
- 627行、01:19:09.773のBash（call `call_787891fcdbbd44be86619ac65fc9a2ca`）は、632行、01:19:19.817に同じ分類を返す。command_start operationは `01a262ae-c1e3-7870-ab5d-cb238c94a0c8`、correlationは `01a262ae-c1e3-7870-ab5d-cafbccc7eb95`。
- 返却はいずれも `boundary=execution`、`domain=workdir`、`classification=not_dispatched`、`reason=host_authorization_outcome_unknown`、`verification=unverified`。providerへのdispatch前の失敗であり、検索やGitコマンド自体が走ったという意味ではない。
- tmux Runtime pane `%5` の01:19:19.793815と01:19:19.815854に `Runtime Workspace request failed / stage=text_request / kind=timeout` があり、elapsed_msはそれぞれ10019・10020。その直後のHost認可失敗ログには上記と同じoperation/correlationがあり、今回の2件に帰属できる。

## Server側の同時間帯の障害

tmux Server pane `%0` に次を確認した。

- 01:19:04.774：別件のTicketコメントAPIが `SQLite ticket backend error: database is locked` で500。
- 01:19:09.748690：`workers/self/workdir-session/operations` が503、`reason=replay_authority_unavailable`、`proof_verification=request_verified`、`store_cause=other`。request IDは `01a262ae-c1b4-7803-b036-cb1a4aa4f481`。これは今回のGrep/Bashの認可要求そのものではない。ログのWorker識別hashを実装のdomain-separated SHA-256で照合し、対象Coderのhashとは異なることも確認した。
- 01:19:19.773801：Job通知scanが `sqlite error: database is locked`。
- 01:20:21.086922：別のJobのFeature storage処理も `database is locked`。

従って、Serverの永続化・認証基盤にも同時間帯の障害が実在する。一方、今回の2件の認可要求に一意に対応するServer受信IDやDB待ち時間は残存ログで確認できない。503の `store_cause=other` だけから、そのSQLエラー自体をdatabase lockedと断定もしない。DB競合による待ちを有力な説明とするが、ネットワークを含む全待ち区間を切り分けた証明ではない。

## コードとの照合

調査checkoutは `6d5912b5e42cb624a0e277f10c627b8312aacb1d`。稼働binaryとの完全なsource同一性は別途証明していない。

- [`WorkspaceClient::authorize_operation_scope`](../../crates/worker/src/worker.rs) の1291–1316行は `/api/w/{workspace}/authorization/check` を10秒のtransport期限で呼ぶ。
- [`RuntimeOwnedWorkspaceClient`](../../crates/worker-runtime/src/worker_source.rs) の493–550行がtext requestのtimeoutを記録し、30–46行でtransport timeoutを `OutcomeUnknown` に変換する。このlocal診断の `unverified` は「Runtimeが検証済み応答を得られなかった」という観測であり、Serverが署名不正と判断した証拠ではない。今回は前件のSubWorker状態拒否が汎用エラーに潰れた事象とは異なり、timeoutの実測がある。
- [`Runtime request proof検証`](../../crates/workspace-server/src/worker_source/runtime_request.rs) の273–280、319–333行は、認可処理の手前でもDBからtrustを読み、JTIを消費する。JTI保存が失敗すれば `replay_authority_unavailable` になる。
- [`JTI保存`](../../crates/workspace-server/src/store.rs) の6889–6926行はDB executor上でDELETE・INSERT・commitを行う。[DB executor](../../crates/workspace-server/src/db_executor.rs) は既定1 worker・32待機枠であり、認可はこの永続化経路の待ちにも影響される。今回の待ち時間内訳や既定値どおりの稼働を実測したものではなく、並列数やtimeoutの変更を結論にしていない。

## Reviewer停止・レビュー権限との区別

同じCoder履歴635–637行に、01:19:34.660に旧子 `t958-independent-review`（session `01a261f5-dbbb-7b61-bc2c-6ffb356d8699`）へWorkerStopを1回送り、01:19:34.818に `outcome=done` を得た記録がある。これは上記の認可timeoutの後であり、停止をtimeoutの原因にしない。

停止前の617行と停止後の643行の保存ShowMergeRequest返却はいずれも `review_attempt.grant=issued`、`snapshot=current`、`verdict.state=not_saved`、`review_status=pending`。停止でMR上のレビュー権限も失効した、とは扱えない。648行にはMRコメント8の保存返却（event `01a262af-d8da-7103-9b64-db911f671b2f`）がある。今回確認したのはその時点の保存結果であって、MRの現在状態の再照会ではない。

後継Reviewerの安全な作成・旧grant置換の契約は、Host認可timeoutと別の確認事項である。本調査は後継の作成やgrant置換を試行・承認していない。

## 対応と実施範囲

復旧対象は、まずHost認可応答が10秒以内に得られなかった区間である。DB競合のロック保持元・トランザクション期間と、DB executorの待機／実行時間、認可要求の受信から応答までを対応付けて調べる必要がある。認可の省略、権限の一括付与、成功のキャッシュ、根拠のないtimeout延長やRuntime再起動では解決したと扱わない。観測不能だったHostの判定と、providerが未dispatchだった事実を区別する。

実施はtmux、限定した保存操作・結果、ソースの読取りとこの報告の追加。対象の再送・Reviewerの作成/停止・権限変更、MR/Ticket操作、稼働設定変更、build/test、commit/pushは行っていない。鍵・token・非公開Prompt・依頼本文は報告へ転載しない。
