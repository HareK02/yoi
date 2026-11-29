# Web / UX: 通常入口・明示入口・共有生成物

## event12のC返却：通常設定/cache群の局所判断

[診断](../../../target/t921-area-web/diagnosis.md)と[一次hash/実名照合](../../../target/t921-area-web/warmraw-evidence.json)を実読した。b0794e9/tree310bec55の初回/warm既存rawの再利用で、新test/buildではない。WEB-X1/X2の通常unit940実名・UX-X1の26実名・TOOL-X1/X2の27実名は旧TSVと重複込み集合一致、component70file/923成功はfile別件数一致までで、**最新923個別実名はunknown**。旧実名TSVを最新rawの全名出力へ読み替えない。

Subject採否は**通常4suiteの設定/cache候補群を現状維持**。maxWorkers4/8は悪化/明確効果なし、threadsはDeno未実装、fsModuleCacheは外部transform入力変更のfalse greenを理由に既存棄却を維持し、同案の追加実験は行わない。TOOLのtimeout/KILL負例とUXのowned process回収は維持する。速度改善I/V/R/Pの採用0であり、全Web・生成Wasm・明示E2Eの改善不要判定ではない。

残る問いはWEB-X3の合成startup409/502 unitとRust/API/protocol実接続・明示TS bridgeの主担当対応、BUILD-X3/WEB-X2のauthoring schema→saved Wasm最新性、UX-X1〜3の15入口/manualのAPI/protocol・synthetic・目視の帰属、TOOL-X2のCLI/CI/systemd前提。生成TS直接writeの具体辺は[Build/runner](build-runner.md)へ一元接続する。通常4suiteのsource/依存/lock/生成元/選択変更、同等条件で持続的遅延・失敗、または棄却前提を変える具体証拠が出た時に再判断する。transform累積割合や初回/warm差だけで再開しない。ローカル診断はGit公開/別clone可読を保証しない。

## WEB-S / UX-S: 実行種別の所属

[entrypoints.tsv](inventory/entrypoints.tsv)はroot/Web/UXのdeno.json全task40個をそのまま所属付きで持つ（testだけでなくbuild/generate/checkも含む）。[JSファイル](inventory/js-files.tsv)と[登録地点](inventory/js-registration-sites.tsv)はhelperや単なる`.test(...)`呼出しを含むlexical索引で、動的loop/steps・import先・生成validatorのstring/regexを評価しない。**登録地点数は実case数ではない。** `no-direct-task-reference`は未配線の断定ではなく、import/helper/手動入口の追加調査が必要という意味。

