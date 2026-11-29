# T-922: 全テスト領域の初回観察（2026-11-28）

これはT-921の改善対象を選ぶための**commit固定の分析記録**であり、現行仕様・成功台帳・schedulerではない。静的に分かった所属と、実行して分かった結果、まだ分からない箱を分ける。製品・fixture・runnerの最適化は変更していない。

## 基点と読み方

- remote `main` repositoryの`refs/heads/hare/develop`を観測し、`2b911594178df147b228dc158b8e297cdc445605` / tree `52bbaf1d6cb22c692baad71dac3c19f95a8ad04d`へ固定した。作成時ref/treeと一致。専用Workdir `001a224201521000002`、branch `work/t922-test-landscape`。T-920の`develop`とは別で、そちらの移行方針・dirty/cacheは採用していない。
- [証拠と再現条件](evidence.md)、[静的抽出方法](extract-inventory.mjs)、[集計](inventory/summary.json)を併読する。抽出物はこの基点の歴史的snapshotで、将来の正本は各Cargo/deno設定・ソース・実binaryの列挙である。件数を製品assertionや速度gateにしない。
- `S`は静的入口・所属の限定観察、`L`は実選択後の全名列挙、`M`は測定、`J`は改善要否の根拠付き判断。`I/V/R/P`は**将来の最適化**の実装/効果と故障保証検証/独立review/公開反映で、この文書MRのreview/公開とは別。未実行は`[ ]`のまま。
- case名一覧は[lexical Rust宣言](inventory/rust-declarations.tsv)、[JS登録地点](inventory/js-registration-sites.tsv)からソースへ辿る。これらはmacro展開・cfg・module到達・動的loop/stepsを解決しない。**8,742宣言や1,902登録地点を選択済み・成功case数とは呼ばない。** 全binary列挙の未完は下の`L`に残す。

## 全域の地図と規模

| ID・領域 | 静的に確認した規模/入口 | 実列挙・新規実行 | 分析・所属一覧 |
|---|---|---|---|
| RUST | 46通常package。全47 packageで180 Cargo targets、うち通常169（test flag 134、integration target 84）。通常対象の実binary数は未取得 | build/列挙/通常Rust実行は未実施 | [Rust領域](rust.md)、[targets](inventory/rust-targets.tsv)、[全Rustファイル](inventory/rust-files.tsv) |
| DOC | 通常46 library系targetがdoctest flag true。全workspaceのfence候補44（README/言語混在、実caseではない） | rustdoc未起動、実数・ignored不明 | [Rust/doctest](rust.md)、[fence候補](inventory/doc-fences.tsv) |
| WEB | 通常unitの明示104ファイル、Vitest globに70ファイル | 実登録/steps/実行時間未取得 | [Web等](web.md)、[JSファイル](inventory/js-files.tsv) |
| UX | 通常unit directory内5ファイル。明示synthetic browserのtask選択15ファイル | 今回未実行、実case不明 | [Web等](web.md)、[全task](inventory/entrypoints.tsv) |
| TOOL | 通常runner＋命名toolの2 testファイル、ほか明示検査script | **22＋5=27成功/失敗0**、実登録名は[結果](inventory/tools-observed.tsv)。8.483秒（Deno表示7秒） | [runner/生成](build-runner.md)、[証拠](evidence.md) |
| E2E | 1明示package、9 integration targets＋lib＋example、全71 lexical test属性（tests38/src32/example1） | build/実binary列挙/製品起動は未実施 | [E2E領域](e2e.md) |
| BUILD | root workspace外Cargo manifest 5、build.rs 2、Cargo examples33。これらを追加suite数に足さない | metadataのみ0.031秒、compile時間未測定 | [runner/生成](build-runner.md)、[内部manifest](inventory/auxiliary-manifests.tsv)、[依存候補地点](inventory/build-sites.tsv) |
| RUNNER | 通常`deno task test`の選択・分割・並列・隔離・回収・結果の保存 | production helperを通すtoolテスト実行済。ただしroot main全工程・全Rustでの照合ではない | [runner/生成](build-runner.md) |

全Cargo targetの内訳はlib43、proc-macro3、cdylib/rlib1、bin5、integration-test93、example33、custom-build2。これは**180 build単位の定義**であって180 test executableではない。93 integration targetsは通常84＋明示E2E9。通常runnerはmetadata件数で固定せず、Cargo artifactから実binaryを選ぶ。

## 固定チェック（初回の到達と完了条件）

下表の各セルは独立した固定ID。`S`完了条件は「入口と静的所属一覧、誤差・未把握、次の問いを記録する」であって「全意味論を監査した」ではない。その他の完了条件は以下の通り。

