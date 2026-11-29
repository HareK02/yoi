# 観測証拠・再現条件（T-922）

## source / 環境

- 調査基点: `2b911594178df147b228dc158b8e297cdc445605` / tree `52bbaf1d6cb22c692baad71dac3c19f95a8ad04d`。2026-11-28 21:47～の`git ls-remote origin refs/heads/hare/develop refs/heads/work/t922-test-landscape`でtargetのみ同commit、既source refなし。clean detached HEADから専用branchを作成。originは設定されたlocal Git providerで、稼働checkoutへcd/編集していない。
- 専用Workdir `001a224201521000002` (`source`)。当初target/cacheなし、今回`target/t922`へmetadata/調査logを作成。Rust artifact/cacheは新規buildしていない。T898/T871/T920のWorkdir/dirty/cache/共有fixtureは触っていない。
- Linux 7.3.5 x86_64、24 CPU、約62GiB RAM、swap0。rustc 1.99.1 (`58cf8f9c3`)、Cargo 1.99.0 (`5f94df478`)、Deno 2.9.8/V8 15.0.245.2-rusty/TS6.0.3、Node v24.22.2、kache 2.2.0。
- 21:49 UTCのload average 5.63/7.89/11.02、available 46,731MiB。T920は同Runtimeの別Workdirでbuild中という委任時条件。CPU/メモリ/I/O競合を含む共有hostで、無負荷の性能baselineではない。T920個別のCPU/RSS/I/O寄与率は測っていない。
- 環境`RUSTC_WRAPPER`はNix storeのsccache 0.19.0。`RUSTC_WORKSPACE_WRAPPER`, `CARGO_BUILD_RUSTC_WRAPPER`, `CARGO_BUILD_JOBS`, `CARGO_TARGET_DIR`, `RUSTFLAGS`, `RUST_TEST_THREADS`は未設定。repoのkache設定だけから実wrapper/hit率を推測しない。通常runnerのcompile継承と実行側empty wrapperの違いは[分析](build-runner.md)参照。今回compileせず、特別profile/RUSTC_BOOTSTRAP/leaf linkerは使わない。

## 新規実行と結果

