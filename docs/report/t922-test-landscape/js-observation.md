# T921 区間D: 通常JS 3 suiteの有限観測（2026-11-28）

## source・証拠・判断

測定したsourceは `252410eae17bfa165d0710492da0adac6a7d0f24` / tree `6018d16e1f48d5c088bcd1ee8c9e2da07b30be93`。製品/test/lock/feature/profileを変更せず、通常taskを既存 `tools/test.ts` の `prepareTestIsolation` / `execute` で実行した。これは高速化前後比較でも標準全suiteの実行でもない。記録branchは `work/t921-js-observation`。

- [実行記録](inventory/js-runs.json) は9 invocationのcommand/cwd/exit/timeout/秒、正規化summary、raw logの相対path・bytes・SHA-256を保持する。
- [実名と結果](inventory/js-observed.tsv) はcomponent JSON reporterの923登録とUX初回の26登録。再実行をcaseへ加算せず、同名登録は `name_occurrence` で残す。949行は別suiteの観測登録で、通常全test成功数ではない。
- [資産hash](inventory/js-assets.sha256) は事前からあった44 tracked lock/API/Wasm資産の前後一致と、生成schemaの実測hash。最後の `target/profile-authoring-schema.dcdl` だけは今回生成し、cloneには含まれない。[生成元/設定hash](inventory/js-sources.sha256) は同sourceのschema生成元2ファイルとCargo/runner/task/Vitest設定6ファイルを識別する。
- 元の[静的JS一覧](inventory/js-files.tsv)・[入口](inventory/entrypoints.tsv)は更新していない。snapshot基点は `2b911594…` のまま。252410eaとの差分はreport19filesだけである。

## 実行結果

全invocationは同時suite数1、180秒上限、TERM→1秒→KILL、close/drain上限5秒。timeout/cancelは全て0。`execute.seconds` はtask childのspawnからclose・結果保存前まで、outerはdriver全体のBash time。driverSecondsは隔離準備から結果受領までである。

| invocation | execute wall / outer wall（秒） | 実結果・到達 |
|---|---:|---|
| Web unit初回 `deno task test` | 27.617245 / 27.679 | exit1。schema生成成功→104明示fileのtypecheck→TS2322。test本文の実名/steps/ignoredは未到達（0件実行を0件成功としない） |
| component初回 `deno task test:component` | 20.787357 / 20.825 | exit1。70files、923tests中921pass/2fail、さらに2 unhandled rejection。表示Duration19.14秒 |
| UX初回 `deno task test` | 4.959555 / 4.997 | exit0。5files/26pass、fail/ignored0、step出力なし、表示4秒 |
| component JSON inventory | 6.981248 / 7.021 | exit1。同923登録/921pass/2fail。reporterだけ追加して完全名を取得 |
| schema warm1 | 0.228885 / 0.268 | exit0、同schema hash |
| schema warm2 | 0.222751 / 0.261 | exit0、同schema hash |
| component warm1（通常reporter） | 6.930670 / 6.968 | exit1。同70files/923tests/921pass/2fail/2 errors、Duration6.37秒 |
| component warm2（通常reporter） | 7.143713 / 7.182 | exit1。同70files/923tests/921pass/2fail/2 errors、Duration6.55秒 |
| UX warm | 4.140034 / 4.179 | exit0。同5files/26pass、fail/ignored0、表示4秒 |

最初の通常3suiteは逐次実行だが、間に読取・結果観察を挟んだため、個別wallの和を全区間wallとはしない。標準rootの全体wall・build/list/executionは未測定。比較sourceは同じ252410eaで、source変更による速度差はない。component初回とwarmの差はcache/初期化/負荷条件の差を含み、JSON reporterの回も通常reporterと別条件。最適化の短縮率へ換算しない。

### 実名・重複・ignored/stepsの境界

component JSONは70 `testResults`、923 `assertionResults`。JSONの `numTotalTestSuites=73` はnested suiteを含むため70filesと別である。pending/todoは0。componentにDeno stepという単位はない。

`file + fullName` は920種類だが、`journal-page.browser.spec.ts:133–166` の `test.each` は同名 `empty, zero search, denied and no Journal remain distinct` を4回登録している。この4入力をdedupeしない。正規化TSVの `name_occurrence=1..4` は実JSON順の同名出現であり、新しい製品case IDではない。最初の正規化検査が同名なしと仮定して失敗したため、実ソースのparameterized登録へ照合して修正した（suite failureの追加ではない）。

