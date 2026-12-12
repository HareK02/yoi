# failed SubWorkerへの入力拒否が観測不能に変換される問題

`t958-independent-review` への再開入力は、停止した子の新規入力受付で拒否され、その拒否が `result_unavailable` に変換されたと考えられる。保存された要求・前後状態・履歴と現行コードが一致する。今回の送信は親Worker内のSubWorker制御であり、Serverの制御HTTP APIや、会話表示用WS接続を使う経路ではない。Runtimeプロセス全体の故障や、今回もモデルが過負荷だったことを示す証拠はない。

## 保存要求と状態

対象の親は `arcadia/01a261cc-84f1-7620-be37-205d2df6107a`。子登録IDは `01a261f5-db55-71f0-b2f2-08b28fb444b4`、子sessionは `01a261f5-dbbb-7b61-bc2c-6ffb356d8699`。以下の時刻は2026-12-10 UTC。

- 親の `session/segments/01a261e9-379a-7462-9a94-e53f4a4c4368.jsonl` の566行に、22:25:54.469の `WorkerSendInput` がある。call IDは `call_4c2c14723f20435a855fbebfb4206a5e`、entry IDは `01a26210-2325-7052-a10d-4d654fc52f4b`。対象は同じ子sessionを指定した `sub_worker`。新しいFlow、Reviewer、レビュー依頼の作成ではない。このsegmentで対象への同操作は1件。
- 567行に22:25:54.488の返却がある。`boundary=observation`、`domain=runtime_control`、`category=unknown`、`reason=result_unavailable`、`result=null`。correlationはnull、causes・diagnostics・operationsは空。19 msは保存要求と返却の記録時刻差であり、内部処理の個別計測ではない。
- 554行の22:25:30.073と573行の22:26:02.798のWorkerListはいずれも子をfailedと表示し、同じsessionへのsend_input・stop・observe権限を列挙する。権限の列挙は状態上の受付可否を保証しない。
- 子の `external/builtin.sub-worker/children/<子登録ID>/session/segments/01a261f5-dbbb-7b61-bc2c-7009df7288e5.jsonl` は205行。203行に22:02:13.646の `run_errored` があり、failureはengine、診断は `server_is_overloaded` / `service_unavailable_error`、retry-afterは375秒。entry IDは `01a261fa-750e-7113-9393-2e46d1ef7fe6`。これは前回の失敗であって、今回の送信で再度モデルを呼んだ証拠ではない。
- 204行は同時刻のRunInterrupted、205行は22:02:13.723のStopped/run_terminal。invokeとuser inputは初回の各1件のみで、今回の送信後の受付extension・入力・invoke・新しい終端記録はない。調査時mtimeも22:02:13.736。registryにはregistered=true、stop_requested=false、last_error=nullが残るが、登録の存続は子actorの実行継続を意味しない。

保存先は `yoi.local/runtime/workers/<親ID>/` 以下。非公開の依頼本文、会話内容、Prompt、認証情報は報告へ転載しない。tmuxのServer `%0` とRuntime `%5` の保持範囲に、この送信の下位拒否を直接示すログは見つからなかった。

## 現行コードとの照合

調査対象checkoutは `6d5912b5e42cb624a0e277f10c627b8312aacb1d`。稼働binaryとの完全なsource同一性や、今回の元エラーenumを直接採取した証拠ではない。

1. [`WorkspaceWorkerControlService::send_input`](../../crates/worker/src/feature/builtin/manage_worker.rs) の339–367行は、SubWorkerについて権限とsession identityを確認し、`record.session.send(content)` を直接呼ぶ。Runtime Worker向けのServer操作は別分岐である。
2. [`InternalWorkerSessionHandle::send_with_id`](../../crates/worker/src/internal_worker.rs) の830–879行は、新しいrequest IDを作り、Idle、または復元された中断のPausedだけを新規受付可能にする。Failed/Stoppedは新規受付不可。1314–1327行の受付callbackは既存receipt照合後、`allow_new=false` なら保存前にBusyを返す。send側がterminal状態のBusyをStoppedへ変換する。履歴だけのretained handleも最初にStoppedを返す。従って、この状態へ通常入力を繰り返しても再開にはならない。
3. 同ファイルの494–500、1597–1599行はEngineの失敗をterminalとし、子actorのrun loopを終える。1284–1309行も、Failed/Stoppedの復元を受付不能なretained handleにする。単にRuntimeを再起動すれば同じ通常入力で復旧する、とはいえない。
4. `manage_worker.rs` の363–367行は、Stoppedを含む全session送信エラーを文字列の `WorkspaceClientError::Request` に落とす。1234–1235、1433–1450行でそれが `ResultUnavailable` / Observation / nullへ変換される。既知の受付拒否と、永続受付後のactor配送不明まで同じ報告になる。今回の返却が原因や操作情報を持たないのも、この変換と整合する。

したがって、保存証拠とコードからの診断は「failed/terminalの既存子への新規入力が受理前に拒否され、その理由がツール境界で失われた」である。ただし元の下位エラーそのものは保持されていないため、そのenumを実測したとは扱わない。保存入力が見つからないことだけを一般に未受付の証明とするのではなく、今回の状態・受付実装・変換実装を合わせた結論である。

## 対応と実施範囲

診断境界では、SubWorkerのtyped session errorを文字列へ落とす前に分類し、未受付の状態拒否、受付保存の失敗、受付済みだが配送不明を区別する必要がある。Stoppedを真の観測不能として報告せず、受付済みの場合は照合可能なreceiptを保持する。既存の一般的なRequest文字列を解析して原因を推定する修正ではない。

再開は別の問題である。現行の通常入力はfailed actorを再生成せず、既存子を明示的に再試行する手段の設計・確認が必要になる。同じレビューを継続するなら、現行の正式レビュー依頼・source・grant・保存済みverdictを所有者で照合し、履歴と独立性を保って実行を再構成する必要がある。自動で別Reviewerや新規レビュー依頼を作ること、保存状態をIdleへ書き換えること、Runtime全体を再起動することを復旧策として承認したものではない。

今回の実施は、限定した保存要求・結果・状態・実行記録とソース、tmuxの読取り、およびこの報告の追加である。対象への再送・停止・復旧、製品コード・稼働設定変更、MR/Ticket操作、build/test、commit/pushは行っていない。MRの現在状態は本調査では再照会しておらず、利用者報告のpending/not_savedを今回の独立した確認結果としては扱わない。
