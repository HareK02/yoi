# #287 の固定比較を辿る

[結果・判断・F06/F07](../followup-287.md)。公開物は要約と再計算に必要な選択規則・派生値のみ。生ログ、環境の絶対パス、バイナリは含めない。

## 保存runと終端座標

IDは通常runnerが出力した `target/normal-tests/<run ID>` のbasename。各runの `summary.json`（wall・結果）、`inventory.json`（実binary・分割・正確なargv）、`build.stdout`（Cargo artifact）、`NNN-*.result.json` と `NNN-*.stdout`/`.stderr` が元証拠。行番号は1始まりのstdout。`target` 保有者は下記で照合でき、他の読者は [results.tsv](results.tsv) から全588タスクの分割差・相対時系列・exitを確認できる。相対終了は result/summary ファイルの記録時刻差をrunner wallに足した推定、開始はそこからタスク秒を引いた推定。doctestでは準備を除いた実行秒を引く。実dispatchのタイムスタンプではない。

|走（実行順）|run ID|F06|F07|F07補足|
|---|---|---|---|---|
| A | `2026-12-18T01-19-58.148Z-1987c8d9-c38b-4908-a3d5-15dce0a114c7` |006:66 ok|008:16 ok|243:7 ok|
| B | `2026-12-18T01-31-19.087Z-772c0da3-2b2f-413d-ad81-555d6fecbdf4` |006:65 ok|008:4 ok|243:7 ok|
| Bʳ | `2026-12-18T01-41-31.822Z-78627c7b-c9bc-42e1-8968-9bcc56ecc24f` |006:65 ok|008:4 ok|243:7 ok|
| Aʳ | `2026-12-18T01-49-24.571Z-f11b918e-f82c-4bc5-968f-cf5b9029c489` |006:66 ok|008:16 ok|243:7 ok|

完全名：

- `server::tests::feature_initialization_connected_tests::new_job_and_same_session_restore_bind_locally_then_authorize_model_supply`
- `server::tests::feature_initialization_connected_tests::restored_job_with_revoked_policy_or_terminal_attempt_refuses_model_supply`
- `server::tests::subject_authorization_tests::subject_job_model_supply::signed_job_host_policy_origin_and_attempt_fences_stop_frozen_input_model_supply`

Bの唯一の失敗は `225-*-shard-221-of-307.stdout` の `server::tests::subject_authorization_tests::subject_body_connected::management_boundary::subject_successor_adopts_spawn_completed_during_body_replacement`。比較時の約2秒間隔load観測と監視wallは、計測Workdirの `target/p287/{on,off,off-reverse,on-reverse}.{load,meta}` に保持。

## 再現と照合

1. 専用Workdirで計測source `497ea34ff5c2b63302da03defc59589aad845f7d` を使う。通常runnerもこの版。必要に応じて本索引の `make-off.cjs` を別途取得する。`target/t` を作り、同じcheckoutで各走に `RUSTC_WRAPPER='' CARGO_INCREMENTAL=0 CARGO_BUILD_JOBS=8 CARGO_PROFILE_TEST_DEBUG=0 CARGO_PROFILE_TEST_STRIP=symbols CARGO_PROFILE_DEV_DEBUG=0 CARGO_NET_OFFLINE=true TMPDIR="$PWD/target/t"` を設定し、各コマンドを `env -u LD_LIBRARY_PATH` で起動した。必要物は事前にcacheへ供給。外側準備 `cargo test --workspace --exclude yoi-e2e --no-run --message-format=json` を別計測する。
2. A は `deno task test --jobs 16`。B は [make-off.cjs](make-off.cjs) を checkout root から Node で一度だけ実行し、作成された一時コピーだけで `deno run --cached-only --allow-read --allow-write=target --allow-run --allow-env --allow-sys=uid tools/test-p287-off.ts --jobs 16`。A→B→B→Aを互いに重ねない。診断コピーは生成物、通常runnerを置換せずcommitしない。用済みの診断コピーだけを削除。A/Bとも通常の軽量記録を使い、詳細markerやlibtestの個別時間出力は足さない。比較時は各走1300秒の外側制限、runnerによるsuite制限180秒。負荷・内部buildは別に記録する。
3. `node <証拠ディレクトリ>/compare.cjs <Aのrun dir> <Bのrun dir> <Bʳのrun dir> <Aʳのrun dir>` は**上の保存済み4走**の再照合。Rust名ごとの状態/集計、feature/profile、307分割の #284 との一致、残存名の順序/引数、doc/Web等の成功数を確認し、stdoutへ `results.tsv`、stderrへRust数・状態差とF06/07を出す。保存結果の失敗1件もassertするため、別の新しい4走の合否判定にそのまま用いない。秒値は別環境での再現保証ではない。

分類版：`classify.cjs` SHA-256 `c28a229bdd31fd8b7b2732f34657837663fab6585477cadd1c493b29bea07a3a`、`server-cases.tsv` `7dc51501b0a82c847aabbba12fd49ec12387348bca3894e43edae4147bcb645d`（いずれも[元索引](../evidence-284/README.md)）。測定時の一時runner SHA-256 `1afdba79ece67854693c5c7b719abcc06b513e0920a9698e7cab4c653ebcb17e`。一時runnerは通常の選択・分割を通した後に対象名を外すだけで、通常の入口・製品コード・恒久skipを変更しない。
