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
