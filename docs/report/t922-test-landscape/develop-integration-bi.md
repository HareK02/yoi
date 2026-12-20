# T-921 BI：develop取込候補と検証未到達（2026-12-08）

**通常mergeのlocal候補はできたが、準備timeoutにより必要なRust回帰へ到達していない。hare/developへの反映、独立approval、MR completionはない。** 以下はこの有限枠の観測であり、3308の成功やBHの判断を新sourceの成功へ付け替えない。

## 履歴と組合せ境界

- 検証sourceは `5e4b4510b88a1ee1e9c9eed7f16f112b12571c1c`、tree `f554ff5e6b1c4f74f61301529080e81398f8e38c`。専用branch `work/t921-bi-merge-develop-20261208` にBH文書commit `8f923c004`から最新develop `12229e977b72528259da021c5688dede61ace84d`を通常mergeした。競合0、追加の製品修理0。
- 基点hare/developは `3308d05bdeeeb0dc913313c0e163a85ff203c294`。共通祖先 `c5793b21c`からdevelop固有122commit・454変更fileを取り込んだ。T-921側の文書を含む11固有commitも保持し、片側のcherry-pickや過去completed branchの書換えに置換していない。
- `Cargo.toml`、通常crate manifest、`Cargo.lock`、`.cargo/config.toml`、通常runner `tools/test.ts`に差はない。一方Ticket schema/fixture、MR store、ServerのSubject認可・Workdir接続、protocol/生成TS、Web画面等は変化しており、依存固定だけで回帰不要とはしない。
- developとの差分としてACの8KiB serializer batching（失敗/Drop時の破棄）、ALのreserved registry内overlay一回化、ANの取消fixture同期修理、BCのPlugin正常activation/通知同期修理が残る。ALのnative callerは `permission_registry.write`、reserved catalogへ両store差替え、`Some(&registry)`を通す経路を再接続した。新Server全体での動的検証は別で、旧ABBAの性能値も再利用しない。
- fs-operationの新capacity機能と既取消fixture、Ticketの新schemaと保存/rollback、MR source観測と既publication経路、ServerのFeature/Subject/Plugin/通知が主な組合せ確認境界。限定準備はこれらのlibraryおよびTicket/MR targetを選んだが、Server等のtest artifact完成には至らなかった。

## 効率意味レビューの対象追補

**候補sourceの静的通常対象は143単位、R5/P10/U128（R/N=3.50%）。** Rは書き方の効率意味レビュー完了であり、今回のテスト実行成功や修理完了ではない。[143行の追補](inventory/review-coverage-bi.json)に旧ID/判定と再利用理由を保存した。[3308の141行](inventory/review-coverage-3308.json)・[BH報告](efficiency-pilot-bh-3308.md)はbyte不変の歴史証拠として残す。

| 領域 | N | R | P | U |
|---|---:|---:|---:|---:|
| Rust | 138 | 5 | 9 | 124 |
| doctest | 1 | 0 | 0 | 1 |
| Web | 2 | 0 | 0 | 2 |
| UX | 1 | 0 | 0 | 1 |
| tool | 1 | 0 | 1 | 0 |
| **合計** | **143** | **5** | **10** | **128** |

- 通常RustのCargo metadata/required-feature条件を照合し、旧136 IDの削除・改名0、Workdir `filesystem_capacity[test]` / `remote_capacity[test]` の2追加をUとした。通常非Rustのcommand identityは同じ5。これは静的宣言の追補であり、138実binaryの列挙や登録名総数の取得ではない。旧8564名/412partition/417suite成功は転用しない。任意E2E/browser等は通常143に含めず、今回未検証。
- BHのR7からTicket migration/postsの2つをPへ戻した。schemaの対応世代・seed、postsの履歴破損入力と共有schemaが変わっており、旧全体判断を無条件に維持しない。旧3→1 fresh比較やverifier fixture候補は旧sourceの部分根拠として残るが、新sourceの全体レビューは未完。移行対応範囲を本件で独自に変更/撤回していない。
- 残るR5はPlugin executor/ticket_component、PDK template、Drive storage/catalog_authority。BHの対象/guest/helper hashを照合し、該当crate・template/WIT・依存manifest/lock・runner不変を確認した。Server APIの追加はWorker接続/capacity等で、これらのPlugin Host/Store型所有moduleは不変。DriveのSQLite/blob/lease、PDKの実Rust-to-Component、Pluginのfresh Store/Owner・拒否/admission境界の静的判断を維持する。現在のintegration targetを実行したとはしない。
- R5内訳は変更不要3、改善候補残2、今回の修正反映0。P+Uの全体意味レビュー残は138。BHのR7/P8/U126からR−2/P+2/U+2となるのはsource変更と対象追加であり、見直しを新たに進めた成果数にはしない。

## 実行した限定検証

実行ログは同Workdirの `target/t921-bi-20261208/` に各 `*.task.json`（正確なargv/環境）、`*.result.json`、stdout/stderrを保持する。外部cloneからの可読は約束しない。Linux x86_64、rustc 1.99.1、Cargo 1.99.0、Deno 2.9.8、既debug profile/通常features・target、標準 `prepareTestIsolation` / `execute` を使用。両Rust wrapper空、compile jobs1、各command逐次、Plugin test threads1。通常cacheは温まった混合状態でfresh build比較ではない。BJで不要旧artifactを整理後、現target/depsは保持した。

| 対象/command | 結果・到達 | wall秒 |
|---|---|---:|
| `cargo test --workspace --exclude yoi-e2e --exclude worker --lib --test store --test migration --test posts --no-run --message-format=json` | timeout、exit124/SIGTERM。730 artifacts（702fresh/28nonfresh）、test executable通知はagen/Plugin lib/api-macrosの3のみ。`build-finished`なし、Server/Ticket/MR回帰未実行 | 1781.011 |
| root `cargo check` | exit0、通常compile closure成功（警告あり）。テスト成功ではない | 147.437 |
| `cargo fmt --all -- --check` | exit0 | 6.770 |
| 命名検査（初回） | exit1。Denoのrestricted subprocessと継承LD_LIBRARY_PATHによる起動拒否、命名結果未取得 | 0.018 |
| `env -u LD_LIBRARY_PATH deno run --allow-read --allow-run=git tools/check-state-contract-names.ts` | exit0、99 matching/未承認0/stale0。権限拡張せず規定どおり環境を修正 | 0.363 |
| 既Web unit command（schema generatorを除く） | exit0、990pass/0fail。保存profile schema使用、generatorとの一致は未検証 | 10.543 |
| `deno task test:component` | exit0、77file/973pass/0fail | 7.836 |
| 今回のcompiler-artifactで特定したPlugin lib binary `--test-threads=1` | 26pass/0fail/1既ignored。executor/ticket_component等の外部targetは未実行 | 5.164 |

準備はcompile専用1781.011秒（設定1780秒＋回収時間）で打切り、追加準備なし。check/test列の逐次command時間合計は178.132秒（初回環境失敗含む）、最初の6commandの一連wallは177.815秒、訂正命名は別commandである。間の人手調査時間やBJをこの合計へ混ぜない。root check内のcompileを含むが、全体test実行とのbuild/本体分離はしていない。Web/Pluginの本体表示は約6秒/6.89秒/5.14秒で、process wallとの差を正確なbuild時間とは呼ばない。

比較sourceは3308（BC全root wall952.567秒・417suite成功）だが、今回は部分選択でsource/件数/負荷/cacheも異なるため同条件の時間差を算出できない。旧Web949/934と今回990/973も異なる集合である。新候補のregression有無を旧成功から認定しない。今回の失敗分類は準備の予算timeoutと命名初回の環境依存起動拒否であり、Rust回帰のbaseline再現/回帰判定は未到達。

## 未検証と返却境界