| 証拠ID | source/対象・command | outcome/件数 | wall-clock・条件 | 一次参照 |
|---|---|---|---|---|
| E-S1 | `git status --short --branch; git log -1 --format='%H %T %s'; git ls-remote ...` | clean/base一致、source refなし | readのみ、有限10秒上限 | Session ToolOutput `/bash-output/01a22421-43e6-7080-a21d-2d83efa40770/stdout`、`/bash-output/01a22421-6210-77a1-96d7-2cdefc697365/stdout` |
| E-S2 | `timeout 30s cargo metadata --offline --no-deps --format-version 1` | exit0。47 packages/46 defaults/180 targets。compile/実binary0（未開始） | Bash time real0.031/user0.019/sys0.012秒。metadataは依存解決graph全体を取得しない | `source:target/t922/metadata.{json,stderr,time}`、Session `/bash-output/01a22422-5a49-7141-8587-b251f810c654/stdout` |
| E-S3 | `node docs/report/t922-test-landscape/extract-inventory.mjs target/t922/metadata.json docs/report/t922-test-landscape/inventory` | static snapshot、実case列挙ではない。47/180、Rust8,742属性、1,358 Rust files、macro79、fence44、JS324ファイル/1,902地点、aux manifests5 | 静的処理、wall単独測定なし。tracked sourceのみ | [集計](inventory/summary.json)、各TSV、Session `/bash-output/01a2242a-c3b7-7852-857d-50aa3c056aa4/stdout` |
| E-T1 | `timeout --signal=TERM --kill-after=5s 90s env -u LD_LIBRARY_PATH deno test --allow-read --allow-write --allow-run --allow-env --allow-sys=uid tools/test.test.ts tools/check-state-contract-names.test.ts` | exit0、runner22＋命名tool5＝27 pass、fail/ignored/timeout0。toolが起動する実子の期待timeoutは合格した負例で、suite timeoutとは別 | real8.483/user1.709/sys0.584秒。Deno表示7秒。typecheck/起動/実行を独立stopwatchで分離していない。新規Rust compileなし。top-level Deno testの2ファイル（`--parallel`なし）、内部は各test契約に従う | `source:target/t922/tools-tests.{stdout,stderr,time}`、[27実名結果](inventory/tools-observed.tsv)、Session `/bash-output/01a22422-d178-7d10-9d5f-9663feead7a2/stdout` |
| E-V1 | `timeout 30s env -u LD_LIBRARY_PATH deno run --allow-read --allow-run=git tools/check-state-contract-names.ts` | 初回exit1、報告文とextractor commentの用語2行を指摘。例外追加せず「commit固定」へ直し再実行exit0、634 matching/未承認0/古い例外0 | 初回real0.767秒、修正後real0.311/user0.224/sys0.111秒 | `source:target/t922/names*`、Session `/bash-output/01a2242a-c3b7-7852-857d-50aa3c056aa4/stdout`、`/bash-output/01a2242b-8b2b-7f22-8bc9-bf3fc5427bd6/stdout` |
| E-V2 | `node --check .../extract-inventory.mjs`、再抽出の各static出力`diff -u`、Nodeによる相対リンク/件数/ID/重複source地点の照合、`git diff --check HEAD` | 全pass。44リンク存在、180 targets/8,742 unique Rust地点/1,902 JS地点一致、64 unique段階ID/checked10/24 unique X項目。作成ファイル追加後のdiff check成功。自作照合の初回regexが数字入りE2E IDを落としたため、数字を含むIDとして訂正して再実行 | リンク/件数/ID照合real0.056/user0.039/sys0.024秒。syntax/diff/再抽出の個別wallは分離なし。文書完成後命名再確認real0.279秒、634/未承認0/古い例外0 | `source:target/t922/{reproduced,document-validation.time,names-candidate.*}`、Session `/bash-output/01a2242d-68f6-7472-af7d-f0d3c2af5bd9/stdout` |

raw logsをrepoへ複写せず、分析に必要な対象一覧・正規化した結果だけsnapshotへ残した。`/bash-output/...`はこのSessionの保存ToolOutput参照、`source:target/...`は専用Workdirで保持した一次資料で、別Worker/将来cloneから当然読めるとは限らない。Git管理の集計/TSVと一次logの可用性を混同しない。

### 比較・再利用と未実行

E-T1は基点と同じ製品/test/lock/features/generated/helperのソースを新規実行した（その後の差分もこのreport内だけ）。旧T871の実行結果は再利用せず、祖先に入った改善と現ソースの構造だけを引用した。変更前後の性能比較はしていない。最適化コードがなく、無負荷/cache同等条件もないので、8.483秒をbaselineからの短縮とはしない。同じtool sourceの再実行を記録だけのために反復しない。

**未実行:** root通常`deno task test`全体、通常Rust全build/実binary列挙/実行、doctest、Web unit/component、UX unit/browser、明示backend-contract/live API/systemd、E2E全features/fixture acquisition、Nix/Docker/Wasm再build、全生成物再生成。成功・既存失敗再現には数えない。文書と静的snapshot/extraction手順だけの変更で、製品/test suite/依存/lock/描画は変更しないため、文書検証と上記軽いrunner接続を選んだ。全Rust compileへ潜らない初回観察の委任条件にも従う。T898の長時間経路は利用可能と仮定しない。

初回`/usr/bin/time`未存在でmetadata測定が未開始、次のBash timeはmetadata成功後に`python3`未存在で後段の集計だけ未開始となった。Nodeへ切替えて復旧した。未開始をmetadata失敗/テスト失敗/性能baselineへ計上しない。途中の全directory比較は実測由来`tools-observed.tsv`が静的再抽出に含まれない差分1件、リンク検査は作成前`evidence.md`への参照で失敗した。最終文書検証では実測TSVを再生成対象から除外し、全リンクが存在する時点で再確認する。