| 群 | 実選択の定義・所属一覧 | 保証/実境界 | 既知の費用・未測定 |
|---|---|---|---|
| WEB-G01 通常unit | `web/workspace/deno.json:tasks.test`の明示104ファイル。[JS一覧](inventory/js-files.tsv)のtask refsを参照 | API受信validator、model、routing、console、permission等のロジック/静的契約。HTTP fixtureでのshape/current stateと本番Backendの認可・永続化は別 | 先頭で`generate:profile-schema`を実行（Cargo内側build）。全unitの現在case数/実行時間は未測定 |
| WEB-G02 通常component | `vitest.config.ts`の`src/**/*.browser.spec.ts`に70ファイル | Svelte component/DOM/testing-library。`browser.spec`という名前から実Chromium/E2Eとみなさない | transform/起動/実行の並列累積時間とwallを分ける必要がある。今回Vitest未実行 |
| UX-G01 通常tool unit | `tools/web-ux/deno.json:test → deno test ... tests`。5ファイル: `auth_state_test.ts`, `cli_test.ts`, `lifecycle_test.ts`, `scenario_test.ts`, `subject_permissions_fixture_test.ts` | auth状態、scenario、CLI、redaction、owned process、Subject permission fixture。実プロセスを含むunitもある | lexical26地点、実登録/分岐/実行は今回未観測。26成功の旧報告を今回の成功へしない |
| UX-G02 明示synthetic browser | `tools/web-ux:test:browser`の明示15ファイル、`browser-tests/run.ts`経由 | production shellとsynthetic loopback HTTP/WS。各caseのHTTP/browser状態は独立。実Backend current認可やSQLiteではない | run.tsが開始時に一度production build、`WEB_UX_BUILD_ROOT`で共有。失敗結果cacheではない。今回未実行 |
| WEB-G03 明示browser/目視script | `web/workspace/deno.json:test:browser:*`、`tools/web-ux/browser-tests/*review*.ts`。全taskとliteral参照はinventoryへ。taskにないreview scriptも残る | activation/hosting/auth/permissions/drive/worker/Subject/MR等。syntheticか実Backendか、assert testか撮影/目視支援かを個別に確認する | 内部productionBuild/Chromium起動があり得る。全入口の実登録/目視は未実施。T921の方針は新UI操作E2Eの採用ではない |
| WEB-G04 明示backend contract | Webの`test:journal:backend-contract`、`test:worker:backend-contract` | Rust libの本番接続を実行してlogをTS checkerへ渡す。TS unit単体でBackend接続成功としない | Cargo build/DB/API実行＋log検査。通常root runnerに明示taskは含まれない（Rust側case自体の所属はRUST） |
| WEB-G05 明示live/systemd | root/Webの`test:ticket:real-api`, `test:drive:real-api`, root`test:workdir:systemd` | ignored real APIと実systemd/cgroupの認可・故障境界。稼働credentialを今回借りない | 今回未実行。0 selected/default ignoredを実契約成功としない |
| WEB-G06 cross-target/script | `crates/content-history/tests/wasm_parity.ts`、`tests/e2e/browser/{auth_sessions,native_passkey_migration}.ts` | 前者はraw Wasm実行adapter（通常Deno.testでなく明示run）。後二者は実Backend E2Eから呼ぶbrowser補助 | content-history native fixtureとWasm実行一致は別。E2E内browserはUX syntheticと重複加算しない |

上表は入口分類でありファイル数の互いに素な和ではない。例えば同一browser helperが複数taskから使われ、backend contractのRust caseは通常Rustにも所属し得る。case総数は各実invocationと完全名を観測してからdistinct/再実行を照合する。

## 共有helper/generatedと故障境界

- `tools/web-ux/browser-tests/production_build.ts`と`run.ts`は静的assetsを共有し、各browser/HTTP/WS stateを共有しない。個別のreview scriptには独自入口があるため、15ファイルの成功だけで全script確認としない。
- Web unitのWasm parityは`src/lib/workspace/config-source/generated/config_source_wasm{.js,_bg.wasm}`と型群を使用する。profile schemaは`manifest/examples/profile_authoring_schema`から`target/profile-authoring-schema.dcdl`へ生成。生成済みWasmのimport成功と生成元Rust再build/同値性は別。
- API型とvalidatorは`web/workspace/src/lib/generated/README.md`および各headerが所有する生成元を参照する。Server/API/Protocol/permission/error fixturesの変更はWEB/BUILD/RUSTの証拠にまたがる。生成物をテストが書き換える可能性があり、測定前後のdirty確認が必要。
- 同型のAPIケースでも401（認証）、403（現在認可）、stale/CAS/response-loss、unknown field拒否、origin、bounded body/cancelは異なる故障境界。UI modelで全field入力表を持つことと、Backendの現在Actor/DB/署名接続を持つことは代替できない。
- browserの見た目の確認は代表状態の画像を自分で見る別作業。今回描画は変更せず、画像生成/目視は未実施。既存browser screenshotや旧成功を今回の目視済みへ付替えない。

## 未把握の箱

全て未完。既存のfixtureを書き換えず、独立Workdirで対象を固定して返却する。