- 必須の組合せ確認であるServerのSubject/Feature/Plugin/通知・Controller、Ticket migration/posts、MR lifecycle/publication、fs取消/容量、Runtimeのbatching/回収等は新候補で未実行。root checkは代替しない。doctest/UX/tool/通常全root、Web生成整合/typecheck、描画の目視、任意E2Eも今回未実行。
- 20:54Zのremoteはdevelop `12229e977`、hare/develop `3308d05bd`、専用source refは存在しない。BI sourceを指定したMR検索は0件、旧BC MRはcompleted/publishedのまま。新MR・子Reviewer・push・手動Completeは0。検証が成立していないため今回の条件付き独立review/採用へ進めていない。新しい人間承認gateを追加したものではない。
- 続行する場合は保存された未完準備とartifact/資源を再観測し、有限な追加準備と上記影響回帰を選ぶ必要がある。追加build枠は今回使用していない。検証可能になった完全sourceをfresh reviewするまでは、このcandidateを反映済みとして扱わない。既completed branch、develop、Ticket targets/assignment/case、稼働中環境は変更していない。

## 追補自体の確認

143論理IDの一意性、領域合計/R・P・U排他、BHのR5対象hash、3308のBH文書/表3fileのbyte不変、文書内54相対リンクを確認した。`git diff --check HEAD`成功。driverは同Workdir `target/t921-bi-20261208/coverage.cjs`、集計確認は `coverage-check.json` / `document-check.json`。最終追補は文書/JSONだけで、上記検証済み製品sourceからの追加コード差はない。

## BJの別枠cleanupとの区別

BJは20:40:16–20:44:41Zの4分25秒で終了し、既に別resultで返却した。Workdir実使用量112331898880→55741247488B（104.62→51.91GiB、52.70GiB減）、target110594940928→54004289536B。df空き増56310005760B（52.44GiB）はdu差と同一視しない。旧独立ELF31・旧plain-debug1・BI前未更新incremental178の具体210pathを削除した。plainの小さいmetadata/text5770fileを先にarchiveへ分離してhash一致確認、原measurement/raw/inventory/source/.git/local commitは保持した。

主target/debug約50.00GB、現deps/新incremental/通常cacheと小さい原証拠、用途未確定の一部生成物は残した。旧binary再実行には再buildが必要となるが、新BI成果物を削っていない。cleanup達成はBIの準備/採用成功とは別である。詳細は同Workdir `target/t921-bj-20261208/result.json`・`deletion-plan.json`・`deleted.json`・前後du/dfとarchive manifestに保持する。

## BM追補：部分10suiteの見直しと組合せ検証

**BI/BKの未到達を成功へ変更せず、新しいBMで影響回帰と意味レビューを進めた。全体意味レビューはN143/R11/P4/U128（7.69%、残132）。新たな最適化の採用は0。** 元のBI表・3308/BH証拠は残し、[同じJSONのbmFollowup](inventory/review-coverage-bi.json)に6行のP→R差分だけを追補した。R内は現範囲の変更不要7・改善候補残4・候補修正反映0。静的候補を必須修理や速度成果と扱わない。

- 意味レビューの基点は `d13c7da61dd90e322eb1dc4bcf4ce0f226ab16ce` / tree `ab994c670612c8acb9391e5314cb95a96a57420b`。既専用branchへdevelop `ff03d72fc`を通常merge（競合0）。その後、選定時点の最新develop `96a5b1530`を通常mergeし、`044475ae5e71f5a1de779631ba1be293219e9bc1` / tree `f4909391dfb4e50c1b1446ce876286766aab5eb4`へ進めた。後者のServer/Web変更はP/U範囲で、R11の対象・helper・製品接続は不変。通常分母の増減0、BIの138 Rust＋5非Rustを維持。任意E2Eの新target等を通常分母へ加算しない。
- 後者の局所競合は `subject_lifecycle_notification_tests.rs::lifecycle_child_turn`。T-921の「exact canonical input＋対応model request＋RunCompleted/Idle」検査を残した後、developの「ordered projectionに同じWorker stateが保存された」購読同期を残した。古いfixture-wide FIFOの`recv`/単なるIdleへ戻さず、Runtime完了をscanner保存完了と混同しない。新sourceではこの接続の再検証が必要。
- 元BKのstdoutは728 fresh通知、build-finished/終端receiptは欠落のまま。現在quiescenceを確認して別の新BMを開始し、旧commandを盲再送していない。旧結果をtimeout・成功・失敗のいずれにも認定しない。

| 今回の意味レビュー10対象 | 結果と根拠の要点 |
|---|---|
| Ticket posts（9名） | P→R。編集/CAS/atomic factとrollback、SQL閉形・DDL/history破損の全群。C1はverifier専用DBだけを狭める未測定候補 |
| Ticket migration（6名） | P→R。保持16/17/18・全値/receipt prefix・制約・再開/host rollback/FKを保持。C2実験は下記理由で不採用 |
| config-source lib（60名） | P→R。56手書き＋4生成、snapshot/identityと実loader/eval/LS、実境界入力全群。C3の不変schema準備だけ候補、既知生成責務は未修理 |
| Plugin service_component（静的9名） | P→R。lifecycle/ABI・unknown/取消・認可/context・artifact tamper全群。immutable pair共有は既採用、fresh Store/Host/Ownerを維持して追加必須縮小なし |
| TOOL（35名） | P→R。30 runner＋5命名、pure規則と実Cargo/pipe/signal/group回収を区別。watchdogを固定待機として削らない |
| MR store（63名） | P→R。入口＋8子module/3650行・helper全体。transaction/reopen・authority/CAS-ABA・rollbackを維持。20回race/100件超history/長文は故障境界、必須縮小なし |
| Server / Runtime / Standalone / Workdir lib | 全4行P維持。局所のnative overlay、通知/Controller、ACK/termination、Job/Journal、pump/lifetimeを読んだが、未読のstore/host/認可・scope/router/external等を全体完了へ上げない |

親が10行の重複0・全て旧P・case対応・根拠hashを照合した。全体Rは「suite全体の意味/過大さの要否を判断できた」件数であり、pass件数ではない。完全なcase群/未読区間・file hashは同Workdir `target/t921-bm-20261208/meaning-small/` と `meaning-large/` のRESULT/evidence、親の `parent-audit.json` に保持。これらのローカル原証拠は任意cloneからの可読を約束しない。

### d13候補で新規実行した範囲

Linux x86_64、rustc1.99.1/Cargo1.99.0/Deno2.9.8、既debug profile/通常features・target、wrapper空・compile jobs1、標準isolation/execute/軽量raw/result記録を使用。上位逐次実行は局所検証であり、jobs12のroot性能測定ではない。通常unit graphは25選択targetの825組が差分0（再取込後も照合）。計画のみのRUSTC_BOOTSTRAPは実buildへ渡していない。

| 対象 | 結果 | command/wall秒 |
|---|---|---:|
| 必要25targetのno-run準備 | exit0/build-finished true、750 artifact/733 fresh、25 executable。準備とテスト本体を区別 | 2039.897 |
| 影響16群/25command | 597名選択＝590pass/7既ignored、fail/timeout/cancel0、選択の未到達0 | command218.602 / wall218.757 |
| 残るT-921変更module＋serializerの補足8command | 36pass/0fail/ignore/timeout/cancel | command437.952 / wall438.004 |
| root cargo check / fmt / 命名 / diff | 全exit0。命名99matching/未承認0/stale0 | 27.812 / 6.459 / 0.402 / 0.005 |
| 通常TOOL両file | 35pass/0fail | 12.737 |