## 再抽出と検証手順

専用checkoutで有限command上限を付ける。古い共有cache/Workdirを借りない。

```sh
mkdir -p target/t922
# Bash timeを使用。/usr/bin/time・python3はこの環境にない。
TIMEFORMAT='real %3R user %3U sys %3S'
time timeout 30s cargo metadata --offline --no-deps --format-version 1 > target/t922/metadata.json
node --check docs/report/t922-test-landscape/extract-inventory.mjs
node docs/report/t922-test-landscape/extract-inventory.mjs target/t922/metadata.json target/t922/reproduced
# static抽出はtools-observed.tsvを再現しない。これはE-T1の実測由来。
for f in target/t922/reproduced/*; do
  diff -u "docs/report/t922-test-landscape/inventory/${f##*/}" "$f" || break
done
# 文書candidate commitで再抽出するとsummary.jsonのsource/treeはそのHEADになる。
# 製品ソース不変ならその2 field以外と全TSVの一致を照合する。
time timeout 30s env -u LD_LIBRARY_PATH deno run --allow-read --allow-run=git tools/check-state-contract-names.ts
git diff --check HEAD
```

extractorはreport再現用の静的手順であり、新たな通常runner/計測基盤/必須gateを設置しない。`git ls-files`とmetadata JSONを入力とし、absolute provider pathは出力せずcheckout-relativeへ変換する。module/cfg/macro/動的登録を解決しないため、static所属と実binary完全列挙の対応はRUST-L/E2E-L等の未完として残す。

## T921追観測の証拠（source 252410ea）

上記E-*はT922初回記録のまま。[JS追観測](js-observation.md)でsource `252410eae17bfa165d0710492da0adac6a7d0f24` / tree `6018d16e1f48d5c088bcd1ee8c9e2da07b30be93` の実測を別に記録した。新固定チェックIDは追加せず、WEB-X1/X2/UX-X1の未完内の到達を更新する。

| 対象/command（各taskは所有cwd） | 新規実行・outcome | 保存証拠 |
|---|---|---|
| Web `deno task test` | 1回。schema成功→typecheck TS2322、exit1/27.617s。本文実名・steps・ignored未取得 | [9runとraw hash](inventory/js-runs.json)、[失敗要約](js-observation.md) |
| Web `deno task test:component` | 通常reporter3回、JSON reporter追加1回。全て923中921pass/2fail＋2errors。通常初回20.787s、warm6.931/7.144s | [923実登録＋UX26](inventory/js-observed.tsv)、[条件と重複の意味](js-observation.md) |
| UX `deno task test` | 2回。各26pass/失敗ignored0、4.960/4.140s | 同上。browser/manualは未実行 |
| Web `deno task generate:profile-schema` | warm2回、exit0/0.229・0.223s。初回Cargo内訳は分離不能 | [44既存資産と新schema hash](inventory/js-assets.sha256) |
| A/E/G読取 | Rust driver/長時間preflight・8build群/生成/runner共有図を具体化。重compile/内部build/実root/追加tool計測なし | [Rust準備](rust-preflight.md)、[共有図](shared-cost-map.md) |

全taskは既存通常隔離/execute、suite180s/TERM-KILL-close有限回収、timeout/cancel0。初回はcheckoutのtarget/debug/schema/node_modules/.svelte-kitなし、host cacheは未clear。外側wall・内部phase・再実行は加算して全体wallにしない。型エラー/fixture不整合は基点で実再現したが履歴の回帰起点未分類、製品修理へ拡張していない。既存T922 tool27の証拠は再利用（今回再実行なし）。

Git正規化snapshotには全実名/結果、command/env/phase/失敗要約、log path/hashを保持し、元WorkdirやSubjectのSession観測だけを判断の前提にしない。rawそのものの別clone可用性は保証しない。今回の記録追加だけを理由に全Rust suiteを再buildせず、文書/record整合・相対link・命名・diffと独立reviewを行う。

