# T-921 #243：Shutdown の受付と終了証明

**無関係な通知で受付の観測を失う反例を修理した。[D1](stop241.md)の409の原因は未確定。** `ordinary-stop` の過去ログにはRemote変換前の失敗箇所も通知量もない。[旧55行](../t921-history55-20261216.md)のF33の409とも同一視しない。

## 同じ失敗分類に入る別の経路

`worker-runtime/src/worker_backend.rs` の実行中の Stop は、Shutdown の受付 → 終了報告の確認と全タスクの join → 後処理を経る。`request_shutdown` のエラーなら最初の `?` で確認前に戻る。`confirm_shutdown_and_join` 内では最初の報告待ちの失敗後も join し、その間に来た報告は同じ受信口で再確認できる。join 自体の失敗は別。報告があっても未回収のタスクや Feature 失敗を成功にしない。`runtime.rs::commit_stopped_worker` が同じ Worker・操作の有効な終了証明を得られない場合、失敗を `ExecutionRejected` にまとめ得る。Browser の `unknown` からこの内訳やプロセスの生存は逆算できない。

`bf7d70b9f` に一時的な計測だけを追加（`target/p243/diag.patch`、[条件](cost243.md)）。`target/measure/diag243one/s96.9.stderr` では F33 単独で受付通過0ms、join 前の報告 `Ok(())`、join 後318ms（いずれも要求開始から）、変換前 `Accepted None`。1成功。`diag243many` の16並列でも s96 の2回は同様で join 後19・374ms。これは経路の通過時計で、ACKの個別時刻・IDを記録したものではない。全体では29回がこの確認を通過。別の s31 に `no retained actual execution termination evidence; map absence is not shutdown proof` が1件あり、s96の失敗ではない。D1とは追加F01・計測・同時実行対象が違い、再現率の推定には使わない。

## 固定した反例と対照

- `shutdown_on_busy_event_stream_keeps_private_admission_and_joins` は実 Controller の Profile fixture。単一スレッドで要求を最初の待ちまで進め、送信用タスクに実行を渡す前に同じControllerへ512通知を送る。別購読でも `Lagged` を確認。受付結果を保持したまま終了報告と join の成否を独立に確認する。評価中のServerそのものや自然発生量の再現ではない。
- 旧コード＋この試験だけ（`target/p243/red.patch`）。`p243redcase`・`p243rediso` は隔離変数不足・未作成ディレクトリで入口が拒否、反例ではない。専用の隔離3ディレクトリ作成後 `target/p243redns.out` は終了確認成功後に **`Shutdown command 1 acknowledgement unavailable: channel lagged by 259; admission is unknown`** で失敗（101）。ACK自体が追い出されたとは限らず、旧購読が先行する欠落で読むのを止めるのが原因。
- 修理は既存 `WorkerHandle::send_command`（`worker/src/controller_commands.rs:232`）で同じコマンドの専用返信を待つ。採番・実Controller・期限は維持。IDと種別を照合し、タイムアウト後も送信タスクを保持。欠落・不一致は未知、明示拒否なら再試行時に実snapshotから再取得。閉鎖済みendpointの既存の終了確認経路を残す。ACKを終了証明の代用にしない。公開形式・履歴・権限・永続化・再送規約に変更なし。
- `5712419c8` の通常buildで得た `worker_runtime-d0486832940f8480 --test-threads=1 shutdown stop_ termination`（`target/p243/runtime`、隔離・220秒上限、`target/p243ack.out`）103成功、875非選択、35.34秒。反例は同じ操作とShutdown IDの証明まで成功。`stop_late_shutdown_rejection_after_timeout_retains_waiter_without_double_enqueue`、遅延拒否・ID/種別不一致・返信切断、join中の報告到着/切断、未join、Feature失敗・別操作拒否の対照を含む。旧名 `shutdown_ack_lag_and_closed_retain_correlated_unknown_evidence` のlag検証は実Controller側へ移した。
- [通常全体](cost243.md)で実接続 F33（安定した観測で停止し履歴から復元）、`body_model_signal_before_run_completion_does_not_keep_stop_token_current`（古い観測を拒否）、`dropping_last_session_retains_cleanup_owner_until_process_is_reaped`（実子回収）も確認。これらは別の検出点で、D1の完了を証明しない。再発時には同じ実行・操作に限定して受付、報告受信、遅延したjoinのタスク、Feature失敗数を公開変換前に区別する。根拠なく期限を延ばしたり再送したりしない。