ServerはSubject/Feature/Pluginのfinalization・queue/ABA、通知→実Controller、native shared writer/revoke、external retirementの7保存契約と9接続・unknown/alias対照を選択。補足ではT-921側のJournal release/active control/body/lifecycle/removeとPlugin service Runtime群、AC serializerの3契約を確認した。Runtimeは取消/command23・capacity/diagnostics8、Ticket lib136/posts9、MR store63/lib1、Workdir lib225/capacity11、fs-operation lib65、Plugin lib27を選択。Workdirの既ignored6、Pluginの既ignored1をpassに算入しない。正確な全選択名・argv/env・timeout・raw/terminalは同directoryの `regression-plan.json`、`supplement-plan.json`、各task/result/stdout/stderr、`impact-final.json`、`supplement-final.json`、`checks-final.json` に対応する。

BIのWeb unit990/component973 pass（生成build除外、10.543/7.836秒）は、d13までのWeb/生成元/manifest/lock/runner不変に限って再利用できた。96aの購読変更後には、この古いWeb成功を転用せず、影響Web回帰を別に確認する。今回の2準備起動前guard停止はCargo未起動：Denoの任意 `/proc` 観測拒否は権限拡張・別actor読取で迂回せず、既保存preflightを使用。次の環境guardで継承jobs/wrapperの相違を検出し、既条件のcompile1/空wrapperを明示した。製品test失敗とは区別する。

### C2の実装・実測と不採用

不変fresh比較schemaだけを3回→1回へ移し、移行されるDB/世代/全assertは維持した。build1.772秒、dirty diff SHA256 `fd6d42412db7b6c045324180bb62b79a309180e4412ef1c710e042976895bc7e`。Aはd13の独立inode baseline executable（SHA256 `0dfdf6ec4faebf63374f9cb9a86b3be8034212352698d8d469a97b3f09d348ac`）、Bは同unit/profile/envの候補。共有mutable DBや成功結果cacheではない。

全6caseをserialで3回ずつ実行：A 5.710/0.924/2.271秒、B 0.891/0.890/0.925秒、36pass/0fail。影響1caseだけの追加2×ABBAはA 0.615/1.984/0.661/0.657秒、B 0.600/0.601/0.677/0.633秒、8pass。中央値0.659→0.617秒という局所差はあるが範囲が重なり、後半blockの平均差は1%未満、Aの大きい外れ値を除いた因果効果は未確定。全target平均の大きい差を改善率としない。現条件では十分安定した効果を立証できず**不採用**。元fileの完全byte一致を確認して戻し、再準備1.681秒で元候補へ合わせた。patch・全原ログと `c2-decision.json` を残し、C2を要修正残/修正反映へ加算しない。C1/C3等の未測定候補は別で残る。

### 最終検証・全体受入との区別

96a取込後のServer再準備・競合解消回帰/Web確認、完全sourceのfresh独立レビューと保存publicationはこの記録時点では未完で、後続MRの証拠で追う。d13のServer passを無条件に転用しない。通常標準はRust全target＋doctest＋Web unit/component＋UX＋TOOLだが、BMは明示指示により**新しいroot全体runなし**。Server/Runtimeの非選択、doctest/UX、任意E2E/browser/real-systemd、Web生成整合/typecheck/新描画の目視はこの実行範囲の成功に含めない。最新通常全体失敗0・全時間内訳・全143suite意味レビュー完了を主張しない。sourceを固定した全体比較は今回なく、BC/BIと対象・負荷・cacheが異なるため全体の速度差や回帰有無をそれらから認定しない。

## BO追補：posts verifier専用fixtureの縮小（2026-12-09）

**C1は正常対照と全11破損を保ち、posts単体の反復測定で短縮した。全体速度・最終全体失敗0は今回未検証。** 基点は採用済み `081e41bc370bdbcef916f06682ba7f349a6824aa` / tree `80d185c44597daa0694777760a9300d7252da199`。BO専用branch `work/t921-bo-fixture-pilot-20261209` を使い、completed BN MR/source branchは変更しない。比較したコード差分SHA256は `f458ce7f6210db8db778f48ae803f838ada866c4ddb1f0ff915d67059d6508c5`、その後の文書追補はこのtest sourceを変えない。

### 意味レビュー20suiteの増分

**親のidentity・重複・根拠照合後、N143/R31/P4/U108（21.68%、残112）。** 基点R11/P4/U128から、以前Uだった20suiteだけをRへ移した。通常分母の増減0、旧141からのWorkdir capacity 2追加という対応を維持する。巨大Server/Runtime/Standalone/Workdir libの4 P、DOC/Web/UX等の未読範囲を小targetの判断で完了へ上げない。[既存143行のboFollowup](inventory/review-coverage-bi.json)へ元BI/BM snapshotを残して20行とpostsの処置差分を追補した。

| 新規に全体判断した既存ID（全て `[test]`） | 静的case数 | 要否判断の要点 |
|---|---:|---|
| workdir/remote_denial_reasons / remote_close | 3 / 9 | 前者は同設定client構築48→3の未測定候補。後者は認可前後・取消・close確認・retained identityの別接続を維持 |
| workdir/list_pagination / denial_reasons / command_denial_diagnostics | 5 / 6 / 2 | cursor座標/権限、拒否由来、unknown時write lease保持を別責務として維持 |
| workdir/fs_denial_origins / failure_diagnostics | 7 / 4 | 純粋な診断変換と実descriptor/親作成前拒否を分離済み。秘密排除を維持 |
| workdir/filesystem_capacity / remote_capacity | 5 / 6 | 実pin/fstatvfsとHTTP往復の役割を維持。fresh値をcacheしない |
| fs-operation/list_pagination | 6 | 3509小fileは1MiB byte eviction/late key/満杯後取消の境界。単なる大入力として削らない |
| session-store/session_test / fs_store_test | 11 / 14 | Engine→実ログ→restore/forkを維持。fs側listingの2ms待機は順序付きUUID fixtureへの未測定候補、atomic reader/writer反復は残す |
| session-store/capture_contract | 14 | pureな実capture契約。複数ページを必ず跨ぐcorpus縮小は候補だがUTF-8/escape/毎ページ予算/offset/foreign拒否を保つ必要 |
| content-history/contracts / content-history-adapters/contracts | 14 / 12 | canonical bytes・全prefix拒否・258深さhard cap維持。adapterのreader内同一prepareだけtest-local一回化候補 |
| content-history-store/transactions / ticket/case | 10 / 19 | 実SQLite/savepoint・二接続CAS/ABA・再open・scope/権限/rollbackを維持、共有mutable DBやpure serdeへ置換しない |
| job/contract / merge-request/evidence / runtime-api/lifecycle_contract | 11 / 9 / 4 | 既に安価なpure wire/identity/保存evidence規則。byte±1、二MR集合/sequence、lifecycle/observation defaultを維持 |

両pilotは全20suiteの本文・主要helper、製品caller→結果と負例、過大入力/固定待機/重複/不変準備/pure分離の要否を読んだ。新規内訳は変更不要16・未測定候補4、実装0。親は元U・20 ID排他、全171静的宣言名の対応、参照79fileの基点/現hashを照合した。static case数はbinary登録名やpass件数ではない。読取は02:21台から02:39台までの45分上限内で終了し、個別の専有工数は未分離。子の全体判断根拠と未読製品範囲は同Workdir `meaning-{workdir,history}/{RESULT.md,evidence.json}`、親の `coverage-parent-audit.json` に保存した。

R内は変更不要23・未実装候補残7・C1実装/局所検証済み1。記録時点の新規反映0であり、C1の独立承認/反映はBO MRの後続証拠で追う。C1は以前からRだったpostsの候補を実装したもので、新規R20へ重複加算しない。新4候補も必須修理や速度成果ではない。2ms待機の小効果、pure prepareの小規模さ、client pool共有とcorpus縮小の追加隔離確認費を踏まえ、今回は反復効果を確認したC1を優先し、未測定案を2件目へ水増ししない。

### 保証・方式と選択

