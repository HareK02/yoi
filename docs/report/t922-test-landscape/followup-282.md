# T-921 #281–282｜外部grant fixtureの不要なGit準備を省く

外部grantの共通fixtureを使う13試験の33回中、別の実Workdirが必要なのはalias差替えの1回だけだった。残る32回の**テスト入力に使わないGit/source Workdirの作成**を省いた。独立したSQLite、永続Runtime・署名・loopback、WorkerとSession、cleanup入力と検査は残した。16枠の部分選択では順逆4組すべて、第290分割も選択全体も短縮。通常全体では順逆各1組で1.697秒・4.125秒短かったが、このホストでの観測差であり、保証される全体短縮量ではない。

## #281：通常と同じ16枠での段階計時

基点 `bf30a4f72452e756d40f8d0c17b06caa836b4aa8`。ローカル診断 `diag/t921-281@23a7e28fff2c95bdf7053c4bd1e5568c8c0c6648` で、代表3ケースだけに時計を追加。同じ通常runner・全8,930 Rust選択名・分割・既存ignored、588/588、runner内585.174秒（本体582.888秒、外側の準備build/docは別）。無計装のA/Bとは混ぜない。

|対象|実測と判断|
|---|---|
|外部grant・Server第290|51.143秒中、入力準備49.147、うち15回のfixture作成47.039。初回cleanupは1.774、うち15件のWorkerロック区間合計216µs。短縮候補は準備。待機・回収を削る根拠なし。|
|MR store競合|15.796秒中、20回の実DB fixture 14.480。barrier退出から遅い方の呼出が戻るまでの合計1.254秒はjoin区間に含む。独立2接続・admission barrier・1成功/1 Conflictは残す。今回変更なし。|
|Subjektivの一覧境界|16.476秒中、実APIの1,000 bind 15.358、上限内と超過の検査は合計0.013。逆順・失効履歴・他Subject/Workspace拒否・上限+1を減らさない。今回変更なし。|

この走では第290がServerの最後だが、そのケース実行中に後続45タスクが既に開始していた。末尾2ケース（MR store・Subjektiv第2）は約15.357秒重なり、両タスク終了差は約0.438秒。他時刻を固定して片方だけを短縮しても他方が残る。これは依存関係や実際の再スケジュール効果の予測ではない。

再現：別の隔離作業域で固定診断版、または基点と保存した `target/p281/instrumentation.patch` を使用。`target/p281/measure.sh` で後述と同じRust準備build、`doc.ts` でdoc準備、続いて `env -u LD_LIBRARY_PATH deno task test --jobs 16`。`target/p281/analyze.cjs target/normal-tests/<run-id>` で時計を回収し、rawの `294-*.stderr` / `464-*.stderr` / `509-*.stderr` と `.result.json` を照合する。元のrun IDは `target/p281/normal.id`、設定・具体コマンドは `target/p281/REPORT.md` と `*.meta`。時計と出力の負荷は未分離。`diag/t921-281` とこの一次証拠は変更せず、採用差分に入れていない。

## #282：準備の分解と選定

別ローカル診断 `diag/t921-282-fixture@3c7a0b2a9d22b57cca829fe7639177463b1b6139` では、代表選択の16分割（128名、既存ignored 1）を同時起動。第290内のfixture 15回は計 **32.622秒**。#281の47.039秒と負荷・計装・選択が違うので、比率で換算しない。

|準備|15回計（秒）|含むもの|
|---|---:|---|
|基礎fixture（内訳は次行）|25.421|DBから署名Runtimeの登録まで|
|基礎fixtureの内訳|9.505 / 13.174 / 0.268 / 1.228 / 0.325 / 0.177 / 0.026 / 0.716|順にDB open、Workspace API初期化、owner、署名/信頼準備、Runtime構築、identity bind・listener bind・binding永続化と再読取、router構成とlistener task起動、認証付きremote登録までの残区間。API初期化を純粋なDB時間とはしない。|
|追加のsource Git / Workdir|2.231|Git初期化0.203、実Workdir作成2.026、materializer bind等0.002。作成はAPI/Runtime往復込み。|
|Worker等|4.970|source読戻し0.009、profile公開0.329、実Worker生成4.057、Session seed 0.575（丸め）。|

13試験に横展開され、通常選択の13分割で33回反復される共通部。最大のDB/API初期化は独立な保存状態と実接続を作る。#275のDB案も測り直さず、まず独立性と無関係な追加Workdirだけを切り離した。通常の外部grant用fixtureで `LaunchFixture::persistent_remote()` を直接使い、同じRuntimeの `runtime_id` でWorkerを作る。alias差替えだけ従来の `with_source_workdir()` を通り、別の実Workdirを作ってprovider sessionを開く。Driveのsource削除と通常Workdir session closeも従来どおり後者を使う。製品コード、テスト名、timeout、既存期待値、runnerへの変更はない。

## 比較：無計装の固定A/B

Aは `bf30a4f72452e756d40f8d0c17b06caa836b4aa8` / tree `9dde151554b004893f7721980860f71b52a2da85`、Bは `b5c451f0958e31f22eaed0cce8ab4e3c22a07e88` / tree `6b3f07a4f6ac0f27e279d0b097ba6d9f24d6ee3f`。Linux x86_64（24論理CPU）、rustc 1.99.1 / Deno 2.9.8、既定feature、通常の隔離。`measure.sh` は `RUSTC_WRAPPER='' CARGO_INCREMENTAL=0 CARGO_BUILD_JOBS=8 CARGO_PROFILE_TEST_DEBUG=0 CARGO_PROFILE_TEST_STRIP=symbols CARGO_PROFILE_DEV_DEBUG=0 CARGO_NET_OFFLINE=true TMPDIR=$PWD/target/t` を設定。`env -u LD_LIBRARY_PATH` は各実行共通。準備済みcacheを残す。