UXは5fileの26実名が全て出力され、明示ignored0、step出力0。browser15/manualの実登録/stepsは未観測。Web unitはtypecheck段階で停止したので、104fileの静的選択を実登録名に置換しない。Denoの `--no-run` や `--no-check` で埋める診断は行っていない。

## 条件・phaseと測定汚染

Linux、24 CPU、約62GiB、swap0（T922環境記録）。今回Rust1.99.1/Cargo1.99.0/Deno2.9.8/Node24.22.2。開始load5.40/9.95/11.72・available48,079,420KiB、後半load4.85/7.25/10.23。同host上の他作業のCPU/RSS/I/O寄与は未分離で、無負荷baselineではない。補助Workerはcommandなしの読取のみで、重buildを重ねていない。

- 開始前 `target/debug`・schema artifact・Web `node_modules`・`.svelte-kit` は未存在。hostのCargo registry/compiler/Deno/npm/OS cacheは消しておらず、完全coldとは呼ばない。
- 元環境 `RUSTC_WRAPPER=sccache0.19.0` に対し、今回3taskは通常実行側と同じ空wrappers/SCCACHE_DISABLE=1・各子HOME/YOI/Git/proxy隔離。CARGO_HOME/RUSTUP_HOMEは通常場所を維持。profile/features/Cargo jobs/RUSTFLAGSは追加しない。schemaは通常Cargo dev example、外側Rust test buildではない。
- driver起動だけ `env -u LD_LIBRARY_PATH` とした（既存T922 tool測定と同じDeno起動条件）。root全体を起動せずmetadata/build/discovery/他suite競合もない。標準rootの同時実行と同条件の証拠ではない。
- Web unitの初回wallにはnpm初期化・schemaのCargo compile/run・Deno typecheckが含まれる。live stream timestampを取っていないので初回schema compile秒を独立分離できない。warm schemaの0.229/0.223秒を初回27.617秒から引いてcompile費用を推定しない。
- component初回表示はenvironment74%/transform16%/setup4%/tests4%/import2%、70workersのstartup約4.23秒/worker。warmはtransform64–66%、累積transform66.87/72.25秒と表示するが並列worker累積であり6.37/6.55秒wallへ加算/割合変換しない。isolate:false/fsModuleCacheをrunnerが提案しても今回は設定変更・採用していない。
- UXの `forced cleanup terminates a TERM-resistant descendant` は表示約3秒。owned process/reap保証のための待機で、短縮を実装していない。表示時間は丸め値で内部phase stopwatchではない。

Web unit→schema→`crates/manifest/examples/profile_authoring_schema.rs`→`manifest::profile_authoring_schema_source`→`target/profile-authoring-schema.dcdl` がnative/Wasm parityの準備経路。出力SHA-256は `d7d2f93a62f1492c0195ea96585d23f8e77ec23331c03da3cd81a40273d16ccf`、初回生成後/warm2回とも同一。生成済Wasm/TS/APIの44 tracked資産とlockは前後hash一致・製品dirtyなし。生成元Rustの再build/生成API全check/Wasm再生成は未実施なので、hash一致をそれらの成功にしない。

## 失敗の観測とscope境界

| 観測 | 一次箇所・原因の確度 | 分類/扱い |
|---|---|---|
| Web unit TS2322 | `test/worker-startup-backend-contract.ts:23` の `feature_connections: {}` と、generated `worker-launch-api.ts:22` の `FeatureInitializations` array型の不一致 | 固定基点252410eaで実再現。型エラー自体は確定、契約変更/fixture追随の履歴起点は未分類。実行本文へ未到達 |
| component2fail＋2rejection | `objectives/[objectiveId]/legacy.browser.spec.ts:16–19` がasync load結果をawaitせずredirectを期待、`+page.ts:24` で `parent is not a function` | 固定基点で通常reporter3回/JSON1回同じfailureを実再現。どの変更が契機か未分類。製品/fixture修理は今回scope外 |

製品/test/lockは今回不変であり今回の記録変更による回帰ではないが、無関係な既存失敗として免責したり標準成功へ繰り上げたりしない。親 `2b911594…` と製品treeは同じでも、そのcommitで再実行したとは主張しない。最小履歴観察ではworker API生成型に `e74573028` / `ca8aac031`、legacy loaderに `c562cad04` / `d0a8c9645` が現れた。これは原因commitの確定ではない。

