# T-921 #241｜F33 の Stop 失敗（未解決）

`1a0eb9c70` に起動時間の一時診断を加えた実行で、`ordinary-stop` は **Browser HTTP 200、Remote Runtime HTTP 409 `execution_rejected`**。`subject_ticket_normal_connected_tests.rs:886` で `accepted` 期待に対し `unknown`。outcome・復元は未到達。`target/measure/diag241d1/s96.stderr:94–97`、同 `s96.stdout`・`s96.result.json`（15成功・1失敗、終了101、shard timeout なし）。今回の[通常全体5回](cost241.md)では個別に成功した。通常条件での再現や[旧409](review-coverage-fc9a1488a.md#f01f33の検出範囲)との同一原因は未確認。

alpha の EndTurn 前の待機、Running、GET 前後の `state_sequence` 一致は通過した。今回の診断は古い観測の拒否（`stop_observation_conflict`）ではない。実行中の Stop で `commit_stopped_worker` が有効な終了証拠を確認できない場合、観測を無効化するため、応答の `running`・`unavailable` は実行継続の証拠にならない（`worker-runtime/src/runtime.rs:5940–6004`、`error.rs:260–286`）。

公開診断からは Shutdown の送信・ACK、終了報告、タスクの join、Feature 終了失敗を区別できない。診断負荷の影響も fixture の競合も未証明のため変更なし。切り分けには同じ Stop の失敗段階を Runtime 内で公開用の原因に変換する前に観測する必要がある。
