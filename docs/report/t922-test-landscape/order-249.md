# T-921 #249｜競合で通らないことがあった検査

[前回の不足](gaps-247.md)のうち2箇所を `11a100835` で補った。旧原因を推定したり製品の許す処理順を狭めたりするのではなく、どの順序が来ても成功し得る既存試験とは別に、指定の順序を通らなければ失敗する試験を置いた。いずれも通常の lib、製品コードの動作変更なし。

## F11・n1・RUST-X2：別 ID で「不在から開始」

`server/tests/subject_body_connected_tests.rs` の `body_distinct_concurrent_starts_keep_one_owner_and_reject_foreign_targets` は2要求を実際に競合させ、予約と所有者の単一性、両 ID の再送と別対象への拒否を検査する。`receipts.len() + superseded == 2` は2件とも受付でも1件拒否でも成立する。`body_same_request_concurrent_start_stop_outcome_and_restore_preserve_subject_data` は同一 ID、`store/feature_worker_launch_tests.rs::feature_singleton_other_operation_saves_alias_to_original_allocation_and_full_input` は別 ID の保存側が主担当。いずれも入口の不在判定と予約の間に公開を挟み、公開後の新規 ID と区別することまでは強制しない。

`server/subject_body.rs` では新規の不在要求が既存の所有者を見れば失効だが、既に不在を確認した要求の予約が他の要求と合流する場合がある。そこで追加した `body_distinct_absent_starts_only_bind_if_admitted_before_publication` では、同じ DB・実 Runtime に接続する認証済みの一方の入口だけ既存の `BeforeReservation` で保留する。

1. `early` の到達時に所有者なし、予約0を確認。別 ID `publisher` が公開し、予約・割当・Worker は各1。
2. 公開後の `late` とその再送を **両方** 409 `superseded` と確認。所有者・予約・割当・Worker 数が変われば失敗。
3. `early` を解放。異なる2操作・呼出指紋が同一予約に結び付くこと、両方の応答と再送の本人 ID・受理・現所有者、再送後の割当不変まで要求して停止する。単に2回 HTTP 200 では通らない。元の無制御の競合検査も残した。

## #245 後発 Restore・n2・RUST-X3：失敗の確定を自律側が先に試みる

`worker_backend_restore_failure_tests.rs` の `profile_restore_failure_settlement_write_retry_preserves_completed_cause_without_execution` は自律側を止めて明示再送で故障を観測する。`worker_backend_restore_publication_tests.rs::autonomous_late_failure_settles_without_another_request` は遅着した Feature 失敗を自律確定する。どちらも **Binding 失敗の確定書込が失敗し、自律処理だけで確定した後、同じ要求を再送** する経路の検査ではない。[当時の期待が破れる順序](cases-245.md#後発失敗と修理)を、今回そのまま不具合と扱っていない。

追加した `profile_restore_failure_settlement_write_autonomous_retry_preserves_binding_receipt` は、実行開始後に factory を止めて単発故障を仕込むところだけ明示側と共通化した。実ストアで rename 前なら `PersistenceFailed`、後なら `PersistenceOutcomeUnknown`。Runtime ごとのテスト専用観測で継続処理自身の戻り値を取得し、同じ操作の `ReconciliationRequired`、rollback 確定失敗、Binding 原因・回収確認がなければ、後で rollback しても失敗する。

明示再送を使わず継続の終端を待ち、永続レコードの要求・操作・`RolledBack` receipt と原因、実行1回、停止・資源解放、遅延 session が閉じたことを確認する。再送結果は保存値と一致し、同じ ID でも観測 token を変えれば競合拒否。保存状態・回数の不変と、新しい復旧後の旧要求再送も確認する。故障を入れた事実と実際に消費された証拠を分けた。テスト専用の通信は通常ビルドに入らず、本番の書込・実行・継続条件は変更しない。

## F33

[停止応答](stop243.md)の専用返信・終了証明と、実接続の停止結果の検査を維持。旧 D1 の `unknown` なら今も検査に失敗する。受付・報告・join のどこで失敗したかまで識別できないことは、検出できないこととは異なる。今回、過去の原因を決め打ちした検査は増やしていない。