## 再現command・正規化方法・ログ可用性

3通常commandはそれぞれWeb cwdの `deno task test` / `deno task test:component`、UX cwdの `deno task test`。JSON追加回だけWebで `deno task test:component --reporter=json --outputFile=../../target/t921/component-cases.json`、schema追加回はWebで `deno task generate:profile-schema`。選択設定/実taskは[entrypoints](inventory/entrypoints.tsv)と各deno.jsonを参照する。

一時driverはroot cwdから以下の既存exportを呼び、3taskを一つずつ実行した。現状この断片を起動すれば実taskを実行するため、読取確認だけなら起動しない。

```ts
import {
  execute, installCancellationHandlers, prepareTestIsolation,
  resultSummary, SUITE_TIMEOUT_MS,
} from "../../tools/test.ts"; // target/t921/内へ置く場合
const root = Deno.cwd();
const mode = Deno.args[0] as "unit" | "component" | "ux";
const task = {
  unit: { name: "web/unit", command: "deno", args: ["task", "test"], cwd: `${root}/web/workspace` },
  component: { name: "web/component", command: "deno", args: ["task", "test:component"], cwd: `${root}/web/workspace` },
  ux: { name: "web-ux/unit", command: "deno", args: ["task", "test"], cwd: `${root}/tools/web-ux` },
}[mode];
if (!task) throw new Error("unknown suite");
const id = `${mode}-${crypto.randomUUID()}`;
const output = `${root}/target/t921/${id}`;
await Deno.mkdir(output, { recursive: true });
const isolation = await prepareTestIsolation(root, id);
const cancel = installCancellationHandlers();
try {
  const result = await execute(await isolation.wrapCommand(task, mode), {
    output, label: mode, timeoutMs: SUITE_TIMEOUT_MS, signal: cancel.signal,
  });
  console.log(JSON.stringify(resultSummary(result)));
  Deno.exitCode = result.code;
} finally { cancel.dispose(); }
```

呼出しは `env -u LD_LIBRARY_PATH deno run --allow-read --allow-write=target --allow-run --allow-env --allow-sys=uid target/t921/observe-js.ts <mode>`、Bash timeout210秒（3回まとめた短いwarm観測は600秒）で外側に回収余裕を取った。Bash timeのouter/user/sysはSessionに保持、CPU user/sysをwallへ合算しない。実driverはcodeblockに環境/結果JSON保存とJSON/schema用modeを加えた一時ファイルであり、新しい常設runnerではない。最終driver SHA-256は `7b09de5d6b474b088afc84aae3f8323899b6209b0253b025a817804da645161c`。

正規化はJSONの各 `testResults[].assertionResults[]` からfile/fullName/status/durationを抽出、UXはANSI除去後のfile見出し/実結果行から抽出した。tab/newlineはエスケープし、file+fullNameごとの出現番号を残す。Web unitは実名を捏造しない。9回のresult/summaryと全rawのhashはjs-runs.jsonへ保存。最終正規化一時script SHA-256は `98675a1aeed60ca54745973c879b072bd7c54d418f01214dc91a086b824e6004`。

元rawは `target/t921/<id>/` のみで将来cloneから当然読めるとはしない。Gitの正規化全実名/結果/失敗要約/環境/command/hashを独立判断に使える形で残した。Session一次参照: unit `/bash-output/01a22453-a596-7950-9b2c-54329c8c8331/{stdout,stderr}`、component初回 `/bash-output/01a22454-31b9-7d70-ac85-183e914ea90d/{stdout,stderr}`、UX初回 `/bash-output/01a22454-b238-7d83-9933-14420019092e/{stdout,stderr}`、JSON `/bash-output/01a22455-52e2-7621-b7a2-aa642543a77f/{stdout,stderr}`、schema `/bash-output/01a22455-8948-7120-a67f-8b683d08ac90/{stdout,stderr}`、warm `/bash-output/01a22455-fa59-73f0-8076-dfe26313d481/{stdout,stderr}`。SubjectへはSession観測に依存しない短表をImplementationResultへ直接返す。

## 固定IDへの到達・未完