- `L`: 同source/featuresで実binaryまたはrunner登録名を列挙し、所属・ignored・動的展開・欠落/重複を照合する。TOOLだけは今回の2ファイル27名の実結果に限定。
- `M`: 外側build/内部build/準備/実行/待機/回収と全体wallを、cache/負荷/並列数付きで測る。TOOLだけは今回の2ファイルのcommand wallを限定測定済み、内部phase内訳はTOOL-X1へ残す。
- `J`: Mと保証境界から改善/不要/不明を理由付きで判断する。現時点の「先に測る」は優先順の提案であって改善不要の判定ではない。
- `I`: 選んだ改善だけ実装。`V`: 同条件比較と必要な認可・故障負例/取消/保持を検証。`R`: その改善の独立review。`P`: その承認sourceの通常公開/target反映証拠。効果のない案はJへ戻し、不採用を改善済みにしない。

| 領域 | 静的観察 | 実列挙 | 測定 | 改善判断 | 将来実装 | 効果/保証検証 | 将来review | 将来反映 |
|---|---|---|---|---|---|---|---|---|
| Rust | [x] RUST-S | [ ] RUST-L | [ ] RUST-M | [ ] RUST-J | [ ] RUST-I | [ ] RUST-V | [ ] RUST-R | [ ] RUST-P |
| doctest | [x] DOC-S | [ ] DOC-L | [ ] DOC-M | [ ] DOC-J | [ ] DOC-I | [ ] DOC-V | [ ] DOC-R | [ ] DOC-P |
| Web | [x] WEB-S | [ ] WEB-L | [ ] WEB-M | [ ] WEB-J | [ ] WEB-I | [ ] WEB-V | [ ] WEB-R | [ ] WEB-P |
| UX | [x] UX-S | [ ] UX-L | [ ] UX-M | [ ] UX-J | [ ] UX-I | [ ] UX-V | [ ] UX-R | [ ] UX-P |
| tool | [x] TOOL-S | [x] TOOL-L | [x] TOOL-M | [ ] TOOL-J | [ ] TOOL-I | [ ] TOOL-V | [ ] TOOL-R | [ ] TOOL-P |
| E2E | [x] E2E-S | [ ] E2E-L | [ ] E2E-M | [ ] E2E-J | [ ] E2E-I | [ ] E2E-V | [ ] E2E-R | [ ] E2E-P |
| build/生成 | [x] BUILD-S | [ ] BUILD-L | [ ] BUILD-M | [ ] BUILD-J | [ ] BUILD-I | [ ] BUILD-V | [ ] BUILD-R | [ ] BUILD-P |
| runner | [x] RUNNER-S | [ ] RUNNER-L | [ ] RUNNER-M | [ ] RUNNER-J | [ ] RUNNER-I | [ ] RUNNER-V | [ ] RUNNER-R | [ ] RUNNER-P |

64項目中、限定観察/実列挙/測定の10項目だけchecked。実装・改善率の10/64でも、全テスト把握率でもない。領域別ファイルで24個の未把握の箱を`*-Xn`へ分解した。したがって初回8領域→64段階項目＋24具体問い（88項目）、削除・統合0。X項目は全て未完で、親L/M/Jとの階層関係を持つ（別のテストケースとして加算しない）。新たな発見時にはIDを再利用せず理由と差分を追記する。

## 抜け・重複の点検と分担候補

- **所属軸と検証レベル軸を分けた。** 通常Rustのlib/integrationにもDB・HTTP・実子プロセス・Wasmがあり、全部をE2Eへ移して計上しない。E2Eのlib helperテストと製品利用場面も区別する。
- Webのunit104ファイルとcomponent70ファイルは選択設定が異なる。browserのsynthetic shell、実Backend auth browser、目視review scriptは同じ「browser成功」へ合算しない。通常runnerは前二つのうちunit/componentだけを含む。旧UIシナリオの存在の観察は新たな採用判断ではない。
- BUILDは横断コスト、RUNNERは制御契約でありRUST/WEB/E2Eのcaseを再計上しない。例えばWeb unit内のprofile schema生成はWEBのcommand wall内に含まれるが、BUILDでphaseを分離する。共有fixtureの初期化はprocessごと、独立DB/認可はcaseごとであり、OnceLockを全suite共通cacheとみなさない。
- [macro定義79地点](inventory/rust-macros.tsv)、cfg/test-support、ignored、手動entry、workspace外guest、wasm parity adapterを残した。数え漏れがゼロと証明したのではなく、静的抽出で解決できない範囲をL/Xへ分けた。

最初の分担は（1）RUST-L＋RUST-X1～3/DOC-L、（2）RUST-X4＋BUILD-X1～3、（3）WEB/UX-X1～6、（4）E2E-X1～4、（5）RUNNER-X1～3＋TOOL-X1～2。各返却物は領域ファイルの表に指定する。独立Workdirで調査できるが、同Runtime上の重いcompile/DB/ChromiumはCPU・メモリ・I/O競合条件を合わせて順番を調整する（新schedulerは作らない）。

次に有効なのは**一度完了できる有限枠で通常Rust artifact＋全名を得ること**、その後に重い共有fixtureの代表phaseを計ること。全Rust buildを短いtimeoutで繰り返して「ほぼlinkだけ」と推測しない。Web/UX静的照合はそのbuildと別scopeで並行可能だが、時間比較はT-920等の負荷を分離する。T-898の600秒超経路は配置済みと仮定せず、短い観察のgateにも使わない。