`posts/content_changes.rs` のverifier専用caseだけ、Ticket作成・initial post・outboxを含むfile-backed fixtureから、各破損で独立した実SQLite in-memory接続へ変更した。各接続でFKを有効にし、製品migrationの完了と正常verifyを確認してから破損する。8 DDL入力は元文字列の出現が厳密に1回、3履歴入力は作用行数1をassertし、全11入力でverifyとmigrationの拒否を維持した。fixtureの準備失敗だけで常時陰性になることを正常対照で防ぐ。schema/履歴を読む製品callerの責務は `sqlite_schema.rs::verify_ticket_schema_shape` / `collect_content_change_diagnostics` で、Ticket値・file永続化をこのcaseの保証と取り違えない。

他8caseと主fixtureはbyte不変。実DBの編集/CAS、fact actor、noop検証、capture失敗時のatomic rollback、異Workspace FKとimmutable triggerはposts全体に残る。共有mutable DB、成功結果cache、assert削除、skip/ignore増加、固定sleep・timeout延長なし。migrationの保持世代や製品機構は変更しない。C2は前節の不採用を維持し、同実験を反復していない。C3は旧全target約0.189秒という歴史参考と追加準備/作用範囲から低優先とし、今回実装・現速度確認なし。C1を1件目として選び、効果未測定の案を2件目の成果へ足さない。

### 同条件の比較と費用

Linux x86_64、rustc1.99.1/Cargo1.99.0/Deno2.9.8、既debug profile（opt0/line-tables-only）・通常feature union・target/cache、compile jobs1/両wrapper空を維持。標準 `prepareTestIsolation` / `execute` の軽量時間・raw/result保存を両側で使用した。AはBNの成功Cargo receiptがfreshと確認した基点のposts executableの独立inodeコピー（約19.4MB、SHA256 `72539ed9b2d706a41d0d770ca55a93d96890417fba22071929844816ccb679b0`）。Bは同unit再build（SHA256 `336fe4f6ad94da22fabbc653020bdcfcb412ce36ab63010a603d689972e31f70`）。別target/cacheの複製ではない。通常workspace graphに対し、posts rootと再帰closure全215unitのtarget/profile/platform/mode/features/依存edge同一性を照合した。実buildは既package選択unionに `--test posts --no-run --message-format=json -v` を指定し、190 artifact中189fresh、唯一nonfreshはposts。Server test-unitを再buildしていない。

| 範囲・順序 | A秒 | B秒 | 結果と限界 |
|---|---|---|---|
| verifier exact、serial、2×ABBA | 1.210 / 1.156 / 4.514 / 0.557 | 0.289 / 0.292 / 0.283 / 0.285 | 全8回pass、範囲非重複。Aの大きい変動を含み、平均差84.56%を安定した一般改善率とはしない |
| posts全9名、serial、ABBA | 2.443 / 2.445 | 1.728 / 1.733 | 各回9pass、平均2.444→1.730秒（局所29.20%） |
| posts全9名、通常args `[]`、ABBA | 1.622 / 2.030 | 0.802 / 0.880 | 各回9pass、平均1.826→0.841秒（局所53.95%、各n2） |

最後の行は小targetの通常libtest並列/default captureと同じargs、同じ標準isolation/軽量計測を通す。ただしtop-level逐次比較であり、jobs12の全root競合は再現しない。全て既cacheを使ったwarm/mixed条件で、完全cold比較ではない。逐次と通常並列の差やAの変動原因は分離しておらず、削除した準備の内訳秒も計測していない。全体critical pathへの効果は未測定。

必要posts準備1.946秒は本体から分離する。通常postsの局所平均差0.985秒なら準備費だけの回収は約2回、保守的なserial差0.714秒なら約3回が目安だが、一般保証や全体差引きではない。root check0.483秒・fmt6.870秒・命名0.374秒・diff0.005秒は全exit0、準備/check合計9.678秒。check内buildと検査本体は未分離。基点artifactを再利用してbaseline再buildは0。

### 回帰・原証拠・未実行

比較前baseline2回・2×ABBA・候補全体/焦点各1・全9名serial/通常ABBAは計20command、92pass（A42/B50、unique9）、fail/ignored/timeout/cancel0。全9名の両binary listingは一致、欠落・重複0。別途、変更されない通常互換artifactを新規実行してmigration全6名6pass、Ticket `sqlite_schema::` 全12名12pass（他124名は非選択）。世代保持・履歴/DDL drift・requestでの非修復・host rollback/retry・並行migrationを確認した。旧BM passの単なる転記ではない。

同Workdir `target/t921-bo-20261209/` に `baseline-artifact.json`、`posts-unit-comparison.json`、`posts-build-final.json`、各 `*.task.json` / `*.result.json` / stdout / stderr、`c1-{baseline,abba,final}-final.json`、`posts-{whole,normal}-final.json`、`related-final.json`、`code-checks-final.json`、`audit-final.json` とpatchを保持する。exact argv/env/timeout・binary hash・到達名と結果をsourceへ対応させる。`measure.ts`のpatch hash `a2da10e8…` はGit出力末尾改行をtrimした値で、raw出力を使うbuild/whole/normalの `f458ce7f…` と同一差分である。原証拠はWorkdir限定で、任意cloneからの可読は約束しない。

標準対象は通常Rust全target＋doctest＋Web unit/component＋UX＋TOOL。BOの新実行は上記posts・migration・schema負例とcheck類だけで、新all-rootは明示指示に従い未実行。Server/Runtime非選択群・他Rust target、doctest、Web/UX/TOOL本体、任意E2E/browser/real-systemdを今回の成功に含めない。製品/manifest/lock/依存/feature/生成物/runner/共有initは変えておらず、これらの不変範囲の既証拠を再利用判断の参考とするが、新source全体の実行成功とは呼ばない。旧BK終端不明は不明のまま保持し、旧BM timeoutやBN linker失敗をこの局所passで消さない。

## BP追補：787bの通常準備未到達と意味レビュー（2026-12-09）

**固定source787bの通常標準本体には到達していない。全体成否・wall・Server本体内訳は未検証のまま、成立した意味レビューと準備診断だけを返す。** 基本sourceは `787baad6b5b39c6c48722fb964820e8506677053` / tree `c620c10ed2670825839a0fb3f99f2f5703696d1a`。BP専用branchを選び、BO/BN completed sourcebranchを変更しない。新最適化code、製品・依存・manifest/lock・profile/feature・runner・共有init・生成物の変更はない。

### 通常対象と準備の成否

AGENTSから到達する検証規則と `deno.json` / `tools/test.ts` の実定義で、通常は `deno task test --jobs 12`、Rust全通常target＋DOC＋Web unit/component＋UX＋TOOLを選ぶ。Rust準備は `cargo test --workspace --exclude yoi-e2e --no-run --message-format=json`、そのartifactから全executableを列挙してshardへ分ける経路である。通常静的分母は138 Rust＋非Rust5＝143を維持し、任意E2E/browser/systemd/UI操作は除外する。BPは本体の前に同commandで不足準備を試みたが、これをroot実行やテスト成功へ数えない。

Linux x86_64、rustc1.99.1/Cargo1.99.0/Deno2.9.8、既target/cache・通常feature union、compile1/両Rust wrapper空を継承した。rootのjobs12は選定条件であり、本体が起動した証拠ではない。通常profileは一律opt0ではなく、Serverの既test override opt1等を含む。raw taskのprofile/featuresを基準とし、cache保持を全unit freshや完全warmの証明にしない。

