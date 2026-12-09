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