- WEB-X1: component70files/923登録・同名4入力まで到達。unit104fileはtypecheck失敗で実登録未取得。未参照import/helperの全分類も残るため未完。
- WEB-X2: 3task/warm/schemaの限定wall、component累積phase、資産hash/dirty境界を取得。unit本文/Wasm費用、初回schema compile内訳、root同時条件は未測定で未完。
- UX-X1: 通常unit5files/26登録を新規実測。明示browser15/manual未実行・未登録で未完。
- WEB-X3/UX-X2/X3: 今回は分類のみ。[共有図](shared-cost-map.md)からBackend contract/E2Eの担当境界へ参照し、実Backend認可・保存接続成功を主張しない。UI操作E2E/browser/manual/目視は実行していない。
- 既存64段階チェックのWEB-L/M・UX-L/M全体は未完維持。新固定IDは追加0、64+24の分母も変更0。観測が増えても改善J/I/V/R/Pは埋めない。


## 次の有限区間: fixture追随と棄却実験（2026-11-28）

**計測経路は復旧したが、採用した速度最適化は0である。** 開始基点は採用済み `bbe8989e8dd184348fa2a85f51fd4a56b71e9687` / tree `42fd3c4fae5542873b2c5bcec3b2ca7939681095`。テスト4fileだけを `56fd92e415021ea0eae1bc0c045cc988fdb1bf83`、次いで `660414d04038c5605fa3505d6951a46668b5af08` / tree `8f9f42fe48de681ee4cc56781f29cf3a09de02f5` へcommitした。製品型/API/認可、runner/Vitest設定、lock、features、生成元は不変。後続report差分にはこのcodeの実行証拠を再利用する。

### WEB-X1/X2: 履歴と現契約から一意に決めた追随

| 故障・追随 | 原diffと現契約の照合 | 保持した保証 |
|---|---|---|
| Startup bridgeのfeature_connections:{} | a65875fd6のfixtureは当時object型と静的整合。**008959b8f**がRust transparent Vec/OpenAPI maxItems32/生成TS/製品フォームをbounded arrayへ変更した際に未追随。ca8aac031/e74573028は当該生成TSのheader digestだけで原因ではない | brandをcastせず既存parserからfeature_connectionsだけ取得。他wire fieldへauthorization:null等を補完しない。単一POST、409/502 decode、notice/reconciliation、本文非露出を通常unitで維持。実Rust捕捉taskは未実行 |
| worker-launch.test.tsの旧object期待 | 同じ008959b8fのフォームdiffとSubjektiv FEATURE_ID/version/payloadに対し別directoryの期待が旧表現 | feature-owned array期待へ追随。Flow/自然文/Workdir独立性assertは不変。既存parser負例/trim/明示接続試験も通常unitで実行 |
| legacy.browser.spec.ts | 導入c4f553916では静的整合。**363879cb5**のlocation変更から期待が不整合、**d0a8c9645**のasync/parent/migration-origin API変更にも未追随。現Deno objective-pages.test.tsは同時に追随済み。c562cad04は型注記のみ | 同じ2入力にawait、parent、専用migration-origin API fixtureを設定。入力と異なる返却canonical ID、308、workspace escape、query/hash保持をassert。async追随後のwindow未定義は局所happy-dom指定で解消。Denoの親認証前fetch禁止/HTTP拒否/malformed負例を維持・実行 |
| Wasm補完の退役memory positive | e24fbabe5のrowに対し**f3ada47c7**がFeatureConfigPartial.memoryとschema/値fixtureを削除。現生成schemaにもmemoryなし | 退役positiveだけ削除、現役Subjektiv reasoning/compaction positive維持。memoryのauthoring拒否と補完非露出の代表負例を同じ生成schema/Wasm試験に追加しpass。Memory名の現役Subjektiv型は削除していない |

過去の実passログは調べた履歴/reportから確認できなかった。旧commitは静的整合候補であり実pass基点ではない。bbe8989eで新規再現したunitはTS2322/1.106sで本文未到達、componentは921pass/2fail＋2rejection/6.924s。型整合後のunitは938pass/2fail（旧worker期待/退役memory期待）を2回実再現してから追随した。以前の252410eaの未到達・失敗を成功へ書き換えない。**これは製品修理でも速度改善でもなく計測経路の整合**である。

### 新規の通常部分suiteと実名