| BPの到達点 | 結果・費用 | 成功扱いしない範囲 |
|---|---|---|
| 初回no-run補助監視 | 03:04:36.563Z起動、Denoの`/proc/meminfo`読取がNotCapableで親のみ終了。Cargo終端receipt欠落。現認した自group928365だけTERMで03:06:00.636Zにmembers0 | Cargoのexitはunknown。84.073秒は起動から回収までの保守的費用上限であり、成功build時間ではない |
| 補助監視不備後の同通常準備 | 03:06:49.171–03:18:50.195Z、`execute`実秒721.013954、code124/SIGTERM/timedOut、build-finishedなし。771 artifact＝756fresh＋15nonfresh、test executable通知35 | `no-run`途中のartifact通知は全build成功・test pass・現在の全登録名ではない。最後のWorker完了は未証明 |
| 費用上限 | 84.073＋721.013954＝**805.086954秒**。Node launch wall721.093412秒との差は補助層費用で別記 | 初回と後続で重なる再利用対象を新規完成unitとして二重計上しない |
| 標準本体／各leg | root起動0。実行済み本体コマンド0、Rust/DOC/Web/UX/TOOL全leg未実行 | 本体0は「0秒で成功」ではなく未起動。全体wall・Server各suite/case/phase・内部build/fixture/DB/待機/cleanup/並列競合の現在秒はN/A |

長時間Bash（880/770秒指定）は受理・終端しており、正規長時間APIが不可だったという証拠ではない。初回は補助監視の不備、後続は準備deadlineであり、製品testの失敗とは区別する。残約95秒を同未完buildの盲反復・別profile/flags・cache resetで消費せず、追加build/rootは行わない。前のF833.154秒（13分53秒）／AN745.199秒／BC3308の952.566753秒は各旧sourceの実測のまま保持し、新787bの値・速度差へ付け替えない。BOのposts局所改善は維持するが、今回の全体効果は測れなかった。

既軽量rawは外側準備の総秒と通知内容までで、各compiler/link/lock待機へ秒を分けるmarkerはない。805.087秒をServer本体やfixtureの時間と呼ばず、外側準備内の細分残差は未分類とする。旧失敗のsource別意味表・BM timeout・BN link失敗・旧BK終端unknownも保持し、BPでは旧55caseや後続回帰の新passを得ていない。

### 監視拒否と権限の限定

BPの資源診断委任（RAM8GiB下限等）とmainのcommand capabilityは今回の限定診断の根拠だが、任意host読取やDeno processのcapability拒否を無視する根拠にはならない。初回Deno拒否後、`--allow-all`を追加せず当該callbackを除き、Node補助監視が同じ`/proc/meminfo`を読んだ事実を保存する。単にNodeで読めたことを権限証明とせず、この経路変更と既資源権限の関係を未確定点として独立レビューへ渡す。途中報告の「API迂回なし」は追加Backend actor/grantがなかった範囲を超えて確定する表現として強すぎたため訂正する。後続監視は03:18:50に終端し、以後同対象の追加監視は停止した。監視権限の未確定点を解決したと称して再実行しない。

原記録は同Workdir `target/t921-bp-20261209/` の `prep-task.json` / `prep.stdout` / `prep.stderr` / `prep-launch.stderr`、`after-prep-supervisor-failure.json`、`prep-recovery.json`、`prep-recovered-task.json` / `prep-recovered.stdout` / `prep-recovered.stderr` / `prep-recovered.result.json` / `prep-recovered-final.json`、`prep-recovered-launch-final.json`、resource記録、`resource-authority.md` に保持する。原ログはWorkdir限定であり任意cloneからの可読を約束しない。ソース変更なしの過去証拠は必要な静的判断にだけ参照し、未到達の全体成功を作らない。

### 不足準備の理由・残targetのoffline照合

**BN/BOが準備したのは通常全targetではない。BPの15 nonfreshはその選択外で、Server libtestはfreshだった。** 保存済graph/実artifact receiptとGit objectだけを照合し、新build/check/metadata/host監視は起動していない。BNの実準備は `--lib --test store --test migration --test posts --test filesystem_capacity --test remote_capacity` の25 test roots、750 artifact中749fresh。BOの実準備は同package unionでも `--test posts` の1 root、190中189freshだった。packageをfeature unionへ含めることと、その全targetをbuildすることは違う。

BPのnonfresh 15を共有意味field（source/kind/name/features/mode・profileの共通field）で同定すると、Server非test lib・bin本体/bin harness・CLI test・example、Plugin-runtimeの3 integration tests、config-source example、yoi bin harness、Worker-runtimeの2 bin harness、Workerの3 integration testsになる。これらのexact unitはBNの選択graph/BO posts graphと両実receiptに無い。Server libtestは `prep-recovered.stdout:904` でfresh、非test libは `:853` でnonfreshなので、同じServerでも代替にならない。Serverは既test override opt1、他targetのopt0と一律にしない。081e→787bの変更はposts fixtureと文書だけ、54 manifest/lock blobと関係6crateのtreeは不変で、C1がこの15unitを広くinvalidateしたとはいえない。未選択だった事実は分かるが、さらに昔のcache状態やCargoの厳密なdirty理由は未確定で、cache全体の破損を原因にしない。

最後の `:927–929` はworker packageの `crates/worker/src/lib.rs` に属する診断で、`subjektiv_memory.rs` / `manage_worker.rs` のcfg(test)内に到達した。非test worker libは既にfresh、3 integration testsも完成通知があり、最後の未完対象は**Worker library test harness（libtest）**と同定できる。worker-runtime binではない。compiler frontendの処理は証明できるが、libtestの完成artifact/実rustc argv/link開始終了は無く、timeout時のcodegen/link段階・残秒・最終executable hashはunknown。「linkだけ残った」「link stall」とは断定しない。

通常Rust静的138 IDへsource pathとkindでjoinすると、BPのtest executable通知は **35＝fresh24＋nonfresh11**、通知なしは**103**。最初の中断準備はtest executable通知0なので増分0。最終保存statと35pathの対応はあるが、旧mtimeの再利用もあり、全build成功・現在登録名・test passや、未通知binaryの物理的欠如の証明ではない。35件全名と103件全IDは同Workdir `preparation-audit/{RESULT.md,evidence.json}` に列挙した。保存workspace graph1015unitのうちartifact比較対象894に対し未通知123（test103/build20）；771通知は共通fieldで687一意・84複数候補のため、全fingerprint一致を認定しない。DOC/Web2/UX/TOOLの5 legはこのRust binary分母の外で全未実行。

親は監査子の保存RunCompleted・全RESULT・audit実装とterminal receiptを実読した。監査は保存raw/graph/Git objectの範囲であり、実行結果・権限証明や新しい通常全体成功を作らない。`prep-recovered.result.json` が実terminal receipt、`prep-recovered-final.json.result` がその写しである。原記録・sourcehash/行番号・曖昧性は同監査JSONへ保持し、buildを再送せず不明を返す。

### 32suiteの意味レビューと未閉鎖範囲

**N143/R31/P4/U108 → N143/R57/P10/U76、39.86%、全体判断残86。** 元Uの32 IDを重複なく選び、26 R／6 Pとした。新R26は変更不要20・候補を持つ6、実装/測定/新規採用0。R合計は変更不要43・未実装候補を持つ13・既BOのC1実装検証/採用1。異なるsuiteをまたぐ同じ候補機構はsuite処置の件数と区別する。元の巨大4 Pは不変で、今回の部分読取だけでRへ進めていない。