記録candidateの検証は新規実行した。dirty snapshot tree `14a05e6b3c0c4cb719e75f8d613b12d41417211d`（本段落の追記前、差分は本report内12files）でNode/assertの88相対link・9run/18raw hash・949登録/出現ID・64check/checked10・24unique X照合がexit0/0.038秒。45資産hash（44既存＋新schema）と8生成元/設定hash一致、diff check成功。命名CLI `timeout 30s env -u LD_LIBRARY_PATH deno run --allow-read --allow-run=git tools/check-state-contract-names.ts` はexit0/0.356秒、634matching/未承認0/古い例外0。codeblock2件の `deno check` はexit0/0.542秒、Rust compile/driver起動なし。主要環境は前掲と同じ、個別時間はBash timeで、並列時間の合算/全検証wallへの換算はしていない。ログ参照: `/bash-output/01a2245e-157a-7a91-85f6-a9b2ae9bae46/{stdout,stderr}`、`/bash-output/01a2245c-c1f1-7b42-8ca4-b12cb5c84e1c/{stdout,stderr}`。T922検証の単なる再reviewでなく、新規記録差分の独立確認へ渡す。

標準全体の対象は現tools/test.tsの通常Rust build/list/shards＋doctest＋Web unit/component＋UX unit＋tool unit。今回実行した標準部分はWeb unit/componentとUX unitだけで、通常Rust/doctest/root main/tool再実行/E2E/browser/内部guest等は未実行。製品/依存/lock/生成物/runner不変の分析記録差分なので、コード変更の標準全体完走や速度改善を主張しない。

## 次区間: fixture整合・Rust保証追読・棄却実験

基点bbe8989eからテスト4fileだけを56fd92e41→660414d04へ追随。履歴/契約の根拠、失敗からの到達、採用最適化0は[js-observation.md](js-observation.md)次区間節と[rust.md](rust.md)の既存R-G01〜09に記録した。製品型/API/認可・runner/Vitest設定/lock/features/生成元を変更せず、移行対応世代にも手を入れていない。

- code source `660414d04038c5605fa3505d6951a46668b5af08` / tree `8f9f42fe48de681ee4cc56781f29cf3a09de02f5` の通常JS/tool4suiteは全exit0。unit940/7.712s、component923/8.108s、UX26/4.244s、tool27/8.499s、逐次区間29整数秒。各outer/user/sys・条件は[32run/64raw hash](inventory/js-next-runs.json)、全実名1916行/181filesは[出現ID付きTSV](inventory/js-next-observed.tsv)。標準全体ではなくRust/doc/root main未実行。今回の標準定義と未実行理由は同節に列挙。
- maxWorkers4/8/threadsは悪化/明確効果なし/環境未実装で不採用。fsModuleCacheは同codeの交互測定でwarm局所短縮を観測したが、外部data A→Bの独立1testでcache-onの誤成功とcache-offの期待失敗を対照したため不採用。[完全なprobe source/command/env/hash/3結果](inventory/fs-cache-negative.json)と一次要約をGitに保持し、仮想ログやtarget下メモだけを判断の前提にしない。親も6raw hash・transform呼出し・保存codeを照合。現Svelte製品の同不具合/全cache方式の不可能性は主張しない。
- 本段落追記前の記録dirty snapshot tree `7f37a9b51cdc0287f01850c879ec135e7bcbc9c4` を検証。`node target/t921-next/verify.cjs` はexit0/0.056s、108相対link、64固定/checked10/24X、32run/64raw hash、1916行/181files・出現ID、45資産/15入力/JSON原資料hash、Rust元106行不変、probe完全source hashとexit0/0/1を照合。命名CLIはexit0/0.344s、634matching/未承認0/stale0。diff check成功（`/bash-output/01a22481-9fc0-7803-b3a2-e64081b448a7/{stdout,stderr}`）。初回の自作検査はE2Eの数字をregexで落として56と誤算し停止、修正して上記に到達した。命名の新報告中の一般語も通常用語へ修正し、例外は増やしていない。
- 変更TS3file fmt成功。wasm-parity.test.tsの全file fmtはbaseline/候補で実exit1を再現した。後続独立reviewで新規memory拒否rowにもformat差分があると判明したため、全差分を既存由来とは扱わず、追加fragment全体の整形成功という記録をMR01a22482-aebe seq7で訂正した。非blocking minorを修正済みとはしない。修正途中のTS2322/938pass2fail/legacy window不足と、正常な通常4suite、候補poolの50/51 errors、probeの期待失敗を別分類した。文書のfile数15/threads error数50・51はrawへ照合して訂正し、先行handoffの誤記を最終正本へ残していない。
- 後続の差分はこの検証記録を含むreportだけ。新たな依存・生成物・shared init変更がなく、code660414d04の4suite実測を再利用し再実行成功へ付替えない。fresh独立reviewはこの新source/digest/リンクsnapshotに対して行い、旧MR承認は流用しない。固定ID/分母増分0、全54未完・24Xを維持する。