[32実行・64raw hash/command/result](inventory/js-next-runs.json)、[1916実登録](inventory/js-next-observed.tsv)、[45資産hash](inventory/js-next-assets.sha256)、[15入力/hash](inventory/js-next-sources.sha256)へ正規化した。component JSON原資料は[hash](inventory/js-next-component-json.sha256)で固定。raw、一時driver/normalizer、installed dependencyはtarget/node_modulesにあり別clone可用性を保証しないが、全名/結果/失敗要約とcommand/条件はGitに残す。metadataのHEAD/treeに加え全dirty diff hashを保存（並行するrust.md差分も含む）。最終codeは660414d04で固定、Rust/runner読取基点はbbe8989eから不変。

| 660414d04の通常command / cwd | 結果・実到達 | execute / outer秒 | user / sys秒 |
|---|---|---:|---:|
| `deno task test` / web/workspace | 104files/940pass、fail/ignored0、step出力0 | 7.712 / 7.769 | 4.998 / 3.733 |
| `deno task test:component` / web/workspace | 70files/923pass、fail/pending/todo/errors0 | 8.108 / 8.155 | 44.692 / 11.350 |
| `deno task test` / tools/web-ux | 5files/26pass、fail/ignored0、step出力0 | 4.244 / 4.288 | 0.741 / 0.420 |
| `deno test --allow-read --allow-write --allow-run --allow-env --allow-sys=uid tools/test.test.ts tools/check-state-contract-names.test.ts` / root | 2files/27pass、fail/ignored0、step出力0 | 8.499 / 8.543 | 1.704 / 0.655 |

4task逐次連続区間はBash SECONDS差29秒（整数精度）。**標準のJS/tool部分だけの区間wall**で、Rust build/list/shards＋doc＋root mainを含む標準全体wallではない。1916=940+923+26+27は4suiteの登録数、前区間/反復を加算しない。73 nested suites≠70files、同名test.each4入力も出現番号で維持。unit104選択argv集合と全104file結果を照合。JSON追加回7.635sは完全名取得用で通常reporterの速度に混ぜない。

最初の本文全passは修正途中8.341s、同code warm6.628s。この時schema/Cargo/npmは前区間からwarmで完全coldではない。準備診断ではschema単独warm0.236s（outer0.283、user0.180/sys0.114）、schemaを除いた実deno test argvのbody診断6.485s（outer6.534、user3.668/sys3.213）、別runの通常full8.579s（outer8.638、user4.877/sys3.950）を取得。別run・cache/負荷差なので加算/差引きでphase秒を推定しない。初回compile/typecheck内訳・Wasm初期化単独は未分離。

条件はLinux24CPU/約62GiB、Rust1.99.1/Cargo1.99.0/Deno2.9.8/Node24.22.2、通常isolation/execute・suite180s/TERM1s/KILL/close5s、top-level逐次、driverのみenv -u LD_LIBRARY_PATH、空wrappers/SCCACHE_DISABLE=1。host cacheは消していない。初期load4.08/5.98/8.55から後半14.72/11.42/9.53へ動き、他host負荷寄与は未分離。CPU user/sysは並列childも含みwallへ加算しない。全32runでtimeout/cancel0、schemaと44既存tracked資産hash不変。今回tool27は新規実行で、旧証拠の付替えではない。

### WEB-X2/J: 支配phaseから選んだ候補と不採用

Vitest通常warm表示はtransform累積64–66%。1runの72.37s等をwallへ足さない。isolate trueのままCLI引数で比較し、恒久設定/runnerへは未採用。局所componentの比較であり標準root全体の改善率ではない。

| 候補（全て不採用） | 同codeの観測/条件 | 判定・限界 |
|---|---|---|
| maxWorkers=4/8 | fixture変更前bbe8989e、923登録/921pass2fail＋2errors不変。4は10.343/10.154s、8は6.793/7.111s、直前default6.924s | 4は悪化、8は明確効果なし。CPU内訳未採取。全並列数の総当り・最適値確定はしない |
| fsModuleCache | 同bbe8989e・通常reporter・isolate trueでcache初回7.112s、default7.251→warm cache4.302→default6.946→warm cache4.192s。各結果不変 | 同source不変の局所warm効果はあるが、Deno lock非対応（metadata e3b0c442）と下記実反証がありboolean単独を不採用。手動clearや少数probeを一般安全性へ読み替えない |
| pool=threads | fixture整合後component同codeでdefault8.777→threads8.971/9.856→default10.277s。後半load上昇 | Deno parentPort.removeAllListeners未実装/ERR_NOT_IMPLEMENTEDのunhandled rejectionは50/51件（先行handoffの各70件はfile数との誤記）、exit1を反復、defaultはexit0。CPU user+sysはthreads54.627/57.054s、default59.985/61.891sだが機能しないpoolの採用根拠にしない。環境依存の候補失敗 |