| 既存ID群（省略のない選択32、各prefix内の列挙） | 新状態・判断 |
|---|---|
| standalone：host／subjektiv／jobs `[test]` | **3 P**。全case/helper群は読んだが、lease証明/復旧、Subject admission/抽出/統合結果、JobStore attempt/cleanup全経路が未閉鎖。実Host/永続store/別processの保証をpure fixtureへ置換しない |
| standalone：selected_subscription `[test]` | R変更不要。実子1・rendezvous・複数protocol接続で選択read-only/外国Session拒否/再接続と他接続存続を保つ |
| worker：compact_events_test／controller_test `[test]` | **2 P**。全case群/同梱診断/入力供給helperを読み、compaction CAS/保護入力・Controller全状態機械とwaitごとの正しいsettlement fenceは未閉鎖。候補だけでRへしない |
| worker：session_metrics_test／feature_invocation_test／failure_results／restore_test／internal_subworker_restore_test `[test]` | 5 R変更不要。実store/reopen、effect前後の認可・receipt/replay、早期restore拒否、親scope/metadata投影の必要接続を維持。internal restoreは通常runnerのallocation隔離が必要で、単なるTempDirだけで全writeを閉じたとしない |
| worker：system_prompt_template_test `[test]` | R候補。builtin template-mapの不変準備だけの再利用余地。各変更bodyのcatalog/parse/render、実Worker/store/AGENTS/compactionはfreshを保つ |
| runtime-api：startup_http／startup_storage `[test]` | 2 R変更不要。前者は実generated client+HTTP status/media/header、後者はHTTP非依存codecと独立保存事実の境界。codec Knownを実DB保存成功にしない |
| runtime-api：startup_contract `[test]` | R候補。54通りの独立操作codec行は全保持し、不変fixture構築だけの移動・1000深さ入力をdepth16+1へ寄せる余地。byte32769のcap+1は必要 |
| client：backend_workspace `[test]` | R変更不要。exported DTOとWorkspace未選択の早期拒否2case。inline HTTP/auth unitをこのIDへ混入しない |
| server-api：server_api `[lib]` | **1 P**。191静的宣言をscanしたがroot/main tests・TS module・他38 sourcefileの未閉鎖範囲を残す。OpenAPI局所読取はlibrary全体の判断ではない |
| server-api：worker_create_contract／merge_request_lifecycle_contract／runtime_enrollment_contract／subject_delete_contract `[test]` | 4 R候補。canonical graph重複構築/不要JSON往復という同一機構。全3 client×3 status、MRの有効/無効schema、署名field/境界/owner-proof区別、DELETE/旧route欠落/unknown入力拒否を維持 |
| server-api：error_schema_identity／ticket_subject_contract `[test]` | 2 R変更不要。実6 domainのspecialization collision・Subject正確identity/legacy監査/spoof拒否は小さく必要 |
| runtime-api：runtime_api `[lib]` | R変更不要。root18＋control4＋management1＋startup1の24静的宣言、実generated HTTP接続とpure projection/codecを区別。保存/実行効果の証明へ拡張しない |
| api-macros：http_adapters／error_hooks／binary_responses／openapi／error_metadata／compile_fail／renamed_dependency／expansion `[test]` | 8 R変更不要。実HTTP timeout/media/byte±1・independent schema parser・fresh決定性2生成・実file export・34 UI入力と診断pair・renamed consumerの実compiler保証を維持。成功cacheやtoken-only拒否へ置換しない |

[同じinventoryのbpFollowup](inventory/review-coverage-bi.json)に元状態/現状態・保証/判断・root sourcehashと未閉鎖部を追補し、BI/BM/BO snapshotはdeep-equivalentに保持した。旧141＋既Workdir capacity2、通常/optionalの区別、分母増減0を維持する。親は子の保存RunCompletedと全体判断根拠を実読し、参照192path（履歴target artifact1を含む）の同定と全462静的宣言の座標/名前を照合した。新R26内の140宣言を現在の登録/pass数へ読み替えない。P6の322宣言を読取数の多さでRへ換算しない。全test/helperのhash確認は全製品行の意味監査ではない。

両子の `meaning-{execution,contracts}/{RESULT.md,evidence.json}`、親 `coverage-parent-audit.json` / `contracts-parent-audit.json` が読了群・caller/拒否経路・partialの正確な未閉鎖範囲を保持する。静的判断はsource787b上で成立し、今後の文書追補だけのsourceへ実行passを付け替えない。read-only子は必要なsource読取と低費用offline監査だけを行い、compiler/test/DB writerは起動していない。

### 候補の順位と限界

今回のroot実測がないため、**現sourceの実コストによる全候補順位は未確定**である。以下は機構の具体性と保証/検証費からの暫定順であり、採用速度成果ではない。

1. **BP-OC1（新R4＋P1）**：canonical digestが全graphを構築/serializeした後、documentが全graphを再構築する。約1.62MBの現OpenAPIは実全contractであり削らない。構造assertだけの`as_value`利用やtest-local immutable準備に余地はあるが、fresh canonical bytes/determinism/TS入力serialize・mutable拒否builderを残す。異なるintegration executableをOnceLockで横断共有できるとはしない。旧3308のServer API合計約15.5 process秒・個別contract約1.8秒は旧条件の参考で、今の費用/節約秒ではない。
2. **BP-E1／execution:C1（P）**：Journal over-byte fieldは20 ASCII bytes×32768＝655360 bytes（640KiB）を32KiB capへ渡す。1639反復なら32780 bytesでfield単体がcap+12になるという静的縮小案。実Journal/compactor fallback・safe warning・秘密非漏洩・source非改変の同等性をまだ実行しておらず、回避622580 bytesを速度へ換算しない。
3. **BP-E2／execution:C2（P）**：Controllerの正の完了待ちに50/100ms sleepがあり、正しいsubmissionのsettlement fenceへ置換する余地。RunEndや初期Idleだけでは順序保証が足りず、negative absence/coalescing/timeout窓は残す。旧BMの不採用C2とは別の子内IDで、旧C2の再実験/採用はない。
4. **BP-E5／execution:C5（R）**：system promptの不変builtin map準備だけを共通化する案。実変更bodyのparse/render/compaction/seed捕捉は独立に残す。旧suite2.204秒は現costでも帰属秒でもない。
5. **BP-E3/E4／execution:C3/C4（同じR1）**：startupの54入力の不変fixture準備、depth1000→17の案。全codec組合せは維持し、旧suite約48msと小さい静的差から低優先。旧config-source C3とは別ID。

C3（旧config-source、旧約0.189秒）、W1/H1–H3、旧Plugin2候補は未測定/未採用のまま。初回外側buildの高速化や失敗を0化する処置と混ぜず、今回測れなかった全体critical pathに対する順位を創作しない。既BO C1の局所効果と必要保証は維持し、新候補を実装採用数へ足さない。

## BQ追補：df5dの標準全体失敗と32対象の意味レビュー（2026-12-09）

**通常143対象は全て到達・終端したが、標準rootは失敗した。修理候補はコンパイル前の局所launcher拒否で未検証のまま保全・分離し、この追補は記録だけである。** 固定sourceは `df5d131e8509ea3c4f40c0b844d850f29c49f8e6` / tree `464d028b5134b4fe0f585ad914d5704e0d3788d5`。787bとの差は既存文書3ファイルだけ。BQ記録候補も製品/test・manifest/lock・依存・runner/shared init・生成物を変えず、元の実失敗を成功へ付け替えない。

### 1回の通常準備と唯一の標準root

AGENTSから到達する検証規則、`deno.json` と `tools/test.ts` に従い、既target/cache、通常workspace feature union/profile（Server opt1を含む）、compile1・両Rust wrapper空、標準isolation/軽量記録、`deno task test --jobs 12`を使用した。Linux x86_64、rustc1.99.1/Cargo1.99.0/Deno2.9.8は継承条件であり、全Hostの無負荷・完全warmを主張しない。jobs12はtop-level上限で、Server/Worker/WorkerRuntime shardは1 test thread、他の大きいRust shardは2。任意E2E/browser/systemd/UI操作は通常分母に入れず未実行。RAMは未観測、`/proc/meminfo`再読と監視wrapperは全経路で使用しなかった。

