# Build・生成・内部build / runner制御 / tool

## event12のD返却：選択集合と名別statusを分離

[runner/内部build診断](../../../target/t921-area-runner/REPORT.md)を実読した。b0794e9/tree310bec55の既存初回/warm rawの読取集計で新test/buildではない。RUNNER-X1/RUST-X1は890artifact→134実binary/list→8415選択名→403Rust shard/inventoryRef/terminalの集合照合まで到達し、欠落/重複なし。単純1行parserの旧383曖昧＋`subject_process_child`子出力重複は[追加解析](../../../target/t921-area-runner/STATUS-RECONCILIATION.md)で解消した。親開始名と選択集合の各1回対応・親failure/ignored名・最終footer/exitの完全一致条件により、W/C各8415名の親case終端statusを照合しunknown0。新規fail名0/除去10/保持53、保持1caseはfailure mode変更で未分類。これは子OS回収や全保証の監査完了ではない。[候補検証の集計](inventory/rust-warm-status-summary.json)へ接続する。

Subject採否：BUILD-X2/R-G07のguest3target（executor24/service9/ticket2名）は**各1process**で、過剰guest-shard反復説は不支持。PDK二templateの共用target lock、Cargo/encode/package/Wasmtime compile/invokeは未分離で、各suite秒をcompile秒へ移さない。RUNNER-X2の初回duration固定FIFO余地26.655秒はwarm予測にしない（warm trybuildは各約1秒で旧tail前提が違う）。順序変更・jobs/threads増加を先行採用しないが、全runner改善不要の判定ではない。

BUILD-X3/B-G06の具体辺は `crates/config-source/src/lib.rs::tests::exports_typescript_contract` → ts-rs `export_all` → tracked `web/workspace/src/lib/workspace/config-source/generated/types/ConfigTreeSnapshot.ts` の直接write。warmの当該test成功、保存済み[整形patch](../../../target/t921-integrated/generated-format-initial.patch)とsourceを照合する根拠がある。Deno親のwrite=target制限はspawn済みRustのwrite制限ではない。出力隔離比較かcanonical formatterを含む生成規約かの所有判断は未決で、全generator再実行・TS復旧・性能効果認定は今回行わない。Web/生成側にはこの1辺を返し、別問題として重複登録しない。

RUNNER-X3の通常終了・最終sampleに残留観測子なしは、SIGKILL/OOM/保存不能/transport全fault実証ではない。BUILD-X1の外側447→0.971秒は準備差。DOC-X1/X2の所有/34実名・compile/lock残りは[RustのB返却](rust.md)、TOOL-X1/X2の設定/負例現状維持は[WebのC返却](web.md)へ接続する。全固定ID/分母は維持し、ローカル診断の別clone可用性を保証しない。

## BUILD-S: buildを外側と内側に分離する

外側Cargo test build、rustdoc、Web unit生成、trybuild、guest生成、E2E製品起動前buildは別のphaseである。外側がwarmでも内部buildが0になるとは限らない。[build-sites.tsv](inventory/build-sites.tsv)は`Command::new`/trybuild/includeの**候補地点461行**で、全部がcompile呼出しという意味ではない。下表は現ソースを読んで特定した入口。