T-871等の旧成功や特殊leaf LLD/opt0診断は[既存report](../test-cost-2026-11.md)に保持する。今回そのprivate Workdir/logは読んでいない。採用済みcommitの祖先確認と現ソースの構造観察だけを再利用し、現targetの成功・改善率へ付け替えない。T-922の初回記録をT-921全最適化完了とはしない。

## T921の追観測（2026-11-28、source 252410ea）

上記はT922の初回snapshotである。次の有限区間で製品/testを変更せず、通常JS3taskを既存隔離/回収helperで測った。全体表の初回未実行記述を遡って書き換えず、追観測の到達を分離する。

| 対応固定ID | 追観測の実結果 | 全項目として残る範囲 |
|---|---|---|
| WEB-X1/X2 | Web unitはschema生成後TS2322で本文未到達。componentは70files/923登録、921pass/2fail＋2errors、実名を保存。初回20.787s、通常reporter warm6.931/7.144s | unit実名/steps、初回compile内訳、全helper帰属・根拠付き改善判断は未完 |
| UX-X1 | 通常unit5files/26pass、4.960s（warm4.140s） | 明示browser15/manual未実行・実登録未取得 |
| RUST-X1/BUILD-X1 | 既存exportによるbuild→list限定driverと条件/保存方法を具体化（未実行） | 全Rust compile/artifact/list/cache測定なし。配置済み長時間経路は未確認 |
| BUILD-X2/X3/RUNNER-X3/TOOL-X1/X2 | 既知8build群と生成/OnceLock/shard/報告の[共有図](shared-cost-map.md)を読取具体化 | 内部build/実root全工程・外側timeoutの新規実測なし。tool27は既存証拠再利用 |

[JS追観測の条件・失敗・再現と固定ID](js-observation.md)、[9 invocation](inventory/js-runs.json)、[949観測登録](inventory/js-observed.tsv)、[資産hash](inventory/js-assets.sha256)、[Rust preflight](rust-preflight.md)へ辿る。949はcomponent923＋UX26の登録数で、実行反復を加算しない。component同名4入力は出現番号で保持し、unit未到達を0件成功にしない。

64段階チェックは限定checked10/未完54のまま、24Xも全体完了には至らず未完。新固定ID追加0・分母増分0。WEB/UXの限定実列挙を、その全入口L/M完了や改善I/V/R/Pへ付け替えない。R-G01/02/04/07/08の全保証/cost監査は未完であり、24Xで全域の深掘りが終わったとも主張しない。

## 次の有限区間（基点bbe8989e、試験code660414d04）

[fixture履歴・新実測・棄却理由](js-observation.md#次の有限区間-fixture追随と棄却実験2026-11-28)、[R-G01〜09の保証/fixture/内部build/次実験](rust.md)、[32run](inventory/js-next-runs.json)、[1916実名](inventory/js-next-observed.tsv)、[cache実反証](inventory/fs-cache-negative.json)へ進む。古いfixture4fileだけを現契約に整合し、通常unit940/component923/UX26/tool27が新規pass。baselineの未到達/失敗は上書きしない。maxWorkers/threads/cache案は効果不足・環境未対応・誤成功反証により全て不採用、速度最適化の採用と効果は0である。

| 既存ID | 今回減った未知 | 残る範囲・判定 |
|---|---|---|
| WEB-X1/X2 | 通常104unit/940名・70component/923名、失敗の導入履歴、warm/準備診断、局所棄却比較 | helper/import全帰属・明示入口・初回内訳/Wasm単独/root同時条件は未完。計測経路修復≠最適化 |
| RUST-X2/X3/X4・RUST-J | R-G01〜09の主担当保証/代替/共有単位/内部build・規模と代表assertを読取で対応 | 全実名未列挙、全名への保証対応と現在phase費用/J全体は未完。R-G01/02/04/07/08をその他へ統合せず個別保持 |
| 他のL/M/J/I/V/R/P・24X | 通常JS/toolの1916登録はこの4suiteだけの実到達 | Rust/doc/root/E2E/browser/manual未実行。固定64項目10checked/54未完、24X未完、追加ID/分母増分0。今回fixture修復MRのreview/反映は将来最適化R/Pの達成ではない |

## 次のRust小対象（基点ed8aab32、code2c814f350）

[R-G06 workdirの実測・待機置換と保証](rust.md#t921次有限区間-r-g06の実測とstreaming待機の置換)、[全実行記録と除外](inventory/rust-workdir-runs.json)、[210登録/8 binary](inventory/rust-workdir-observed.tsv)を追加した。package204pass/6既存ignored、doc0、選択crate check/全Rust fmt成功。streaming1caseはconsumerがprefixとRunningを観測した後でproducerを解放し、同条件3対で約0.222→0.021秒。ただしlib全体/root全体wallの安定改善は未証明で、取消500msの陰性保証は維持する。全標準suite/workspace root checkは未実行。局所1caseをRUST-L/M/J/I/V/R/P全体の完了へ繰り上げず、固定64項目10checked/54未完＋24X未完/分母増分0を維持する。