| 実到達と成否 | 実秒・件数 |
|---|---|
| 新BQの通常no-run準備1回 | 03:57:24.779–04:06:29.547Z、**544.760225413秒、exit0/build-finished true**。894 artifact＝828fresh＋66nonfresh、138 test executable。BP未完Worker libtestも完成 |
| 唯一の通常root | 04:07:13.738–04:20:51.126Z、外側launch817.388秒、runner **817.343470779秒、exit1**。内部buildは894/894fresh、138 listing成功 |
| 通常論理対象 | Rust138＋DOC1/Web2/UX1/TOOL1＝**143**、missing/extra/duplicate0。旧141からのWorkdir2追加を維持 |
| 実行単位 | Rust425 shard＋他5＝**430、388pass/42fail**。timeout/cancel/signal/unfinished各0。140 IDはexit0のみ、3 IDに失敗 |
| Rust実case終端 | **8754pass/76fail/58ignored/0measured＝8888名**。binary-qualified selectionと終端名の欠落・重複0。空target7は成功receiptであり追加caseではない |
| 全通常領域のcase集計 | **10793pass/76fail/79ignored/0measured＝10948**。実行単位・論理ID・静的宣言とは別の分母 |

filtered-outの反復483965件と、Standaloneの自己起動子の重複出力はcase数へ加えない。全430実行・138列挙・2準備の570 receipt triplet＋inventory/summary＝1712ファイルを親が再hash照合し、430 receiptと8888選択/終端名を照合した。138の保存features/profileは準備と一致する。準備時binary内容hashは保存されておらず、size/inode/切捨てミリ秒mtimeの継続だけからSHA一致を主張しない。

### wall、各leg、Serverと未分類

| 重複しないrunner区間 | 秒 |
|---|---:|
| metadata | 0.036228002 |
| 通常Rust build | 0.423227059 |
| Rust全列挙wall | 0.839001162 |
| DOC Cargo compile準備 | 0.321678944 |
| execution（並列scheduler/finalizationを含む） | 815.685182705 |
| 上記以外のrunner残差 | 0.038152907 |
| **root wall** | **817.343470779** |

外側準備＋rootは**1362.103696192秒**。root内のbuild/DOC準備を再加算せず、準備時間を速度改善へ混ぜない。並列taskのprocess経過秒和9692.111034949（DOC準備を一度除くと9691.789356005）はwallやCPU秒ではない。外側launchとrunnerの約44.529ms差、各境界clockの丸めをDB/lockへ割り当てない。

| leg | receipt秒 | pass/fail/ignored |
|---|---:|---:|
| DOC | 24.452843335（別clockのbody24.132713379、compile準備0.321678944） | 13/0/21 |
| Web unit | 35.597894037 | 990/0/0 |
| Web component | 9.910370798 | 975/0/0、77file |
| UX unit | 5.506802418 | 26/0/0 |
| TOOL | 13.901899174 | 35/0/0 |

これらは互いに並列で加算不可。DOC独立clockの和の約1.549msずれも保持する。Webのtransform集計をreceiptの加算可能な内訳にしない。

主Server libは153 shard、147pass/6fail、2395pass/6fail/47ignored、**8481.322774078 process経過秒**。遅い上位shardは46/124/94/36/107で、それぞれ115.810/114.175/112.822/100.769/94.782秒、各16選択caseである。原ログにcase別開始終了・fixture/DB/内部build/待機/cleanup markerはなく、**個々のcase秒や上位case順位、内部phase帰属は未分類**。各混合shardを代表1caseへ帰属させない。receipt mtime−経過秒によるServer envelope約763.610秒、最後のServer到着後約52.060秒はfile到着の推定で、spawn/critical pathの実測ではない。

比較は旧BC3308のwall952.566753秒・141 ID/8564 Rust名/412 shard/417passと並べられるが、BQは143 ID/8888名/425 Rust shardで失敗経路を含む。増324名（Workdir新2targetの11＋既target313）を原表へ対応した。source/closure/負荷・混合cache/選択/結果が異なるため、差135.223秒を同条件の全体速度改善と認定しない。旧F833.154秒・AN745.199秒も旧source値のまま。BPの初回Cargo終端unknown、後続721.013954秒timeout124・保守費用805.086954秒、BK終端unknownはBQの成功準備で上書きしない。

### 失敗診断、未検証修理と権限拒否の限定

| 元の失敗群 | 意図・原因と今回の到達 |
|---|---|
| Server6case（6 failed shard） | migration152導入後の古い終点/保持151 fixture・receipt検査5件、明示purge inventoryのreceipt表欠落1件。保持世代/移行機構を変えず修理案を作成。cascadeにより元から消える表なので、元ログだけでデータ漏洩を認定しない |
| Worker66case（34 failed shard） | 独立診断はinventory順序6/read-only2/catalog3/related page9/lifetime conflict1/diagnostic wrapper1、認可media/typed verdict不整合42、parent typed1、未解決read sequence1の10機構。先行14fixture対応に親の8原失敗対応を加えた**22case向け候補**を作成したがpass未認定。**残44は未修理** |
| Server API4case（2 failed shard） | 現生成元に対する3 TS provenance digestとpermission OpenAPI artifactの陳腐化。保存された正確な通常example binaryで4生成commandは全exit0・計0.108465309秒。生成成功はlibrary-test成功ではない |

Workerの認可fixture42行のうちTicket14行には、fixture修正後にも型付き拒否→文字列→OutcomeUnknownへ劣化し得る静的経路がある。これは先行の別14fixture対応や追加14失敗ではない。typed cause、拒否前のno-observation/dispatch、live revocation、detach/cleanup保証は変更せず、この製品経路は未修理。W66の認可counter7対6も機械的変更で解消しない。全76caseの原log/固定source宣言・panic座標、仕様/意図/最小対処案は同Workdirのroot/Worker診断にある。旧55行の現名/後継4名対応は54行pass・F25（purge inventory）1行failで、旧失敗解消完了や新76失敗の免責にはしない。

04:46の自作 `repair-compile.ts` 起動は、read/write/run/envだけのargvで`sys uid`を欠落させ、`prepareTestIsolation` → `tools/test.ts:586`の`process.getuid()`でNotCapableとなった。**Cargo/task保存/execute未到達、修理compile/test0**。標準taskの実argvには`--allow-sys=uid`があるが、定義や過去root成功は現在grant/再開許可ではない。5分read-only照合で、対象はtarget配下namespaceの所有者/symlink拒否に必要なcheckであり、meminfo監視とは別と確認した。Host全体禁止・長時間command API不可とも断定しない。指示によりsys追加、別入口/runtime/actor、guard除去、同launcher再送、新compileを行わず停止を維持した。

修理15path/28155bytesは固定df5dに対する `dirty-repair-preserved.patch`（SHA256 `76912085b64352c6558a30df05238ed4bea6ee96e1cddefceb82bdd29c3c5537`）に保全した。現dirtyとの差の完全一致・逆適用checkを確認して記録sourceから分離し、clean/fixed codeと前方再適用checkを確認した。未検証修理はこの文書候補に含めず、独立review/採用/全体pass0化は未達。正規修理検証の再開は現在の明示停止下では行えない。root生成のConfigTreeSnapshot.ts format差も元bytes/patch/hashを保存後、HEADと完全一致へ戻した。生成check60passはroot全体成功ではない。

### 32 IDの意味レビュー

**N143/R57/P10/U76 → R81/P11/U51（56.64%、全体判断残62）**。exact32 IDは重複0、旧U26から24R/1P/1U、既P6は全てP維持。新Rは変更不要21・候補持ち3、実装/測定/新規採用0。R合計は変更不要64・候補持ち16・既BO採用1。全case群/主helper/製品callerと拒否/結果、実接続の必要性・過大さを判断した静的件数で、実pass/保証全域監査とは異なる。[同じinventoryのbqFollowup](inventory/review-coverage-bi.json)に32 IDの元/新状態、理由、root hashと具体未閉鎖部を追補し、BI/BM/BO/BP snapshotを保持した。