| ID/所属target | 実行・共有構造 | 保証/コストの境界 |
|---|---|---|
| B-G01 通常Rust外側 | `tools/test.ts:rustBuildCommand`。Cargo全Workspace minus E2E、既定features/profile | Cargo artifact成功・実行・列挙は別。root test profile: SQLite2、Server1、sha2:0.11/decodal/serde_json2。assert/overflow checksは消さない。特別opt0/leaf LLDを標準へ付替えない |
| B-G02 build.rs | `crates/worker/build.rs`はprompts rerun宣言。`crates/worker-runtime/build.rs`はprofile archiveの同一production readerを使って組込み資源を検証 | metadataのcustom-build2。build-only許容parserではない。profile/prompt変更が依存再buildに波及する |
| B-G03 compile-fail/rename | agen/compile_failはtrybuild入力2件。api-macros/compile_failはtests/ui/*.rs。api-macros/renamed_dependencyは一時projectでoffline Cargo check | source API制約/diagnosticとrename解決。関数1件でも複数compileを持つ。rename側targetを`compile-tests/api-macros-renamed`に分離して外側Cargo lockを避けるが、費用は内部実行に含む |
| B-G04 PDK template | `yoi-plugin-pdk/template`がresources/plugin/templatesのtool/httpsを一時copyしてrelease/wasm32/offline build、WIT importsを検査 | 実template自立性・明示Host import。共有`target/sdk/guest`、case別fixture/log。compile省略でassert対象を消さない |
| B-G05 Wasmtime guest | plugin-runtimeのexecutor/service_component/ticket_componentが各guestをrelease/wasm32/locked/offline buildしOnceLockにbytes保持 | workspace外manifest3とtemplate2は[auxiliary manifests](inventory/auxiliary-manifests.tsv)。別guest target-dir、component encode/validate、production Executor compile/invokeはまた別phase。std/LLD等前提未確認 |
| B-G06 Web生成 | `generate:profile-schema`のCargo example、API型generator examples、config-source Wasm/TS生成、Protocol/permission/error fixtures | metadata examples33全てがtest実行ではない。`web/workspace/src/lib/generated/README.md`とheaderが所有元。生成が同じなら過去証拠再利用を評価できるが、deps/lock/features/harnessの変更も要確認 |
| B-G07 E2E内部製品 | harnessの通常製品3種とTUI/e2e-test、外部fixture準備 | [E2E記録](e2e.md)参照。test-supportとfeatureless製品を分ける。overrideで既buildを供給した時間と自動build込み時間を混ぜない |
| B-G08 明示cross-target/packaging | content-history wasm_parity example＋Deno adapter、`scripts/verify-wip-dependencies.mjs`、Nix/Docker | parityのbuildだけは実Wasm実行成功でない。WIP scriptはfull offline metadata解決のassertで今回未実行。flake checks.defaultはpackage、package.nixはdoCheck=false＋install smoke（help/実行ファイル等）で通常test suiteではない。CI workflowのtracked定義は今回見つからず、CI成功を主張しない |

### 通常runnerから見たkache

`.cargo/config.toml`は`build.rustc-wrapper=kache`、Cargo子へforceする`KACHE_CONFIG=tools/kache.toml`、checkout-local `.kache.local/{cache,runtime}`と空host configを定義する。`tools/kache.toml`はlocal-only、1GiB、auto GC/recovery/clean/share/seed/schedulerをoff、daemon publish/trust実行off等。設定の存在はcache hitや通常測定の実証ではない。

`prepareTestIsolation.wrapCommand`の通常実行側は`RUSTC_WRAPPER=""`/`RUSTC_WORKSPACE_WRAPPER=""`/`SCCACHE_DISABLE=1`、HOME/YOI/Git/proxyをchild namespaceへ隔離する。**外側compile preparationだけ**`compilerCache: "inherit"`でHOME/wrappersを元へ戻す。CARGO_HOME/RUSTUP_HOMEはtoolchain発見用に保持する。よって同じdeno invocationでも外側compileとdoctest/内部Cargoのcache条件は同一とは限らない。環境`RUSTC_WRAPPER`等の優先も確認する必要がある。

今回kache executableの存在と設定、実行環境を観測したがCargo compileは行っていない。tool testはfake wrapper文字列を入れて**隔離/継承のcontract**を検証したのであり、kache hit率・daemon・通常build速度の測定ではない。特別profile結果も採用しない。

## RUNNER-S / TOOL-S: callerから結果まで

通常production入口はroot`deno task test`→`tools/test.ts::main`。これを次の実経路として静的照合した。

1. child専用所有directory/namespaceを準備し、metadata、Rust外側build（上限1800秒）。build失敗なら列挙・他suiteへ進まない。
2. Cargo `compiler-artifact/profile.test/executable`を採用しexecutable pathで重複除去。binary sizeを実行順のhintにするが選択からは除外しない。
3. 各binaryをcrate cwdで`--list --format terse`。unknown行/duplicate名/非zeroを失敗とし、空binaryは正当。ignored情報はlistにないため**保持して通常libtest既定に任せる**。1 binaryでも列挙失敗ならpartial selectionを実行しない。
4. Serverは16、worker/worker-runtimeは36予算かつprocess内1 test-thread。その他は72名以下ならそのまま、それより大きいtargetは36予算でround-robin exact名分配・process内2 threads。sort順やshard数の変化をcase欠落/重複と区別する。
5. Rust shards＋doctest＋Web unit/component＋UX unit＋tool unitを`mapConcurrent`へ。既定`min(8,max(1,ceil(cpus*4/3)))`、明示`--jobs 1..64`。これはtop-level上限でありCargo/Web/Runtime内部の総process/CPU上限ではない。
6. `execute`はdetached Linux process group、live stdout/stderr保存、suite180秒timeout・取消でTERM→1秒後KILL、close/drain上限5秒。leader exitだけでgrandchild回収済みとしない。直接childのclose/reapと子孫のOS/親によるreapは別。自らsetsidした子孫は対象外。
7. queued cancellationはspawnしない、activeをdrainしてhandler解除。SIGINT130/SIGTERM143、timeout124、非zero/spawn/log errorを結果へ保存。`inventory.json`にselected namesとbinary/shard index、per-command result、summaryにbuild/discovery/execution秒/失敗を持つ。executionは**build後のlist時間も含む**。全invocation wallやmetadata/isolationは別途測る必要がある。

今回このproductionの`rustTestCommands`/`discoverRustCommands`/`shardRustCommand`/`prepareTestIsolation`/`execute`を直接使う`tools/test.test.ts`を実行し、**22件成功**。実子の成功/非zero、grandchild group timeout、TERM非応答のKILL/reap、spawn failure、実listing保存、unknown/nonzero list拒否、親SIGINT/SIGTERMとqueued nonspawn等が結果まで接続された。命名検査toolの5件も成功し計27件。実名・結果・表示時間は[観測一覧](inventory/tools-observed.tsv)へ保持した。これはroot mainが実Rust全binaryを漏れなく実行した証拠ではない。

toolの追加入口にはroot`test:runner`（runner1ファイルのみ）、`tools/check-state-contract-names.ts`の全repo静的検査がある。通常tools/unitはrunner＋命名tool testの2ファイル。WIP scriptとUX CLI unitは別の所属であり、toolと呼ぶだけで27件に足さない。

## 未把握の箱（全て未完）

| ID/親 | 独立委任の問い | 返却証拠・完了条件 | 判断・依存 |
|---|---|---|---|
| BUILD-X1 / M | 通常Cargoのcompile/link、kache、cold/warm、内部buildの実条件/支配時間は何か | effective wrappers/flags/linker/features/jobs・cache前後と別phase wall。coldは専用scopeの新規targetのみ、共有cache cleanupなし | T920等のCPU/RSS/I/O競合を記録。診断LLD/opt0と標準を別表にする |
| BUILD-X2 / L,M | trybuild/guest/templateの実入力集合、共有target lock/OnceLock反復の費用は何か | 入力ファイル名/manifest/target-dir、実内部Cargo argv/結果/時間、LLD/std前提、shard跨ぎの反復回数 | 同型caseでもcompile-fail diagnostics・WIT・owner/receiptの異なる保証を保持 |
| BUILD-X3 / L,J | 全生成元とnative/Web/Wasm/goldenの一致検査がどこまで配線されているか | header/生成元→出力→test/check commandの対応、現source生成差分・dirtyと未配線一覧 | 調査なしに全generator再実行で生成物/fixtureを変更しない。Web/normal/E2Eの二重計上を避ける |
| RUNNER-X1 / L,V | 実Cargoの全artifact→全名→shard→terminal resultに欠落/重複はないか | 標準root実行のinventory/result exact名機械突合。ignored/失敗/未到達を分け、summaryと全体wallを照合 | unit fixture成功を全Rust照合へ外挿しない。RUST-X1と共有1回のbuild/listを再利用 |
| RUNNER-X2 / M,J | top-level jobsと内部並列・DB/Runtime競合/分割偏りの支配項は何か | 同source/cacheの軽い通常反復、代表遅いshard/caseと全体wall、wait/cleanupの区別、複数jobs比較の負荷条件 | time予算だけ延長して高速化としない。並列時間の和をwallにしない |
| RUNNER-X3 / L,V | 実suite失敗/取消/親異常/外側command timeoutで結果と回収がどこまで残るか | 標準経路での有界fault/取消結果、owned process group/PID消滅・未実行queue・partial summary/transportの照合 | 現unitで通常groupを実証済みだがsetsid逃走は契約外。T898の600秒超経路は配置/利用可能性を別確認 |
| TOOL-X1 / M,J | 27成功のcommand wall8.483秒のtypecheck/起動/実子待ち/検査の費用はどう分かれるか | 同条件のsuite別/phase別再測定と故障保証対応。現在はDeno表示7秒との粗い分離しかない | 4秒/2秒のtimeout/KILLケースを理由なく短縮して検出力を落とさない |
| TOOL-X2 / L,J | 命名検査/WIP検査/任意systemd等が何を選び、CIへ実際に接続されるか | 各入口選択・前提・結果、CI定義または未配線の証拠。live/systemdは前提診断して個別実行 | ローカル27成功はCI実行済みではない。新CI/gate追加は本記録scope外 |

## T921追観測の共有境界

[8build群・生成・runner共有図](shared-cost-map.md)でBUILD-X2/X3/RUNNER-X3/TOOL-X1/X2の読取を具体化した。内部trybuild/guest/template/Chromiumの実行は追加していない。tool27成功はE-T1を再利用し、新しい実測とはしない。[JS実測](js-observation.md)は同じprepareTestIsolation/executeを通したが、root mainのbuild/discovery/shard/terminal全突合は未実行。通常JSの部分実測をRUNNER-L/M/V全体や最適化I/V/R/Pへ外挿しない。

## 239：Serverの準備と並列数

**RUST-X4 / RUNNER-X2：24論理CPUの標準全体で、同じ434実行単位の待ち時間を平均99.650秒（13.1%）短縮。** 12→16枠で準備と処理を重ねた効果であり、fixtureの反復数・延べ時間・マシン負荷を減らしたわけではない。初期化を減らす案とは分けて測った。

### R-G05：何を繰り返しているか

起点 `fc9a1488a` に一時計測だけを加え、Server libの57、47、1、2、5、8、12、31、39、56、78、96をこの順と逆順で投入した。直前に増加の大きかった先頭付近、減った31、繰り返し遅い群と隣接群を含む。標準inventoryの各16名・単一thread・180秒・同じ隔離とexecute、計192名。処理段階をInstantで測り、`--nocapture` と25msごとのstdout観測、GNU timeを併用した診断。4回とも12 shardの終了コードはすべて0。各回192名選択、190成功・0失敗・2 ignored（12・78で各1）。名前の観測にはignoredも含むため、成否は各shard末尾の集計で確認した。標準全体の数字には混ぜない。

| 枠・投入順 | 監視込みwall秒 | process延べ秒 | user+sys秒 | API準備内のopen / storage / recovery 延べ秒 | 57全体 / うち57.7概算秒 |
|---|---:|---:|---:|---:|---:|
|12順|84.78|672.0|324.6|47.19 / 41.41 / 63.58|83.37 / 27.35|
|4逆|168.14|570.0|308.1|36.04 / 27.72 / 46.54|65.77 / 20.46|
|4順|169.72|567.5|310.4|33.58 / 26.04 / 46.64|70.33 / 20.32|
|12逆|86.61|703.7|327.3|55.44 / 44.60 / 71.02|85.60 / 28.24|

- `WorkspaceApi::new_with_startup_recovery` の各区間を毎回153回観測。openは設定DB・秘密情報サービス・署名照合、storageは投影接続・登録・採用・authority、recoveryはDrive採用後からAPI構築と起動時復旧までを含む。各回の初期化で別途 `prepare_connection` が新規メモリ13・ファイル54・既存ファイル175回（API外も含み上表と重複）。順序を変えても12枠の方が遅いのは57だけでない。1は12枠34.8/34.7対4枠27.3/26.1、47は79.8/84.5対68.1/73.4秒。3区間だけで平均108.3→161.6秒程度、CPU時間の増加だけでは延べ時間の差を説明できない。I/O・スケジュール待ち等を含む競合と整合するが、個々の待ち要因は分離していない。
- 57.7は `unchanged_binding_authority_changed_before_invocation_receipt_denies_stale_insert`。12順で10回合計：peer 0.35、独立fixture 23.54、操作準備1.26、gate到達0.88、権限変更0.21、解放後結果待ち0.28、検証0.48、明示cleanup 0.03秒。残りは暗黙Drop・観測差等。4順ではfixture 17.02、gate 0.82、結果待ち0.25、cleanup 0.03秒。短縮余地の中心は準備だが、別の権限変更や保存済みreceiptを次の負例に持ち越せない。1件の準備を仮に半減しても12順で約12 process秒。これを全体wallから引かない。
- [前回](rust.md#rust-x4consumer前後の所有db照合2026-12-16)の12枠同士の比較ではServer 154本中95本が増加。1–12の延べ357.84→449.01秒に対して、同じ旧版 `d5e028623` でも外側準備条件の異なる2回で449.59と366.64秒だった。今回も無変更対照で変動する。並列度による増幅は再現したが、過去の個別増加を所有DB変更や特定の外部負荷に帰属できない。

### 標準全体での対照

Linux、rustc 1.99.1、Deno 2.9.8、既定features・通常test profile、同一Workdir・cache、offline、wrapper・incrementalなし、dev/test debug=0、test strip=symbols、Cargo jobs8。`env -u LD_LIBRARY_PATH deno task test`、JとP1/P4は `--jobs 16`、Cは `--jobs 12`。suite 180秒、build 1800秒のまま。時刻は2026-12-16 UTC開始。時間は標準runnerの秒、延べはServer libだけ。A1は診断除去後のdoc再準備を含みwarm比較外。

|開始・記号|source|枠×Server上限件数|build / 列挙 / doc準備|実行|wall|Server延べ / 最長|成功/失敗|
|---|---|---|---|---:|---:|---:|---:|
|07:35 A1|`505f2b679`|12×16|0.671 / 1.069 / 128.638|758.190|888.657|7776 / 96.5|434/0|
|07:50 A2|同上|12×16|0.917 / 0.742 / 0.735|745.817|748.281|7673 / 99.4|434/0|
|08:02 J1|同上|16×16|0.887 / 0.744 / 0.743|591.915|594.359|8089 / 98.9|434/0|
|08:12 P1|同上＋P|16×20|0.847 / 0.727 / 0.725|573.202|575.567|7800 / 122.9|403/0|
|08:22 P2|A2＋P|12×20|0.885 / 0.719 / 0.752|739.282|741.705|7588 / 120.2|403/0|
|08:35 P3|A2＋P|12×20|0.888 / 0.737 / 0.793|748.153|750.644|7592 / 127.4|403/0|
|08:47 P4|A2＋P|16×20|0.898 / 0.724 / 0.797|648.664|651.156|8870 / 141.2|402/1|
|09:00 J2|`ea4c4ead5`|16×16|0.974 / 0.736 / 0.758|615.100|617.640|8437 / 102.3|434/0|
|09:11 A3|同上|12×16|0.908 / 0.732 / 0.750|763.159|765.618|7899 / 97.7|434/0|
|09:25 B1|`4a5e93641`|16×16|1.047 / 0.767 / 0.782|671.810|674.478|9223 / 112.6|434/0|
|09:36 B2|同上|16×16|0.939 / 0.729 / 0.750|649.011|651.502|8888 / 110.5|434/0|
|09:47 C|同上|12×16|0.926 / 0.756 / 0.784|757.127|759.662|7827 / 95.9|434/0|

- **撤回P**：16→20件ならServer libの起動と隔離準備は154→123回。process内で1回作る空schemaも最大31回減る。診断の新規メモリ準備平均約0.9秒を仮置きすると約28 process秒規模で、個別DB・起動時の認可検証は残る。12枠A2/P2/P3で差が反転し、16枠P4では最長が141秒に伸び、別群で失敗も発生。単独効果と期限余裕から採らない。前回のschema拡張も再導入しない。
- **採用案**：上限16件のまま、24論理CPU以上で既定12→16枠。A2→J1と逆順J2→A3でそれぞれ同一sourceの全体が短縮。12枠で約7700–7900 process秒を占めるServer群全体の実行窓に効き、同じ仕事量なら単純計算で約160秒の余地があるが、競合が増す。最終A3/B1/B2/Cでは、準備済み12枠平均762.640秒に対し16枠662.990秒。A3からの差は `defaultJobs` とテストだけ。最終版だけでもCとの差は85.184/108.160秒。stdout作成時刻とprocess所要から推定したdoc準備後のServer最終終了は順に約692/611/590/687秒。逆にServer延べは平均7863→9056秒、57も94.92/112.59/110.55/95.89秒。**同じ並列数での短縮や省資源化ではない**。既定値を変えた効果であり、同居負荷・CPU数の異なる環境は未検証。小さいhostの既定値と明示指定は維持。
- 共通準備は `cargo test --workspace --exclude yoi-e2e --no-run --message-format=json`。診断用 `--lib` 326.932秒、除去後334.201秒、後述の失敗再現と試験修正の `--lib` は15.480/13.669秒。runner変更でRust再buildなし。反復wallは毎回のbuild込み。診断・試作費まで1回で償却できたとはしない。

### RUNNER-X1/X3と[145対象](review-coverage-fc9a1488a.md)への差分

- **29 Workdir（Pのまま）**：P4で `exhausted_budget_finishes_without_receiver_and_keeps_timeout_cancel_distinct` のterminal待ちが5秒で失敗。`pump` はquota前に1枠を予約し、短いreadにも1枠を使う。8枠は必ずしも64 KiBではない。実子の1バイト出力ごとにqueue長を確認して次を許すと、旧quotaでは65536バイトのterminalが届かず再現。P4のread分割そのものは未記録。製品のbackpressureは正常で、試験の前提を修正した。
- `ea4c4ead5` は受信なしの試験で8回の短いreadに8バイトのquotaを対応させ、満杯を直接確認。1 MiB＋stderrの排出、終了・task回収後に初めて受信、timeoutと取消の区別を保持。実パイプの64 KiBは受信ありのbyte会計試験に追加、8個の満長bufferと受信なしの破棄は既存slice版pump試験が担当。製品・期限・ignore不変。transport対象25成功・6 ignored。
- **141 tools/unit（Rの差分再確認）**：既定境界と明示12を検査。分割、内部thread、隔離、失敗・取消・回収、計時は不変。`deno task test:runner` 30成功。実Cargoと負例、親signalと子回収の接続は引き続き必要。外側基盤の全障害を検証したわけではない。**1 Server libはPのまま**。製品・共有fixtureの準備手順は変わらず、他IDの意味判断を時間差で変更しない。
- 全行で140 binary・8922選択名の集合一致。Pだけ398 shard、他429で各割当も同じ。列挙・選択・各stdout・inventoryRefを照合し重複/欠落・runner timeout/取消なし。B1/B2/CはRust 8864成功・58 ignored、doc 13成功・21 ignored、Web unit 990、component 975、UX 29、tools 35成功。旧55行の現73名は3回とも個別ok。明示E2Eは未実行。
- 同Workdirの資料は `target/normal-tests/2026-12-16T*/{summary,inventory}.json` と各stdout、`target/p239*.meta`、`target/p239/{marker.patch,pack.patch,red.patch,all.audit}`、`target/measure/diag239{p3,q1,q2,p2}`。初回の診断起動はshellパス誤りで未実行、修正後のp1は出力取得時の認可基盤エラーで途中終了（12本のterminalなし）。プロセス消滅とログを確認後、別名p3で取り直した。いずれも成功・短縮に算入しない。

次の候補はfreshなAPI準備のうち起動時復旧で実際に繰り返すDB処理。登録や認可を飛ばさず、既存DBの復旧、fresh DB、処理対象なしの走査を区別した上で再評価が必要。全体の費用対効果は未検証。
