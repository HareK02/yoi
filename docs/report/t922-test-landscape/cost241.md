# T-921 #241｜RUST-X4：起動時の復旧と空DBのコピー

**16枠のままServerの準備負荷を下げる案は今回不採用。** 復旧のうち重い区間は新規DBの初期化も兼ねる。既存DBを含む走査の一律省略はせず、fixtureだけの分割待ちを減らして比較した。製品・移行・並列数を変更せず、残した実行差分は[F01](f01-241.md)のみ。

## 起動の診断（通常の軽量計測とは別）

`1a0eb9c70` に `server.rs` の一時計測（`git diff` SHA-256 `0659f058da236397f25f8aeeed76f79c9f1fe0d1400736987fce01252efd185e`）を加えて workspace の `--lib --no-run` 317.406秒。準備中に別途F01の編集があり、診断binaryは全32終了行で選択＋除外が旧2,449名であることを確認した。F01の検証には使わない。#239と同じ保存inventoryのServer libを標準の隔離・実行関数で16枠、各180秒上限、直列libtest・`--nocapture`。ケース構成を替えたためD1対D2の速度比較ではない。

- D1：shard 57,47,1,2,5,8,12,31,39,56,78,96,92,103,113,121（1始まり）。92.210秒、256選択、252成功・[F33の失敗1](stop241.md)・3 ignored。
- D2：先頭12本のうち96を92に置換し、既存DBの復旧を含む20,33,34,35の各6番目を追加。83.592秒、196選択、194成功・0失敗・2 ignored。両回timeoutなし。

`new_api_fixture` の入口でDBの有無を記録し、同プロセス内で `new_with_startup_recovery` の終端までを区間ごとに `Instant` で計測。直接起動（D1 41、D2 25）は新旧を推定せず除外。下表は**延べ秒**。初回の空schema生成、DB待ち・実行枠待ちや計測負荷を分離していない。各区間はSQL単体ではない。

| 起動 | 回数 | store準備＋登録 | 設定DB・秘密・署名 | 投影・Feature登録/採用・authority | grant・Workdir | Runtime除去＋Subject削除復旧 | Job通知・backend・Journal・Ticket復旧 |
|---|---:|---:|---:|---:|---:|---:|---:|
|D1 新規|158|41.163|63.107|48.918|0.288|77.794|0.586|
|D2 新規|133|35.175|36.999|29.957|0.166|53.805|0.465|
|D2 再開|5|2.136|1.149|14.425|0.011|0.035|0.059|

- 新規の除去・削除復旧は約0.45秒×291回。`subjektiv_deletion::recover` は一覧が空でも `open_subjektiv_store` で権限を更新し、Feature DBの所有確認、初回作成、移行、`store_scope` の束縛を通る。旧DBの約7msとの差を単純な走査削減余地とはみなさない。WorkspaceのDBがないだけでは別ファイルの初期状態も証明できない。再開時のauthority検査も削らない。次はこの区間の初回所有権確立と繰返し照合を分け、実際の初期化・不正なDBの拒否が残る案だけを比較する。
- 新規の最後の4処理は合計約1.05秒。全省略でもこの標本では小さく、復旧の検出を損なう。設定DBと投影等は合わせて約179秒だが別接続・物理所有・署名の検証が必要で、接続統合は見送った。
- 新規store準備＋登録は約0.26秒×291回。`store_test_support.rs` の不変な空schemaはコピー完了まで施錠済みで、128ページごとの1ms休止は他の書き手に譲れない。仮に毎回4休止なら約1.16延べ秒＋施錠待ちへの影響。実ページ数や休止回数は未分離。API以外のメモリ・ファイルfixtureにも効き得るので、`Backup::run_to_completion` の128だけを `i32::MAX` に変えた（B、競合時の待機は維持）。DBごとの設定、接続、所有、commit、再開時の通常検査を変えない。小さな見込みなので全体のばらつきと区別できなければ採らない。

## 標準全体（2026-12-16 UTC）

Aは `a580273b41664d2ac7da0b0b04bdd4e6fb13d68d`（tree `816ed68f8abbe966c1b6f6ff2518d35e01e14900`、実行コード `705579834`）。BはAに上記差分（SHA-256 `576544fcc36cc1da2ac47c963ba245c374711b70ad8f34156a2ea0a29b3e023d`）。計測後の追記は報告のみ。Linux、論理24、rustc 1.99.1、Deno 2.9.8、Node 24.22.3、通常features、同一targetとcache、`RUSTC_WRAPPER='' CARGO_INCREMENTAL=0 CARGO_BUILD_JOBS=8 CARGO_PROFILE_TEST_DEBUG=0 CARGO_PROFILE_TEST_STRIP=symbols CARGO_PROFILE_DEV_DEBUG=0 CARGO_NET_OFFLINE=true TMPDIR=$PWD/target/t`。`cargo test --workspace --exclude yoi-e2e --no-run --message-format=json` を別実行（A準備308.383秒、B298.086秒、A復帰314.294秒）。初回全再構築の費用ではない。A準備後のServer lib `--test-threads=1 cleanup_retention_` は2成功、4.02秒。

全行 `env -u LD_LIBRARY_PATH deno task test --jobs 16`。軽量記録あり、詳細markerなし。秒、全体はrunner wall、延べは `summary.results[].seconds` の和でCPU時間ではない。Serverはlib 154本。doc準備を要したA1はwarm比較から除外する。

| run / 開始UTC | build | 列挙 | doc準備 | 実行 | 全体 | Server延べ | 全434延べ |
|---|---:|---:|---:|---:|---:|---:|---:|
| A1 10:42:34 |0.811|0.804|121.786|625.169|748.652|8550.37|9977.44|
| A2 10:55:12 |0.909|0.711|0.783|628.024|630.498|8532.89|9910.32|
| B1 11:11:00 |0.557|0.768|0.813|627.899|630.118|8545.93|9911.31|
| B2 11:21:47 |0.900|0.734|0.746|605.662|608.112|8293.45|9565.49|
| A3 11:37:22 |0.694|0.712|1.048|611.255|613.802|8291.83|9634.29|

warm平均はA622.150→B619.115秒（−3.035秒、約0.49%）。順逆の隣接比較で0.380/5.690秒差だがA同士で16.696秒違い、Server延べは平均8412.36→8419.69秒、両対とも増加。再build約300秒を相殺できる反復利益とも判断できず撤回した。#239との時刻・選択名の違う結果を対照にしていない。

- 5回とも434/434成功。Rust 140 binary、8,923名（8,865成功・0失敗・58 ignored）、429実行。listと `selectedNames` の集合・重複、`inventoryRef` 一対一、stdout名前・最終footer・終了を照合。#239最終回から消失0、Server libにF01書込1追加（2,450名）。[旧55行](../t921-history55-20261216.md)の主担当＋補足73名と追加1名は全回個別ok。診断中のF33失敗の解消証明ではない。
- 他5単位はdoc 13成功・0失敗・21 ignored、Web単体990・component 975・UX 29・tools 35成功。通常の未到達・timeout・取消なし。明示E2Eと他OS、外部CIは未実行。既存Server libで選択され、別jobの追加なし。A3後 `cargo check`（警告あり）、`cargo fmt --all -- --check`、`tools/check-state-contract-names.ts` 成功。
- 手元の照合元は `target/normal-tests/2026-12-16T<開始時刻>*`（時分秒の区切りは `-`）のinventory・summary・個別ログ、`target/measure/diag241d{1,2}`、`target/p241/`（差分・集計）、`target/p241*.meta` 等。別cloneには含まない。