[独立probeの正規化一次証拠](inventory/fs-cache-negative.json)には完全な小config/test/value source、hash、command/env、3結果、6raw log hash、一次要約を保存。Vitest5.0.3/Vite8.3.2/Deno2.9.8、独立root/includeの1test、node/forks/maxWorkers1/isolate true、timeout30s。pluginが外部dataを読みsentinelを置換しaddWatchFileも登録。config/test/value source/cacheを固定しexternal.txtだけA→B（観測labelのみ別env）、assertは全てexpect(value).toBe("A")。

| probe | 正しい値/期待exit | 実値・結果 | 実Vitest exit / wrapper wall |
|---|---|---|---|
| A/cache-on seed | A / 0 | Aで1pass | 0 / 303ms |
| B/cache-on warm | B / 1 | 古いAで1pass（false green） | 0 / 276ms |
| B/cache-off | B / 1 | expected 'B' to be 'A'、1fail | 1 / 318ms |

親もsource/6raw hash・transform呼出し2件（A seed/B offのみ）・保存code Aを照合。wrapperは記録用exit0でもnested Vitest exitは0/0/1。期待失敗を通常suite件数へ混ぜない。再現はGit JSONのfixtureSourcesを新しい許可directoryへ復元しexternal.txtをAにしてseed、Bにしてwarm/off。web/workspace cwd、`deno run --cached-only --frozen -A npm:vitest@5.0.3 run --config=<probe/vitest.config.mjs絶対path> --reporter=verbose`（offだけ末尾`--fsModuleCache=false`）、明示envはJSONの通り。元cache/log再使用はcold seedではない。

これはsyntheticな外部transform入力の1反証で、現Svelte製品の同不具合や全cache方式の不可能性を示さない。env/glob/lock更新の実負例は未実行、salt/除外案も未証明。独自cache基盤へ広げず反証1件で停止・不採用。**採用最適化0・採用効果0**。fixture修復を最適化実装へ数えない。

### 固定ID・検証と未完の返却

WEB-X1は104unit/940名＋70component/923名まで減ったが、no-direct-task-referenceの全helper/import帰属・明示入口の実名は未監査。WEB-X2はwarm/task/body診断と棄却判断が増えたが、初回内訳/Wasm単独/root同時条件は未測定。WEB-X3、UX-X1〜3の明示browser/manual/実Backend接続は未実行。[R-G01〜09の保証/規模/代替/fixture/内部build/次実験](rust.md)は読取で具体化したが、RUST-X1〜4/DOC-X1/X2、RUST-L/M/J全体は未完。固定64段階は10checked/54未完、24Xも未完、新ID/分母増分0。限定到達を領域全体L/M/I/V/R/Pへ繰り上げない。

標準定義は現tools/test.tsのRust build/list/shards＋doc＋Web unit/component＋UX unit＋tool。コード最終候補ではJS/tool4suiteを新規計測したが、新規全Rustcompile不要という明示scopeのためRust/doc/root main、E2E/browser/manual、guest/trybuild/生成元再build・Cargo check/fmtは未実行。標準全体実行・完全全体wall/改善率は未取得。600s超/1800sの正規経路の実配置可用性は未証明。重build短反復・無監視background・他Workdir・T898/T920担当/配置・稼働環境操作なし。

変更3fileのDeno fmt check・命名CLI634/未承認0/stale0・diff check成功。wasm-parity.test.tsの全file fmt checkはbaseline bbe8989eと候補の両方で実exit1（既存未整形箇所）を確認し、追加fragmentだけ整えた。初期のstdin `fmt --check -` exit0はbaseline証拠に使わず、実file/同Web configで再実行した結果を採用。format全成功とはしない。主要ログは `/bash-output/01a22478-c059-79c3-b9cf-eb0572000ec1/stdout`（4suite/CPU）、`01a2247b-74e8-7431-a787-543f976b89a9/stdout`（32run/1916名）、`01a2247c-4cc5-7962-98b0-37d161334abc/stdout`（probe hash照合）、`01a22477-9dd3-7052-9391-233c1da2970d/stdout`（format対照）。Git正規化と本節の一次要約でSession観測不能でも判断可能にした。