## 次のRust小対象（基点ed8aab32、code2c814f350）

[workdirの有限compile/list/run・streaming待機の比較](rust.md#t921次有限区間-r-g06の実測とstreaming待機の置換)、[38 invocation/78 process/156 raw hashと除外理由](inventory/rust-workdir-runs.json)、[8 binary/210登録の実結果](inventory/rust-workdir-observed.tsv)へ進む。code差分は既存test1件のみ。通常feature/default profileでpackage204pass/6既存ignored、doctest0、crate checkと全Rust fmt成功。局所caseの約0.20秒短縮は同driverの交互3対で反復したが、通常lib全体/標準root全体の安定短縮は未証明。500msの取消陰性保証は維持する。

初期の構文build failure後に旧binaryが実行された4 invocationは候補成功から明示除外し、source/dirty/hash fence導入後に有効artifactで比較をやり直した。prefix非配送のfixture対照は期待fail101で、通常suite passではない。最終package/check/全Rust fmtは新規実行、非影響のWeb/toolは前区間の同code証拠を参照して再利用。最終標準全体・workspace root cargo checkは有限scope外で未実行と記録する。Rust全域のID/check分母を変更せず、fresh独立review/反映はこの新codeについて別に確認する。

## 通常root 1試行（source 2402cce1、未完）

[有限root記録](rust-root-once.md)と[raw1688索引/134artifact/424suite結果](inventory/rust-root-once.json)、[8724実名](inventory/rust-root-once-names.tsv)、[静的属性とのpackage対応](inventory/rust-root-once-package-map.tsv)、[途中Rust完了行](inventory/rust-root-once-completions.tsv)を追加した。通常build489.460秒/list completeは新規到達。外側520秒期限の後disk8GiB guardも記録され、observer530.076秒でterminal。4 suite pass/8active取消/412未起動、Server途中FAILED1件は詳細不足で未分類、docはcompile開始後取消。全root成功/全体改善率/全ignored/全Rust本文成功へ変換しない。全rawと現binaryはread-only hash照合、追加compile/test・warm再開・大容量複製・cache削除・daemon停止・統計resetなし。既存2改善の局所値とService全crate正味ゼロを分離し、54未完/24未知とID分母を維持する。

## Serviceの反復準備（基点10a40928、code cd0d58bf）

[有限測定と採用境界](rust-service-fixture.md)、[36 invocation/108 raw hash](inventory/rust-service-runs.json)、[4 binary/62登録](inventory/rust-service-observed.tsv)を参照する。通常並列targetの局所約0.095秒とCPU削減を、逐次診断の約77%やcrate全体ゼロ効果から区別した。取消後のfresh Host回復、誤共有の期待fail101/復旧passを確認。code cd0のcrate61pass/1既存ignored/doc0、root cargo check/crate check/fmt/命名成功は新規証拠で、前区間のroot未実行を遡って成功へ変えない。非影響のJS/workdirは以前の証拠参照とし、新規再実行ではない。最終root標準suiteの全体wall・全Rust artifact/list/doctest/E2E/browserは未完、54未完/24未知とID分母を維持する。