- execution側16：worker_events/service_contract_architecture/server_config_cli、MCP stdio、agen transport_retry/response_completion/engine_state/image_recovery/callback/annotated_historyの**10R**。Standalone host/subjektiv/jobs・Worker compact/controllerの既5Pとagen parallelの新Pは未閉鎖caller/lease/store/settlementを明示して維持。
- contracts側16：Feature permissions3、error-contract、builtin catalog、PDK3、config-source-wasm、plugin-plan、Flow、Memory、Secrets、Subjektiv APIの**14R**。Manifestは定数の部分読取のみでU維持、Server API libは191宣言/38file mapを全体判断へ換算せずP維持。
- 親は保存RunCompleted・両RESULTを実読し、source/helper223pathの固定df5d Git object/current hash一致、592静的宣言座標、旧状態・分母を照合。宣言数はfeature登録/実行数ではない。MCPの実子/pipes・Secretsの実temp store、権限Hostのfresh registry、PDKの実WIT生成/ABIをpure fakeや共有mutable fixtureへ置換しない。

候補の優先は**主Serverの実測costが支配するが内部帰属未分類**という範囲まで。BP-OC1のServer API canonical graph重複準備は未実装/未測定、異なるexecutable間で不変cacheを共有できるとはしない。MCP BQ-M1は通知/応答のbounded fenceへ正待ち50ms×2を移す静的案で、samplingのstdin順序や実子のexitを保つ必要がある。BQ-M2はEOF shutdownと古いfixture内assertの親への伝播の静的不一致で、未再現のまま別途診断する。agen BQ-A1/A2はUTF8 cap+1とusage observerによる20ms正待ち置換、Flow BQ-F1は不変definition準備だけの再利用という低優先案。Flowのone-Met＋Indeterminateと説明の静的不一致/負例不足も未再現・未修理であり、速度修理へ混入しない。旧BP byte縮小/Controller fence・C3/W1/H1–H3/Plugin候補も未測定採用なし、BM C2不採用は維持。文字数やliteral sleepを節約実秒へ変換しない。

### 証拠と記録候補の確認範囲

原証拠は同Workdir `target/t921-bq-20261209/` の `preflight.json`、`prepare-{task,final}.json` とraw、`root-location.json`/`root-launch.txt`、`root.stdout`/`root.stderr`、`root-audit/{RESULT.md,evidence.json}`、`legacy55-result-join-v2.json`、`meaning-{execution,contracts}/{RESULT.md,evidence.json}`、`parent-evidence-audit.json`、`worker-diagnosis/{RESULT.md,evidence.json}`、`server-repair/`/`worker-repair/`/`api-repair/`、`repair-compile-launch.stderr`、`repair-separation.json`、保全patchにある。root実receiptは `root-location.json` が示す通常 `target/normal-tests/` に保持。ローカル限定で任意cloneからの可読を約束しない。存在しない `repair-compile-final.json`/回帰finalを実行証拠にしない。

この記録候補は文書3fileだけなので、固定df5dの通常失敗runは**当時の条件の再利用**であり新実行ではない。旧root check/formatも履歴のまま、今回は再実行していない。新規確認は原raw/receipt/source/hash・意味集計と文書JSON/リンク/命名/差分の整合だけで、修理codeへ流用しない。新root/check/compile/局所test、任意E2E・UI描画変更/目視、新最適化実装はない。完全sourceの独立NO FLOW reviewと保存publicationはMRで追い、記録の承認を製品passや権限の事後許可と混同しない。T-921の全体失敗0、Server内部時間説明、全143意味レビューは引き続き未達である。

## BR以降の対応（2026-12-16）

**意味レビューは旧143 IDでR83/P9/U51（58.04%、残60）。** [BR報告](../t921-br-worker-20261209.md#意味レビューの有限追補)の16 ID中、新規は `standalone/host[test]` と `standalone/jobs[test]` のP→Rだけ。実接続・回収保証を残す判断で、BR-H1/J1は未実装。既Rの再読3件を加算しない。[同表のbrFollowup](inventory/review-coverage-bi.json)はBQ後に適用する。BSのWorker全件成功（MR seq3）は意味判断ではなく、CCのMR seq30も58.04%を残す。T-921 #211–237とGitにそれ以降のID別R増分の裏付けなし。旧Workerだけの記録・旧Workdirのrawは再照合しておらず、作業なしとも断定しない。

### 採用履歴

T-921の統合投稿番号とMR先頭8桁。各承認・公開sourceは `hare/develop` の `b8fb7529c` までのGit履歴に含まれる。途中案や局所検証の全体採用を意味しない。

| 投稿 | MR / source | 採用範囲・留保 |
|---|---|---|
| #210 BR | `01a25bc1` / `bb5634923` | 統合後 `6b555d28b` 基点のWorker typed認可・fixture。BQのWorker66名中65成功、W66失敗。Server6/API4未実行。 |
| #212 BS | `01a25c19` / `6080eb9f9` | 古いcheckoutをlive観測前に拒否。W66の厳密な非観測を維持、Worker 1639成功。 |
| #215 BT–CC | `01a25c4a` / `f7675cce1` | Server/APIのschema・purge・enrollment修理。startup型消去とschema参照再利用は撤回。opt0部分検証の中断11 processは成功扱いしない。 |
| #218 CM | `01a2631f` / `f3fe03b31` | Journal UTF-8入力の縮小。#217で不採用のCJ（121→101）とは別。#216のPlugin再open案も依頼だけでは採用に数えない。 |
| #219 CN・#220 CP | `01a2634c` / `eb44e2c0d`、`01a263a6` / `0265286f2` | Runtime置換のactivation・永続receipt待ち、Subject Stopの同期とstale拒否。 |
| #221 CT・#224 DA | `01a26411` / `ebab75a1d`、`01a26b83` / `24894fb56` | TypeScript生成と読取試験を分離。manual Completeの予約下で認可照会をreaderへ。 |
| #229–231 | `01a27137` / `17ff8cebf`、`01a277af` / `63d9f320e`、`01a277fc` / `ead25364b` | 通知失敗時の観測、Web/UX PNG型・契約、共通診断gate。#232の単独39成功は通知修理の証明ではない。 |
| #233・#235 | `01a27cce` / `d5e028623`、`01a27d42` / `b8fb7529c` | 通知順序競合・Job回収待ちを修理（過去timeoutとの因果未確定）。次に1 lookup内の所有DB二重openを解消。 |

### 通常実行との照合

#235 MR seq3（検証）/5（承認）/6（公開）と `target/history55/finalB.json` でB warmを特定。`inventoryCrosswalk` 記載のrunで `inventory.json` のbinary絶対パス→`build.stdout` のexecutable→`metadata.stdout` のpackageとtarget名・kindを結び、入口パスをGit treeと旧表に照合した。`yoi/yoi` はbinとlibを分ける。Rust旧138すべて一致、追加はCT `config-source/typescript_contract[test]` と#229 `protocol/notice_checkpoint[test]`（各U）。`summary.json` のdoc・Web 2・UX・toolも旧5 IDと一致。**145論理対象＝140 binary＋5。実行は429 shard＋5＝434成功**（inventoryRefで対応）。旧Rを現版へ移さない。

- `deno task test` jobs12、B warmはRust 8921選択＝8863成功/0失敗/58 ignored、doc 13成功/21 ignored。任意E2E等は別。A `d5e028623` → Bの準備済みwallは761.543→763.295秒（実行759.158→760.898）。[RUST-X4の代表2件直列平均](../t921-catalog-20261216.md)は70.751→56.308秒だが全体短縮は未確認。doc再準備ありのB 924.067秒、#234のA 1142.957秒とは分ける。
- [旧49 suite・55件](../t921-history55-20261216.md)はBQの76失敗とは別。Bでも同名51＋後継4（F06/07/10/53）＋補足18の計73名を `finalB.json` の選択名・stdout位置と照合し個別ok。**F01のcommit書込失敗伝播、F33の旧Stop Conflictの根因は未証明**。この追補は保存結果の照合で、新規実行ではない。