| ID/親 | 独立委任の問い | 返却証拠・完了条件 | 判断/境界 |
|---|---|---|---|
| WEB-X1 / L | 明示104 unitファイルとVitest70ファイルが何case/stepsを実登録するか。未参照ファイルはhelper/importか未配線か | selected files＋実名/steps/ignoredと全結果。`js-files`のliteral refとの差分を調査して帰属を確定 | importだけの実行を二重加算しない。regex登録地点をcaseにしない |
| WEB-X2 / M | profile schema生成・Wasm起動・Vitest transform/実行のどれが費用か | 内部Cargo外/内build、生成、runner wallとtest表示時間、cache/並列/負荷付き。dirty前後も返す | 現targetのDeno/lockfilesで測る。旧Web 897/870件の速度へ付替えない |
| WEB-X3 / J | API受信unit/Backend contract/実E2Eの故障担当と重複はどこか | boundary→主担当test完全名、認証/認可/CAS/unknown拒否/response lossの対照表、代替できない接続 | 全入力を上位HTTPで再試験する必要性と、必要接続を消す危険を両方示す |
| UX-X1 / L | UX directory5ファイル/explicit browser15ファイル/review scriptsの実選択と未配線は何か | directory/default list・task argv・実登録名・manual script一覧、not-runも残す | tasksにないreview scriptを勝手に通常suiteへ追加しない |
| UX-X2 / M | build-once資産と各browser/fixture/回収の現在費用は何か | build独立wall、各process/fixture/readiness/teardown、全体wall。buildの再利用元source/hashも記録 | 同時Chromium負荷は他Rust実験と調整。個別process合計を全体wallにしない |
| UX-X3 / J | synthetic browser、実Backend auth browser、目視支援の残る保証は何か | caller/代替HTTP/実Backendの接続図とassert/目視の区別、T921方針との差分 | UI操作シナリオE2Eの新規採用を本分析で決めない。実BackendはE2E-X2へ対応 |

## T921追観測の到達（source 252410ea）

上記の未実行記述は初回snapshot時点。追観測では[通常JSの有限実測](js-observation.md)へ実結果・未到達を記録した。WEB-X1はcomponent923登録まで、WEB-X2はtask/warm/schema wallと資産hashまで、UX-X1は通常5file26登録まで進んだ。Web unitはTS2322で本文未到達、componentは2fail/2errors。全項目は未完のまま。

WEB-X3/UX-X2/X3は[共有図](shared-cost-map.md)で接続/分類を補足するが、Backend契約の実認可・保存接続は今回未実行。通常component/UX unitをsynthetic browser15入口やauth E2E/目視の成功としない。UI操作E2E/browser/manual/撮影は実行していない。

## 次の有限区間: 通常入口の計測経路復旧

[次区間の履歴/修正/実測/棄却](js-observation.md#次の有限区間-fixture追随と棄却実験2026-11-28)で基点bbe8989eからテストfixture4fileだけを整合。660414d04の通常unit104file/940pass、component70file/923pass、UX5file/26pass、tool2file/27passまで新規到達した。[全実名/出現番号](inventory/js-next-observed.tsv)と[run/条件/失敗](inventory/js-next-runs.json)に保存。unit未到達とcomponent failureの旧記録は歴史的snapshotのまま残す。WEB-X1の通常登録数/step出力/ignoredは観測できたが、全helper/import帰属・明示入口未監査で全項目未完。WEB-X2は準備診断と局所実験までで、全体内訳は未完。

maxWorkers4/8は悪化/明確効果なし、threadsはDeno未実装error、fsModuleCacheは局所warm短縮があっても[外部transform入力のfalse green実反証](inventory/fs-cache-negative.json)があり不採用。現役Subjektiv positiveと退役memory補完非露出/authoring拒否を維持し、assert/skipや製品契約変更で成功を作っていない。計測経路修復を速度最適化へ計上せず、採用最適化/効果0、固定ID/分母増分0。