部分比較は標準inventoryから該当13分割＋第289から逆順に3本追加した同一集合、各分割1 thread、隔離込み16枠で同時起動。A/BのServer testバイナリは同じ手順でbuildし、別名で保持・ハッシュを記録。順序 `A1 B1 B2 A2 A3 B3 B4 A4`（A1とB1の間に通常AとBの測定準備を挟む。2組目以降も同方向）。全8走で13/13の影響試験、選択128名中127成功・既存ignored 1。生ログのGit初期化は毎回A 61→B 29で、差32はfixtureの省略数と一致。

|組（実行順）|第290 A→B（秒）|16分割wall A→B（秒）|
|---|---:|---:|
|A1 B1|52.562 → 44.311|53.670 → 47.571|
|B2 A2|44.835 → 42.609|47.028 → 45.752|
|A3 B3|45.803 → 43.991|48.318 → 47.399|
|B4 A4|45.053 → 43.541|47.915 → 46.942|

共通部が13分割に及ぶため、`env -u LD_LIBRARY_PATH deno task test --jobs 16` でも A→B / B→A を実行した。通常runner内の秒は次のとおり。外側で準備したbuildは最初のA/Bで296.376/272.065秒、Aの再準備274.028秒。外側doc warmは初回A 125.895秒、B 20.330秒、逆順A 20.317秒（初回AのCargo準備は107.823秒、以後0.741/0.754秒）。準備条件に由来する差を改善分に足さず、build短縮も増加も確定しない。

|走順|runner内wall|本体|内側build / 列挙 / doc準備|Server延べ枠秒|第290 分割秒|
|---|---:|---:|---:|---:|---:|
|A-normal|578.215|575.939|0.821 / 0.685 / 0.704|7,884.925|64.284|
|B-normal|576.518|574.206|0.838 / 0.693 / 0.712|7,858.577|59.444|
|B-reverse|577.875|575.546|0.853 / 0.691 / 0.713|7,869.092|59.368|
|A-reverse|582.000|579.693|0.840 / 0.695 / 0.701|7,947.551|61.094|

通常でも第290は両組で短くなるが、末尾は4走ともMR storeで、Subjektiv第2も重なる。全体の観測差は小標本で、他タスクの並走や負荷も変動する。約2秒間隔の外部process標本では rustc/Serverを検出せず（順に0/287、0/286、0/287、0/289）、外部Denoは各標本で検出。1分load範囲は順に4.00–27.28、4.51–28.98、16.76–27.54、3.75–28.94。process名の観測はCPU使用率や競合なしの証明ではない。

## 保証と検証

- 15条件を一つずつ、新しいTempDirとDB・永続Runtime、署名付きHTTP、Server bearer、個別Workerで実行。失効・世代・未確認拒否・削除/未link/残存の観測・cleanup反復はそのまま。実Workerの実行動作に既存の決定的backendを使う境界も同じ。legacyの観測-only 7条件やRuntime応答喪失時の照会と再dispatchなし、alias差替えの別実session保護を代表選択で毎回確認。
- 4回とも通常588/588、失敗・timeout・取消・未到達0。同一の140 binary（全fresh）、Rust 583分割・8,872成功＋既存58 ignored、旧失敗の現担当78/78、doc 13成功＋既存21 ignored、Web unit/component・UX・tools 990/975/29/35成功。通常側に誤鍵・誤Workspace拒否、superseded generationの負例、Drive source削除・Workdir closeも含む。root `cargo check`（警告あり）、`cargo fmt --all -- --check`、`git diff --check` 成功。明示Server/Runtime E2E、他OS、CIは未実施。この文書追補はコード・runner・選択を変えないため固定Bの証拠を再利用する。

一次証拠：専用作業域 `target/p282/` の `*.meta` / `*.load` / `*.id`、`{A,B}-bin.sha256`、`run-{A1,B1,B2,A2,A3,B3,B4,A4}/`、`diag-D/`、`stages.patch` と `phase-summary.{cjs,out}`。通常の `.id` は `target/normal-tests/<id>/` の `summary.json`、`inventory.json`、各 `.result.json`・stdout/stderr を指す。`inventory.cjs` で台帳と棚卸しを追照合。再現する場合は新規ラベルを使い、各固定版で `cargo test --workspace --exclude yoi-e2e --no-run --message-format=json` のServer lib test成果物を控えてから、下の `cohort.ts` で同じ選択を実行する。通常比較は同じ版の準備buildと `doc.ts` でのdoc warm後に上記通常コマンド。診断Dはローカル固定版または `stages.patch` で同じ選択を実行し、`node target/p282/phase-summary.cjs target/p282/<new-output-dir-name>` で段階を合算する。

```sh
bash target/p282/measure.sh <new-label> 240 env -u LD_LIBRARY_PATH deno run --cached-only --allow-read --allow-write=target --allow-run --allow-env --allow-sys=uid target/p282/cohort.ts <new-output-dir-name> <absolute-test-binary>
```
