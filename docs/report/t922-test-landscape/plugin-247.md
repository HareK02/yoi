# T-921 #247｜Plugin の権限変更を検出するまで

[全体の増分](delta-247.md)と違い、ここでは**繰り返し重い処理**を調べた。2ケースが各約27秒を費やすのは TLS の鍵生成ではなく、経路・条件ごとに独立した API・権限・Worker を10回ずつ準備するためだった。API の初期化が最長だが、空に見える DB の復旧を止める案より、起動後の認証設定がもう一度 DB を開いている点を先に比較する。

## 診断：同じ16本、内部を再計測

`f3d5e3606`（A）、[環境](cost241.md)は Linux・24論理、通常 features、既存 cache。`target/p241/run` の環境・容量監視、`cargo test --workspace --exclude yoi-e2e --lib --no-run --message-format=json` 298.183秒。`target/p247/marker.patch`（差分 SHA-256 `b5f8d92d72e7a9d12fdf922140eb8604cb69beb4d709d5651eb343651e806a05`）で `Instant` の区間を記録。`bash target/p243/part diag247hot 104,58,48,57,40,38,29,11,96,56,103,5,8,47,121,1 - 16`。各1スレッド、180秒上限、通常の隔離、`--nocapture`。256成功、外側92.059秒。`target/measure/diag247hot/s*.stderr`、`node target/p247/cost.cjs`。以降の比較では計測差分を除去した。

[前回](cases-245.md)の準備26.893 / 27.156秒に対応する今回は28.273 / 28.946秒。別実行のため秒数を転記せず、マーカーの負担・I/O・他の分割との競合を差し引いていない。以下は `queued_receipt_authority` のローカル・リモート × 変更なし・ポリシー・Feature・body・親の10回分ずつ、経過秒の和。s57 は effect、s58 は invocation。番号は1始まり。

|区間|s57|s58|
|---|---:|---:|
|`Peer::new`（うち一時領域と openssl）|0.458 (0.453)|0.366 (0.361)|
|`Fixture::new` 全体|27.815|28.580|
|　うち `test_api` まで|16.713|18.125|
|　Runtime 登録 / Subject 作成|0.623 / 0.506|0.617 / 0.501|
|　梱包 / upload / install|0.690 / 1.012 / 0.112|0.639 / 0.943 / 0.113|
|　設定確定 / Worker 作成|1.033 / 2.747|1.018 / 2.755|
|　Runtime 参照・鍵生成・要求認証設定|3.210|2.816|
|　ポリシー / 実行者照合と plan|0.369 / 0.797|0.295 / 0.757|

内訳には関数の入口前やローカル変数の破棄等を含まない。`test_api` 内は [#241 の区間](cost241.md)を再使用。代表16本で `new_api_fixture` が DB 不在から終端まで進む記録147回、Plugin の `with_package_setup` が plan まで進む記録51回（要求認証等14.511秒、API 81.617秒）。両集合は重なる。全体への外挿はしない。

|API 内の主な区間|s57 の10回|s58 の10回|代表147回|
|---|---:|---:|---:|
|store 準備＋登録|2.174|1.970|31.475|
|設定 DB・秘密・署名等（open 区間）|3.885|4.752|53.543|
|投影・Feature・authority 等（storage 区間）|4.079|4.781|42.756|
|Runtime 除去・Subject 削除復旧|5.262|5.144|64.320|

最後の行は初回の所有照合・作成・移行も兼ねる。既存 DB の再開と区別し、製品の復旧・移行、新規 DB の作り方や登録処理には手を入れない。TLS の信頼や実接続、梱包検査も残す。s104 の実公開拒否・復旧、s48 の実 Journal・Chat は[別の待ち](cases-245.md)で、ここでの準備短縮とはしない。

## 比較対象と保証

`server.rs` のテスト用 `configure_runtime_request_auth` は、起動済み API に Runtime を設定するだけなのに、毎回 `SqliteWorkspaceStore::open_for_test` で同じファイルに対し Host catalog の再オープン、schema 準備、移行継続の確認、別 executor の作成まで行っていた。`WorkspaceApi` は同じ `config.database_path` に対する `config_store` を既に持つ。新規 fixture でもこれは `connect_prepared_fixture` で物理所有を検証する別接続で、既存 DB の起動時は通常の `open` を通る。候補はこの API 自身の store に同じ binding を書く。再オープンを試す場面ではない。認証等の全秒が再オープン費という意味ではない。

- `store.rs::upsert_workspace_runtime_binding` の検証、鍵の正規化、即時トランザクション、置換と確定はそのまま。各回ごとに別の一時 DB・鍵・peer・Subject・Worker。異なる試験間や旧 binding と現在の権限間で状態・成功結果を共用しない。
- `server_plugin_runtime_binding_tests.rs` で受理直前のゲート、同一 binding の確認、旧要求の拒否、invocation 数不変・effect receipt と接続0、変更なしの成功、再許可した policy での同じキーの成功を維持。鍵変更・同じ鍵の再有効化・ABA の場合も旧要求拒否と現在の要求成功を区別。サーバー解放と明示 shutdown は変えない。
- 再起動や drift は `store_test_support.rs` の `api_fixture_reopen_rejects_schema_drift_instead_of_replacing_the_database` と `api_fixture_databases_isolate_writes_and_reopen_persisted_rows` が担当。接続間の commit 可視性と外部キーは `prepared_fixture_connections_observe_only_committed_writes_and_keep_foreign_keys`。補助関数は他の署名要求でも使うため、局所計測とは別に通常全体で検証する。

## 採否と残件

**今回は測定結果だけを残し、高速化案は未採用。** 診断開始前に別のビルドが見えなくなったことを確認して実行したが、終了後に再び Cargo・rustc が動作。比較用の準備に入る前の確認でも、いったん見えなくなった直後に別ビルドを検出し、実行前に止めた。診断中の外部負荷の有無も保証できない。容量停止ではない。`target/p247/auth.patch`（手元のみ）は `configure_runtime_request_auth` の `SqliteWorkspaceStore::open_for_test(&api.config.database_path).unwrap()` を `api.config_store` に替える試作。計測用変更ともども source から除去した。手元の Server lib は診断用のままなので直接実行せず、次回はマーカーなしの準備 build から始める。

次の局所比較は通常の s49–64 の各8番目（0始まりの `.7`）をそのまま16枠で投入し、対照→候補・候補→対照の順で、後の対は投入順も逆にする。各回新規隔離、内部1スレッド、詳細計測なし、通常の軽量記録あり。s57/58、鍵交換を含む s55–58、16本全体の延べと最長を別に判定する。短縮を再現するまで採らない。採用時には他の署名要求への影響と最終の `env -u LD_LIBRARY_PATH deno task test --jobs 16` も別途確認が必要。新規の対照・候補 build、効果比較、通常全体は未実行で、差引き利益は不明。15:51の不明回の代わりに成功を補っていない。

受入条件1・2は [#245 の採用と反復](cases-245.md)に、今回の処理別測定と未採用の区別を追加。3・4・6の通常全体と個別検出は実行コードに変更のない15:41の記録を参照する（[残る不足](gaps-247.md)）。今回の診断は全体でも失敗解消の新証拠でもない。5の独立判定と反映は今回の報告差分についてのみ MR で確認する。T-921 全体の完了や、今後のコード変更の承認ではない。
