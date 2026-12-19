# T-921 #243：初回の所有確認と再照合、16枠固定

**同一の新規APIの中でロック対象の証明を共有する案は撤回。** 通常全体には短縮方向の差があるが、狙ったServerの局所比較は2対とも逆方向。残した実行差分は[Shutdownの修理と試験](stop243.md)。速度比較の両側で修理は共通。

## 初回と反復

`bf7d70b9f` に一時診断（`target/p243/diag.patch` SHA-256 `a576743b74e8ba103d231b82b50a740c8d76a59f3bc74a51434a4d4cc64dd15a`）。`target/measure/diag243many`、下記16本の `--nocapture`、253成功/0失敗/3 ignored。`*.stderr` の `cost243`（成功区間のμsを合算、経過秒）。同時実行・計測出力・内包あり。足し合わせたり削減可能なwallと扱ったりしない。

|feature-storageの区間|初回 件/延べ秒|反復 件/延べ秒|
|---|---:|---:|
|`lifecycle_lock.rs` 当該managerのscope証明なし/あり、lock完了まで|819 / 145.031|138584 / 27.112|
|うち証明取得まで（OS lock前）|819 / 144.903|138584 / 9.430|
|`lib.rs` host lookup後の未登録/既登録、接続前まで|254 / 50.377|366 / 0.282|
|Feature未束縛/既束縛から初期化まで（移行等を含む）|199 / 106.379|5332 / 10.042|

初回は物理ファイルが新規とは限らない。特に別managerは同じパスでも再確立する。consumerは122672回、操作前70.756秒、後4.945秒、操作込み348.406秒。権限、移行、差替えや操作後の不明を検出する前後照合は外せない。[前回](cost241.md)の復旧全体やschemaコピーに戻らず、初回確立の重さと新規fixture内の複数openを根拠に以下を選んだ。全819件が削減対象ではない。

## 対照と結果

A `5712419c8cbce0f4f62d9826c50f9bc3d9fef485`（tree `a8b252473992397955918f3d7356c994e327f069`）、B は A + `target/p243/B.patch` SHA-256 `66b90f362a0d97cd551a83076d474ab8938502154c5f2d57f5336714e3d122ef`。Bのみ `PreparedFixture` に `FeatureStorage` を渡し、config と本体の接続は別々に開き、同一managerの固定したディレクトリとlockの証明を再利用。取得ごとのlock・ファイル同一性・所有確認は残す。別API・再起動に持ち越さない。製品側の初期化を変更せず、案を戻して差分なしを確認した。

Linux 24論理、rustc 1.99.1、Deno 2.9.8、Node 24.22.3、通常features、同じtargetとcache。`target/p241/run` で `RUSTC_WRAPPER='' CARGO_INCREMENTAL=0 CARGO_BUILD_JOBS=8 CARGO_PROFILE_TEST_DEBUG=0 CARGO_PROFILE_TEST_STRIP=symbols CARGO_PROFILE_DEV_DEBUG=0 CARGO_NET_OFFLINE=true TMPDIR=$PWD/target/t`。事前 `cargo test --workspace --exclude yoi-e2e --no-run --message-format=json` は A/B/A に各378.114/334.499/311.480秒（外部計時、差分buildで初回比較でない）。

局所は `target/p243.ts`、A0のServer shard 57,47,1,2,5,8,12,31,39,56,78,96,92,103,113,121（1始まり）と逆順、16枠。`target/measure/p243local{A,B,B2,A2}`。順に外側wall / プロセス延べ秒は **74.685 / 726.469、79.201 / 791.752、82.397 / 824.342、79.919 / 799.992**。各255成功・0失敗・1 ignored。最初のAは観測スクリプトがs113の `- should panic` を1件数えず終了1。16プロセスの終了0とstdoutで照合、以降は名前検出を修正。個別の推定時間は使わない。診断は別の旧選択表で同番号、同じ名前集合ではない。

通常 `env -u LD_LIBRARY_PATH deno task test --jobs 16`（上限2600秒）。`target/p243{A0,...}.meta` 等と `target/normal-tests/2026-12-16T<UTC>*` の `summary.json`（suite別秒数）、`inventory.json`、各stdout/stderr。秒。wallはrunner内、延べはRust通常429本とその内数のServer154本。doc準備は実行外。

|回 UTC|build|列挙|doc準備|実行|wall|Rust延べ|Server延べ|
|---|---:|---:|---:|---:|---:|---:|---:|
|A0 12-33|0.929|0.839|198.209|614.996|815.066|9624.47|8400.25|
|A1 12-48|0.911|0.743|0.739|602.035|604.500|9410.54|8221.32|
|B0 13-09|0.831|0.807|120.400|599.602|721.714|9406.52|8196.23|
|B1 13-21|0.923|0.765|0.755|588.586|591.104|9225.81|8024.56|
|B2 13-31|0.864|0.728|0.729|607.142|609.539|9514.40|8222.28|
|A2 13-50 取消|0.440|0.732|115.545|521.271|638.058|—|—|
|A3 14-01|0.850|0.732|0.727|614.204|616.579|9612.90|8378.10|

- A2は容量監視で17,532,764,160 bytesを観測しSIGTERM、146成功・288取消（未到達を含む）、timeout 0、終了143。結果・回収を確認し、中断時の大きなretention一時fixtureをtar.gz、過去に退避した自分の計測用実行ファイル2本をzstdで可逆圧縮・照合。ログを残し16.23GBまで戻してA3を新規実行。中断とdoc再準備を含む回は比較から除外。
- warm A1/A3 対 B1/B2 は平均wall **610.540→600.322**、Server延べ **8299.71→8123.42**。両対で減るがwall差は各側の振れ幅未満。局所の逆転もあり、共通準備の短縮として実証できない。ホスト負荷は固定できない。
- 取消以外の6回は各434/434、timeout・未到達なし。`target/p243/{audit,names}.cjs` で140 binaryの列挙、分割・実行と照合。Rust 8924名＝8866成功・0失敗・58 ignored、#241 A3から脱落なし、追加はShutdown反例1。doc 13/0/21。最終 A3 は Web unit 990・component 975・UX 29・tools 35成功。[旧55行](../t921-history55-20261216.md)の主担当55＋補足18と[F01追加](f01-241.md)・[今回の反例](stop243.md)計75を各完走の個別 `ok` に照合。過去の原因・未証明欄は引継ぎ。明示E2E・他OS・外部CIは未実行。
- 最終 `cargo check`（警告あり）、`cargo fmt --all -- --check`、`deno run --allow-read --allow-run=git tools/check-state-contract-names.ts` 成功。Aからの追記は報告のみ。
