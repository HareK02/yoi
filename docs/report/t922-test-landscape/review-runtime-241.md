# T-921 #241：Runtime・Worker の効率判断

[旧表](inventory/review-coverage-fc9a1488a.json)の6行を `1a0eb9c70` で再評価した。**n4・5・12・13 は対象全体を判断（R）、n2・3 は部分判断（P）。差分は R +4、P −1、U −3**。R は[判定基準](review-coverage-fc9a1488a.md)上の調査範囲で、成功や改善の採用を表さない。

時間は[標準16並列の最終回 B2](build-runner.md#239serverの準備と並列数)（Linux、`4a5e93641`、判定版との差は報告2文書のみ）。`target/normal-tests/2026-12-16T09-36-18.073Z-35aa5bfe-9fe1-4640-9483-5bec5465a3eb/` の `inventory.json` と `summary.json` を `inventoryRef` で結び、旧表の計測回と選択名集合、B2 の各 shard と stdout の名前を照合した。以下は延べプロセス秒（内部1スレッド）。全体経過651.502秒への寄与や個別ケースの時間ではない。新規実測なし。

## n2 `worker-runtime/worker_runtime[lib]`　P → P　468.653秒

- 最大の26/28（37.208秒）では `worker_backend/sub_worker_runtime_recovery_tests.rs:578` が子の metadata・manifest・log の欠落／破損ごとに親子を作り、2世代開き直す。破損の隔離と親・健全な兄弟の保持が再起動後も続くかを見るため世代は削らない。
- 別に **`worker_backend_restore_failure_tests.rs:966` の Git 初期化だけ省く案**がある。共通の `with_seed`（256）は常にリポジトリ `g` を作るが、この pending head 修復では接続せず、同一 Session に一度だけ書くことを検査する。同:1113 は後から `g` を割り当てるので残す。
- 24/28（31.074秒）の未受理 ACK の9秒は仮想時計。`bba738983` の一致後だけの短縮、`fdd3a0b19` の cleanup 入場後に実際の join を250ms待つ負例を維持。`eb44e2c0d` の `worker_backend_restore_publication_tests.rs:576` は別操作の activation 前の receipt 不在と自律完了後の永続 accepted を区別し、再送で進めない。1/28（26.263秒）の `retention.rs:5385` は `c4d51b1f9` で一括生成済み。256 MiB 超、元の削除、公開読取での記述子257件と再実行時の同一 receipt は残す。
- 他の接続・復旧・回収の反復は未網羅。選択977中、保存結果は975成功、2 ignored（外部資料用と子プロセス用の補助）。

## n3 `worker/worker[lib]`　U → P　177.270秒

- 5/46（11.401秒）の `worker_flow_capture_tests.rs:217` は実 FS への40回の継続と本文18 MiB を経て圧縮。`c4d631e4c` 由来の旧証拠・現証拠を読み、未採用末尾・別 Session・未確定・検証中の追記を除く。**継続回数だけ**削減比較の候補。16 MiB 超の encode 拒否、同じ capture での検証、再取得時の追記と保存状態の復元を条件にする。`feature/background.rs:1647` の301秒、31/46（10.826秒）の `drive/backend_tests.rs:518` の期限は仮想。後者の読取不能と変更結果不明は統合しない。
- 40/46 の `worker.rs:19884` は失敗点×供給元交代で再取得・誤完了を検出。34/46 の `checkout_http_tests.rs:904` は実コマンドの終端再送と4 MiB 境界の UTF-8 分断を残す。`6080eb9f9` の古い checkout、`bb5634923` の別 Ticket 拒否は下流呼出し前、`c9056120a` の `controller_subject_release_tests.rs:492` は解放拒否後の通知 FIFO が責務。これらで他の builtin・復元・通信 fixture 全体の重複までは判断できない。

## n12 `worker/compact_events_test[test]`　P → R　17.628秒

- BQ 以降テストと補助は同一。`e8819c9a6` で Feature 化した圧縮を、模擬モデルと実ストアで検査。`compact_events_test.rs:598–2073,4071–4145` の初回有効化・分岐、候補生成中の追記、競合、書込失敗は別故障。`worker.rs:9022–9171` の元履歴照合→新 Segment 作成→metadata CAS→公開に対し、追記保持・競合先不変・旧側への継続を別々に残す。手動／開始前／要求中の進捗・取消、再発火と一時停止時の課金、`failure_diagnostics.rs` の403と模擬 timeout の原因保持も別。`GrowTool` の出力は再発火条件なので一律に縮めない。
- `SummaryInputFixture`（2082以降）は専用 FS と rewind で型付き履歴を復元し、冷起動ではない。保持両端・偽の要約・連鎖・入出力上限、Journal の世代固定・由来・同文別 metadata・供給元なしの要求前拒否を維持。**BP-E1 は比較候補**。3631 の20バイト語を32,768回から1,639回へ。フィールドだけで32,780バイトあり `feature/builtin/journal.rs:348` の JSON 上限を超える。警告1回、非漏洩、代替入力での続行、元履歴不変を要求。別の compactor 入力上限試験（3856）は縮めない。

## n13 `worker/controller_test[test]`　P → R　6.750＋5.506秒

- BQ 以降の本体・同梱試験は同一。`controller_test.rs:154–1968` の隔離パス検査、実ストア・Controller、起動失敗時の監視解除と close、所有外コマンド排除、出力遅延回復は残す。300チャンクは256件の通知容量超過用で、子の `sleep 5` は稼働中の確認後に取消す。役割別ツール、Journal の保存済み結果だけの再送、`subject_job_input_supply.rs` の圧縮前・後続 hook 後の権限取消は単なる登録確認では代替不可。
- **BP-E2 は正の待機に限定**。`65edd214e` の投影失敗時の保留と `c9056120a` の通知準備の直列化後も、`controller.rs:2539–2573,640–678` では RunEnd 後に次の入力を取り得る。2268・2287 の100msと貼付・ファイル4件の50msは、送信前に購読し、2004 の例に倣い同じ `last_finished_submission_request_id` の Idle まで期限付きで待つ。初期 Idle、TurnEnd、受信切断を完了にしない。4150 は終了でなく Paused を待つ。
- 受理とキュー永続化、再接続時の履歴・使用量、通知の合流／重複／拒否時の順序、peer・起動3方式・終了時の受付停止、Cancel 後の明示再開、出力前後の巻戻しは別々に残す。3402 の非起動確認や取消後に勝手に次へ進まない検査は削減対象外。

## n4・5：別名 bin の重複

- **n4 `worker-runtime/worker-runtime[bin]`　U → R　0.654秒**。`d994268a6` の `worker_runtime_bin.rs` は `main.rs` を include。BI から両入口と `connect.rs` は不変。Cargo の必須機能も同じで選択27名が完全一致。別名でのビルドは検査するが実行名での起動試験ではない。重複はあるが削減余地はこの1本分に限られ、別入口の検査を落とす変更は見送る。
- **n5 `worker-runtime/yoi-runtime[bin]`　U → R　0.638秒**。`main.rs:1301–1971` の引数・保存先は小入力。移行 dry-run 前後の同一性、信頼情報の権限・破損・上限・再読、旧発行者の有効／失効別の署名 ping は実ファイルや router が必要。`bd58a54fc` 由来の `connect.rs:516` は URL・表示・排他に加え、4件で個別の loopback と一時領域を使い、拒否時無書込、再読、応答喪失時の同一意図、鍵変更・失効を検出。固定待ちの反復はなく、鍵・receipt・障害状態は共有しない。
