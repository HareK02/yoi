# T921 通常rootの実行証拠（source別）

## acaf20aeb候補の最終通常root（event12追補）

親が実行した候補の[runner raw](../../../target/normal-tests/2026-11-29T08-27-25.591Z-bf44df35-ff31-4e0d-bc40-a126088ff906/)と[observer](../../../target/t921-integrated/integrated-candidate-1795940845513/)のsummary/start/observationを読取確認した。source `acaf20aeb7a21116cc49761f52e7cff8822aac9a` / tree `1ab9f1da5bdc82921df710b7228ae65b68ff0715`、b079からMR/chatの2fixtureだけList→Details追随、製品変更なし。start.jsonは並行docs-only dirty2fileを記録し、同observerの[docs-before.patch](../../../target/t921-integrated/integrated-candidate-1795940845513/docs-before.patch)がその差分を保持する。code固定とdocs dirtyを混同しない。実行後の生成TS副作用は[BUILD-X3のD返却](build-runner.md)へ接続する。

結果はroot **1124.650226s、build0.383156s、execution1124.171237s（discovery内包）**、jobs8、134binary/8415選択名、408suite＝363pass/45fail、timeout・取消0、exit1。先行する[targeted raw](../../../target/t921-phase/fixture-1795940332962/)のsummaryと10結果は旧失敗9case＋Details現在開示grantの拒否負例1caseが全pass。選択build247.874sは準備枠であり実行短縮へ混ぜない。対象9caseの本題到達回復は確認できるが、標準全体成功ではない。

b079 warm1183.623→候補1124.650sはsingle前後で、失敗待機経路からclaim/review等の本題への到達差とcache条件差を含む。**一般成功経路の速度改善率とはしない。** 適合復旧をT921全完了、全失敗解消、独立review/target反映へ繰り上げない。A–Dのb079診断は[索引](README.md)と領域記録に接続する。D追加解析は下記の条件付き親case照合で旧383曖昧＋子1名重複を解消した。分析自体で新test/buildは実行していない。

[派生照合summary](inventory/rust-warm-status-summary.json)と[方法・全参照hash](../../../target/t921-area-runner/STATUS-RECONCILIATION.md)を確認した。各inventoryRefの親開始名を選択集合へ一度ずつ対応し、親failure listとignored名を確定したうえで、最終親footer/exit/選択総数が完全一致する場合だけpass残余を帰属する。Git stdout混入やshould-panic suffixを隣接行の推測で割当てず、同名子2回を親重複としない。両run8415名ずつ、warm8297pass/63fail/55ignored→候補8307pass/53fail/55ignored、status unknown0。選択集合差/新fail名0、10fail名除去/53保持。対象9case全て回復、同居plugin失敗が残る2shardと対象外external-grant1caseの回復によりsuite増は8で整合する。対象外回復をfixture変更の効果としない。保持52caseは限定panic signature一致、残る `embedded_service_audited_recovery_wakes_same_controller_and_restore_keeps_cursor` は `runnable/available` から `Service initial factory lease did not converge` へfailure modeが変化し、回帰/環境とも未分類。全名statusの照合を全原因・全子回収・全保証監査へ繰り上げない。

mode変更1件の[caller/共有source照合](../../../target/t921-area-runner/FAILURE-MODE-FOLLOWUP.md)では変更2fixtureからの直接呼出しはなく、対象・共有init/Cargo/lock/runnerは不変。Wの360行assertはinitial lease成立後、Cの812行timeoutはそれより手前であり後段到達ではない。Dの交互比較はwrite scope不足でnot_runのまま、親が[別の新実行4枠](../../../target/t921-phase/mode-compare-1795943068839/summary.json)を通常隔離・内部1thread・逐次B1/C1/B2/C2で行った。baseline4.427654/4.574745秒、候補4.858478/4.237280秒、全てexit101/0pass1fail0ignored、timeout取消0で360行runnable/availableを同じく再現。812行initial lease timeoutはこの2対では再現せず、負荷依存回帰/環境とも原因未分類を保持する。元root同条件の速度比較ではない。binary/source対応の限界とSHA-256はDのJSON、親の方法はtarget/t921-phase/mode-compare.tsとMRseq6に保存。source変化はreportのみで新build/rootは実施していない。

### 候補の検証・再利用・残る失敗

候補の新規検証は通常root全体（Rust全134binary/全403shard、workspace doctest、Web unit/component、UX/tool）、先行10case、root `cargo check`（90.206s、pass）、`cargo fmt --all -- --check`（5.946s、pass）である。rootには変更crateの全通常targetを含み、同じ試験を別feature-unificationの `cargo test -p` で重複実行していない。命名検査は新report proseの不許可語1行で最初failし、語彙修正後の再実行はpass（`final-check/names-fixed.stdout`）。生成TSは候補でも初回保全patchとbyte一致する整形差が再発し、保全後に復旧した。製品の型・認可・API、依存/lock、features、runner、既存timeout、assert/ignoreは変更していない。

候補追加失敗の `workspace_admission_tests::create_and_restore_session_callbacks_finish_while_deletion_start_waits` は、保存したb079 binaryと候補binaryで交互2対の単独実行を行い、**両方とも2/2で同じ `create/restore did not reach Runtime: Elapsed` を実再現**した。baseline6.967/7.709s、候補6.363/6.396s、各exit101、suite timeout/取消なし。rawは [added-failure-check](../../../target/t921-phase/added-failure-check/)、baseline binaryのSHA-256は [instrument-identity.txt](../../../target/t921-phase/instrument-identity.txt)。これはこの1caseだけの変更前再現証拠であり、残る全失敗の免責や原因確定ではない。単独比較は通常root jobs8の速度比較ではない。旧/new exact failuresetの追加解析と合わせて分類する。

passing普通API2case＋実接続1caseの一時phase計測は [run-1795939676757](../../../target/t921-phase/run-1795939676757/) と [run-1795939986685](../../../target/t921-phase/run-1795939986685/) に保持する。後者は3case pass、普通API template準備約636ms（587page）、Backup約31.5ms/configure約16.7ms、次の別DBはBackup約40.8ms/configure約18.6ms、seed約25〜27ms、startup約212〜231ms。実接続startup約523ms、case全体約4.686sだった。これらは局所診断で、jobs8 rootの同じphase秒ではなく、fixtureが全Server費用を支配すると認定しない。schema compose/materializationも本体/回収も残るため、未測定の期待DDL/cache案は実装していない。一時printはpatch保全後すべて復旧済み。

診断の最初に `cargo test -p yoi-workspace-server --lib --no-run` を選び、通常workspaceと異なるfeature-unificationの準備が発生して300sで未完timeoutになった（test到達なし）。その後は通常 `rustBuildCommand` のclosureへ戻し、229.579s/156.093sと候補準備247.874sを実行時間と別記録にした。既存target/cacheは消さず、これら準備費を改善効果へ混ぜない。候補rootのobserver設定にはpublic ceiling3600sとあるが、実際の公開Bash指定は2400sで、1124.650sの通常終了までどちらの上限・guardも発火していない。

最終MR sourceがこの後のreport-only commitを含む場合、acafのcode/runner/Cargo/lock/生成元と不変であることを差分確認して本root証拠を再利用する。文書更新だけを理由に全suiteを再実行せず、link/diff/命名検査を別に行う。[親によるA/B/C raw hash再照合](../../../target/t921-phase/parent-area-hash-verification.json)は522/1218/32参照すべて一致（対象間重複は別計上、unique1764）で、新test実行ではない。明示E2E/実systemd/全生成feature/目視は未実行。全体改善の受入は未完である。

## b079統合後の通常rootとwarm基点（2026-11-29）

**通常rootは終了まで到達したが失敗を含み、全体改善率は未確定である。** 下の2402cce1有限試行は当時のまま保存する。最新の8領域・既存IDの到達/残り/採否は[索引の現況表](README.md#現況の全体表2026-11-29b0794e9)へ戻した。この節は既存raw・診断の再照合で、新規test/buildではない。

### source・条件・rawの対応

両runのsourceは`b0794e955ea123e1700667376b77b2af8d9c28fe` / tree `310bec553d8e207bb76e9d2b6224594b39e881a6`。observerのstart.jsonは両方tracked cleanを記録する。正規入口はroot `deno task test`の展開と同じ `deno run --allow-read --allow-write=target --allow-run --allow-env --allow-sys=uid tools/test.ts`。Linux、jobs8、Server/Worker/Runtimeは1 libtest thread、他大shardは2、既存target/Cargo/sccacheを保持しprofile/featuresを速度都合で変えていない。外側buildはwrapper継承、doc/内部Cargo/testは通常isolationで、この違いは以前の条件と同じ。環境/入力hashは各start.json、Cargo/rustc版は`target/t921-integrated/{cargo-version,rustc-version}.txt`にある。

| 既存run | runner raw（summary/inventory/build/list/全result/stdout/stderr） | 外側observer（start/observation/monitor/root.result） |
|---|---|---|
| 初回 | [2026-11-29T07-09-21.228Z-57dad38b-2d82-4afa-9362-f0b1929950eb](../../../target/normal-tests/2026-11-29T07-09-21.228Z-57dad38b-2d82-4afa-9362-f0b1929950eb/) | [integrated-baseline-1795936161163](../../../target/t921-integrated/integrated-baseline-1795936161163/) |
| warm（同source再実行） | [2026-11-29T07-39-32.675Z-7c7f6a9b-e703-4dfd-b176-87b7427b5df6](../../../target/normal-tests/2026-11-29T07-39-32.675Z-7c7f6a9b-e703-4dfd-b176-87b7427b5df6/) | [integrated-baseline-1795937972610](../../../target/t921-integrated/integrated-baseline-1795937972610/) |

`integrated-baseline-1795936104668`はstart/monitorだけの先行記録で、上の初回root結果の参照先にしない。raw/診断はこのWorkdirの無視対象で、別cloneでの可用性は保証しない。一次判断に必要な条件・到達・残りは本節へ保持し、生ログは転載しない。[照合結果と参照hash](../../../target/t921-map-evidence/verification.json)は新inventoryではなく、この文書更新時の既存証拠照合記録である。

| 指標（秒、件数） | 初回 | warm | 意味/未確認 |
|---|---:|---:|---|
| root execute wall | 1671.270 | 1183.623 | いずれもexit1、root timeout/cancelなし。observer全体秒とは別 |
| 外側build | 447.378 | 0.971 | compiler-artifact890のfresh771→889。freshはcache hit率ではない |
| discovery（executionの内数） | 0.698 | 0.657 | 134binaryのlist成功、8,415選択名 |
| execution wall | 1223.794 | 1182.555 | build後の列挙・実行・保存等。suite秒の和ではない |
| suite terminal | 353pass / 54fail / 1timeout | 355pass / 53fail / 0timeout | 全408＝Rust403＋doc1＋JS/tool4、未起動/取消0。全体passではない |
| Rust最終footer合計 | 8,296pass / 64fail / 55ignored | 8,297pass / 63fail / 55ignored | 各suite最後のfooterのみ（子process footer二重計上なし）。合計8,415はselectedNamesと一致 |
| Server本体（143shard） | 8182.214suite-s | 8179.342suite-s | passing shardは98→99、累積5174.745→5232.713suite-s。case秒/fixture秒ではない |
| doctest | 181.006、timeout | 138.542、pass | 初回stdout空、compile/lock中TERM。warm46 `Doc-tests`・47 footer合計13pass/0fail/21ignored。include/compile_fail/完全名対応とcompile/実行分離は残る |
| Web unit / component | 19.766 / 8.890 | 7.764 / 7.494 | 両run940/923pass。旧fixture失敗を上書きせず、現sourceの新実行として区別 |
| UX unit / tool unit | 4.461 / 7.928 | 4.355 / 7.906 | 両run26/27pass。明示browser/E2E/CIの成功ではない |

**初回→warmの差は同じsourceの準備/cache差であり、速度改善の採用成果ではない。** 初回外側build447秒やdoctest timeoutの消失をT921の最適化率へ混ぜない。warm docでもCargo表示は117秒で、本文前の再準備が残り得るが、138.542−117を精密な本文時間と推定しない。47 footerは46所有crateと異なる出力単位であり、crate数を増やさない。warm全体は一度の基点であり、同条件反復の安定改善/最終source成功はまだない。

### b079統合による証拠の影響範囲

`git diff --name-only 8ea54335 b0794e9`は239 path（workspace-server102、subjektiv29、ticket22、worker-runtime22、workdir16、standalone13、merge-request10、session-store8、tools5、worker5、workspace-drive3、feature-storage2、manifest1、docs1）。通常runner、Cargo manifests/lock、deno/JS/Vitest設定・生成済みJS/Wasmのpath差分はこの区間にないが、manifest/保存/commandの**実装とtest集合**は変わった。したがって古い全名/保証・fixture費用・成功を無条件に流用できない。T-920の移行整理とcommand経路等の統合を含むため、旧sourceとの速度差をT921局所2改善へ帰属させない。

- 旧2402cce1の134binary/8,724名/419Rust shard→現134binary/8,415名/403Rust shard。package別登録差はfeature-storage +3、merge-request -3、session-store -3、subjektiv -16、ticket -19、tools +6、workdir +12、worker-runtime -28、workspace-drive +4、Server -265、他不変、合計**-309**。これはsnapshot間の観測差で、今回skipした数や速度効果ではない。各削除/追加名の全保証への帰属はRUST-X1/X2/X3に残す。
- R-G01はmanifest/schema準備と生成feature/出力の再確認、R-G03/04/05はretained schema/Session/Job/owner/retention/reopenの保証・fixtureの再確認が必要。`b0794e9`自身もServer retained schema収束の変更であり、古いDB費用は現値にしない。
- R-G06のstream gate commit `10a40928`、R-G07 Service commit `2402cce1`はともにb079の祖先（各ancestor exit0）。Service test fileは2402→b079不変だが、依存closure全体が不変という意味ではない。Workdir local/start/transport/cleanup/scopeは変更され、gate testにもstart_id追随がある。両局所改善の当時の比較・独立review/publishedと、現sourceでのroot到達/未比較を分ける。
- Web/UX/toolの通常4suiteは今回b079で実行成功している。一方、BUILD-X3の全生成元/feature/check・saved Wasm最新性、明示E2E/実systemd/目視はこの成功では埋まらない。R-G02/07/08の代表所属・保証読取は再利用できても、全保証の監査や通常時間の再測定とはしない。

### 支配コスト・採否を既存IDへ戻す

既存の[REPORT](../../../target/t921-cost-analysis/REPORT.md)、[aggregation.json](../../../target/t921-cost-analysis/aggregation.json)、[failure-classes.json](../../../target/t921-cost-analysis/failure-classes.json)、[schedule-model.json](../../../target/t921-cost-analysis/schedule-model.json)は**初回raw**の読取集計。新test/buildを起動した診断ではない。[WARM-PASSING-STARTUP](../../../target/t921-cost-analysis/WARM-PASSING-STARTUP.md)だけはwarm rawも参照し、passing接続の次のphase位置を示す。初回64failureの分類をwarm63へ同じ件数のまま移さない。

| 既存ID | 観察/判断 | 残りと採否 |
|---|---|---|
| RUST-X4 / R-G05 | warm Server143shard＝8179.342suite-s、passing99shard＝5232.713suite-sが残る。ordinary APIは既に空DB template→独立Backup、reopenはproduction startup。全case毎回full migrationという前提は誤り | fixture/DB/config評価/実操作/待機/cleanupは未分解。passing2case＋connected1caseの一時phase instrumentは進行中・値未採用。config materialization反復、期待DDL再構築とactual scanは**仮説**で、cache案は未決 |
| RUST-X2/X3 / R-G05 | MR7＋chat2caseのscriptがWorkerListに旧workdir_connectionsを期待してpanic。本番Listは一覧、Detailsがexact targetのlive bindingsを返す。claim/submit前に止まり、親が90s×7＋60s×2＝750suite-sの設定待機 | List→Details契約追随＋script失敗の即時伝播が局所候補。750はphase実測削減でなく、成功後の本題処理も未到達。現時点は未採用、認可拡大/旧field復活/timeout変更は選ばない |
| RUNNER-X2 | 初回durationを固定したFIFO8モデル1222.790s、理想下限1196.135sで順序だけの理論余地は最大約26.7s | 今回順序変更を採用しない。warmでの同じ効果や全jobs最適値を証明せず、Server主costを先に分解。失敗待機だけを引く仮想93.843s差も成功経路の実測改善ではない |
| BUILD-X1/X2 / DOC-X2 | 初回docはpackage-cache/build lock・compile出力後timeout、trybuild2suiteも内部compileを含む。warmでdocは終了するが主Server費はほぼ不変 | doc timeout延長/除外/結果cacheは棄却。外側fresh build高速化へ主目的を移さない。trybuild/guestのcompile/lock/encode/invokeと全反復数は残る |
| WEB-X1/X2/J / UX-X1 / TOOL-X1 | [JS fixture4file追随と採否](js-observation.md#次の有限区間-fixture追随と棄却実験2026-11-28)、[stream gate](rust.md#t921次有限区間-r-g06の実測とstreaming待機の置換)、[Service](rust-service-fixture.md)の当時の比較と負例を再利用 | JS計測経路復旧・maxWorkers/threads/cache棄却は局所判断、最適化採用0。stream約0.20s/case・Service通常約0.095s/targetとCPU約7.95s削減の2件だけ採用。Service crate全体正味短縮未確認、root改善未確定 |

### 失敗群：signatureと回帰分類を分ける

以下は初回64caseのsignature分類であり、baseline実再現/今回回帰/環境依存の確定分類ではない。doc timeoutは別。warmはこの集合から下記1caseだけpassへ変わり、残る63caseを保存stdout終端のfailures名で照合した。過去passing sourceとの最小同条件比較は未実施で、全件を既存免責や製品修理対象にしない。

| 初回signature（failure-classes.jsonに全名/ログ対応） | case数 | 所属/残る問い |
|---|---:|---|
| WorkerList旧detail読取→panic→親待機 | 9 | R-G05 / RUST-X2/X3、上の2fixture候補 |
| plugin state runnable vs available | 6 | R-G05/07、契約/fixture履歴の照合が必要 |
| 明示Workspace membership required403 | 7 | R-G03/05、現認可とfixture membershipの照合 |
| 理由本文なしearly403 vs409/404 | 2 | 上段と同一原因とは未断定 |
| erased_removal_outcome_unknown（planned/executing/failed×reopen/resend） | 6 | R-G03/04、保持・再送の本番境界 |
| Feature initializations map vs bounded array422 | 2 | R-G01/03、JS側追随とRust fixtureを混同しない |
| control_operation_id欠落400 | 2 | R-G03/05、正確なoperation fieldのfixture照合 |
| Host照会/失効Job restore assertion | 2 | R-G03、共通原因未確定 |
| pending migration Workspace unavailable | 2 | R-G05、b079保存schemaとstartupの照合 |
| inventoryでSession permanently erased | 2 | R-G03/04、read/erase境界 |
| Erased parent has no cleanup ownership checkpoint | 2 | R-G03/04、文言だけで修理先を統合しない |
| retention_inventory_unavailable | 2 | R-G03/04、inventory取得と保持の境界 |
| lifecycle stale/conflict / termination proof | 2 | R-G03、同root cause未確定 |
| その他18別signature | 18 | logging cause、BrokenPipe、revoked-policy spawn、concurrent body start、schema22vs21、accounts table、purge inventory、primary manifest、immutable input、embedded detail、callback待ち、external grant待ち、retained identity、delete count、physical erase fence、remote pacing、Session attribution、trybuild診断。詳細はREPORT/JSONへ |

初回のみfail→warm passは `server::tests::subject_authorization_tests::ticket_worker_messaging_connected::ordinary_subject::ordinary_two_subjects_builtin_coders_edit_validate_save_evaluate_and_track`（lifecycle stale/conflict群、body/stopの409 vs200）。warm-only fail追加0。これは不安定性/条件差の観測であり修理済みや環境原因確定とはしない。**53fail suiteと63fail caseは別分母**である。

この更新では上のrawと保存集計、Gitのsource/tree・path差分・ancestorだけを新規照合した。更新開始時には親の`server.rs`/`store_test_support.rs`のdirty計測を観測したが、b079 committed treeと別で、その実験値を採用しない。通常warm基点は未instrumented b079のまま。検証中には親のcommit `acaf20aeb7a21116cc49761f52e7cff8822aac9a` / tree `1ab9f1da5bdc82921df710b7228ae65b68ff0715`を観測した。b079との差は`chat_delegation_connected_tests.rs`と`subject_ticket_mr_connected_tests.rs`のList→Details追随2file（25追加/2削除）だけであり、その後続候補の効果/保証検証・review/反映は本節では未確認とする。記録確認だけのfull build/testや、新sourceの性能比較は実行していない。

---

# 歴史的記録：通常rootの有限1試行（source 2402cce1）

**通常Rustのbuildと全artifact/listは到達したが、通常rootは未完である。** build489.460秒がこの有限観測を支配し、実行開始後約30秒で全体期限へ達した。これはbuildの改善率や全体速度改善率を測った結果ではない。追加compile/test・warm再開・大容量複製・cache/target削除・daemon停止・統計resetは行わず、現在の証拠を保全して返す。

## 正規入口、固定source、時間条件

source/remote targetは`2402cce1ea0165ff550d8a2cf3441023a077b12f`、tree `6a28fbc3c0a34860eb283d775ce154da43753a32`、開始時tracked clean。先行2改善は[workdir](rust.md)と[Service](rust-service-fixture.md)のpublished codeとして含まれる。本試行後の変更は本report群だけで、製品・test・runner・依存・lock・features・生成元は変えていない。

現`deno.json`の`test` taskの展開をそのまま実行した。

```sh
env -u LD_LIBRARY_PATH deno run --allow-read --allow-write=target --allow-run --allow-env --allow-sys=uid tools/test.ts
```

通常のroot metadata→`cargo test --workspace --exclude yoi-e2e --no-run --message-format=json`→全list→shard→workspace doctest/Web unit/component/UX/toolを保持する。feature/profile/jobsを速度都合で変えず、root defaultJobs=8（論理CPU24）、Worker/Runtime/Serverは1 test-thread、他大target shardは2、それ以外は元の内部並列。top-level8は全OS processの上限ではない。

公開Bash `timeout=2` の有限probeで実2秒のterminal/timed_outと出力drainを確認し、source上の秒単位・最大600秒と整合した。通常runnerの既存SIGTERM回収試験は新規1pass（頑固子KILL、孫回収、未起動queue不開始）だった。root taskを既存`execute`で包み、**作業520秒、外側TERM→KILL余裕10秒、close/drain5秒、公開Bash540秒**に制限した。内側既存executeの1秒＋drain5秒とsummary保存を待つ余裕であり、新しい汎用runnerや製品timeout変更ではない。内側buildの既存1800秒表示は変更していないが、1800秒の公開実行を要求したのではなく、外側520秒で先に取り消した。

最初の観測driverはDenoの`/proc`拒否でrootをspawnする前に停止した。次のmonitor-only preflightもstatfs権限で停止した。`--allow-all`等で権限を増やさず、公開`ps/free/df/uptime`へ観測方法を変え、monitor-only成功後の**root本体は1回だけ**。10秒ごとの軽い子孫snapshotと空きdisk8GiB/available memory4GiBの安全guardを用いた。trace、無監視background、私的APIは使わない。

## 環境とcacheの違い

Linux x86_64、Rust1.99.1/Cargo1.99.0、Deno2.9.8、既存Cargo/schema/npm/OS cacheは掃除せず利用。関連envとrepo設定7fileのhashは[記録JSON](inventory/rust-root-once.json)に保持する。`RUSTFLAGS`/jobs/profile override等は未設定、LD_LIBRARY_PATHのみDeno実行の既存条件に合わせて外した。root buildは`compilerCache=inherit`によりHOMEと`RUSTC_WRAPPER=/nix/store/...sccache-0.19.0/bin/sccache`を継承、test/list/docは維持されたisolationでwrappers空/SCCACHE_DISABLE=1。repoのkache設定とenv sccacheの優先関係を混同しない。

先行の選択crate実行はwrappers空で、workspace feature unification/通常package profileのclosureも異なる。選択build69.974秒やroot check106.014秒と今回489.460秒を同条件の前後比較にしない。Cargo compiler-artifactメッセージ890件中fresh383/nonfresh507、test executableメッセージ134。fresh flagはcache hit率ではない。公開sccache統計は観測前requests0、後requests510/executed283/miss283/hit0/compile failure0（227 non-compilation-cacheable callsを含む）。共有counterで他実行との分離はしておらず、全時間や容量差をcache missだけへ帰属させない。統計はresetしていない。

## phase wallと到達

[raw索引・134 artifactのfeatures/profile/path/size/SHA-256・424結果](inventory/rust-root-once.json)、[全8724実名](inventory/rust-root-once-names.tsv)、[package対応表](inventory/rust-root-once-package-map.tsv)、[保守的なRust完了行抽出](inventory/rust-root-once-completions.tsv)を保持する。raw1688 fileは専用Workdir内の`target/normal-tests/2026-11-29T00-47-53.974Z-7ef00509-4f12-4b6b-90ad-196c45d798c6/`と`target/t921-root-once/root-once-1795913273909/`、別clone可用性は保証しない。JSONの`$CHECKOUT`はそのroot。binaryは読み取りでhashし、コピーしていない。

| phase | wall秒と結果 | 証明しないこと |
|---|---|---|
| metadata | 0.037180、exit0 | test到達ではない |
| 通常workspace test build | 489.459657、exit0、Cargo表示8m09s | compile/linkの個別wall、完全cold条件、速度改善率は未測定 |
| discovery | 0.877135、全134 binary list成功、8724名、419 Rust suites/shards | listだけではignored内訳・本文成功は分からない |
| execution（discovery込み、summaryの範囲） | 32.332262、取消を含むpartial | 全実行wallや最長完走shardではない |
| 外側execute / observer全体 | 530.013862 / 530.075971、未完 | phaseのCPU秒や並列個別時間を足した値ではない |

前3phaseの秒を精密合算して外側wallへ合わせない。executionはdiscoveryを含み、起動/isolation/保存/TERM/KILL待ちの包含も異なる。今回のwallの大半がbuildだったことは観測できたが、build後の支配costを全体順位として決められない。

### 静的inventoryとの対応

初回静的`rust-targets.tsv`の通常test=true134 targetと、今回の**46 package/134 executable**はpackage/target/kindで全件一致し、未対応/未観測0。example/custom-buildを含む全180定義とbinary数を混同しない。Cargo実artifactのfeature/profileと134 listを対応付け、各listの全名とshard選択の集合・件数が一致し、欠落/重複0であることを確認した。

静的8742属性は実case数ではない。E2E71を除く通常8671（package所属8670＋共有helper1）と、実登録8724の差は**+53**、全静的8742との差は-18。package別の差は以下で、他packageは数値一致した。数値一致も同じ保証・同一関数の証明ではない。

| 所属 | lexical属性→実登録 | 差の扱い |
|---|---|---|
| config-source | 56→60 | +4 |
| protocol | 111→105 | -6 |
| server-api | 195→181 | -14 |
| subjektiv-api | 11→10 | -1 |
| worker | 1711→1712 | +1 |
| worker-runtime | 925→933 | +8 |
| yoi-workspace-server | 2504→2566 | +62 |
| 共有helper（package欄`-`） | 1→packageとしては0 | 既存include先の登録へ所属する |

Cargo macro展開（Serverのregistration/matrix/recovery macro等）、cfg/通常feature到達、helperの複数target include、文字列中の属性等の抽出軸が異なるため、宣言の整数差をskipや今回追加caseと呼ばない。**この+53を各source行まで全件帰属し切ったわけではない。** package差分と実名を具体化した到達として返し、未分類のmacro/cfg対応を残す。全ignored数もlistのみでは不明で、追加起動によるignored-list収集は行わない。

## pass・失敗・取消・未起動

424 suite記録はRust419＋doctest/Web/UX/tool5。Rust419に完走suiteはなく、以下の取消を製品failureへ付け替えない。

| 状態 | suite数/範囲 | 結果 |
|---|---|---|
| 完走pass | 4 | Web unit940pass/14.644秒、component923pass・70file/14.309秒、UX26pass/4.927秒、tool27pass/8.235秒。今回sourceで新規実行 |
| 起動済み取消 | 8 | doctest1＋Server shard01–07。各code143/SIGTERM/cancelled、個別suite timeoutではない |
| 未起動queue取消 | 412 | signal=null、stdout空、cancel記録。412の試験を実行失敗や0件成功にしない |
| その他のsuite終了 | 0 | ただし下記case FAILEDの実観測を隠さない |

Serverの途中stdoutで選択名に一致する即時完了行を保守的に抽出すると、**52 ok / 3既存ignored / 1 FAILED**。子processのstdout混在、`test ...`と終端`ok`の間の出力割込み、取消された未完了caseがあるため、これをRust全体の最終pass/fail集計にしない。3 ignoredはexact subprocess用の既存actorで、新skipではない。

FAILEDはshard06の`server::tests::assignment_tracking_tests::public_assignment_pages_and_diagnostics_require_scoped_read_and_reject_foreign_cursors`。raw `010-...shard-06-of-160.stdout`にFAILED行がある。scope/cursor/diagnostic公開経路の試験（`crates/workspace-server/src/server_assignment_tracking_tests.rs:1608`）だが、libtestのpanic詳細はsuite終了前の取消で出力されていない。**未分類**であり、今回の回帰/既存baseline failure/環境由来のいずれも実証していない。実行しなかったbaselineや選択test成功を免責にせず、修理・再実行には拡張しない。

doctestは起動し、workdir等のcompile出力が出たが、rustdoc case結果には未到達のまま取消。doc0完了ともworkspace doctest成功とも呼ばない。最長の観測active Rust shardはServer01の30.548秒（Server02/03も約30.5秒）で、完走時の長さではない。Serverの子実行・DB等を含むが準備/実操作/待機は未分離。内部guest/trybuild所有の後続targetは未起動で、このrootからそのcost順位は分からない。

## deadline、安全guard、回収と残存

outer stderrの先頭は`timeout after 520000ms; terminating process group`、次が`cancelled by disk-free-below-8GiB`。520.115秒sampleでは空き8443875328 bytes（8GiB未満）、root leaderだけがまだ見え、最終530.073秒ではmonitor用psだけだった。従って保存された事実は**期限発火が先、続いてdisk guard**。どちらか一方だけと単純化せず、outer resultはtimedOut=true/cancelled=true/code130、内側はSIGTERM取消を保持する。guardが先に実行を短縮したとは主張しない。

開始空き39826763776 bytes→終了8424693760 bytes、約31.40GB減少。minimum available memoryは監視JSONに保持し、4GiB memory guardは発火しなかった。loadは開始約0.6/1.5/2.6→終了14.94/11.21/7.14で、外部負荷と自runの寄与は未分離。10秒snapshotで観測した645 PID、同時owned最大105（monitor helperも含む）。PID/ppid/pgid/sidと秒精度lstartでowned子孫と既観測のreparentを追い、最終reparented observed0。root childのclose/pipe drain、内側結果/summaryが保存され、公開Bashは540秒より前にterminal/transport completeになった。

この観測は連続traceではなく、短命な子、意図的setsid、snapshot間にreparentした未観測processの不存在までは保証しない。後続public psでもRust/Cargo/testと同定できる残存は見えなかった一方、09:47:53開始のsccache daemon PID4097327が残った。root開始と同時刻・wrapperと整合するが、**sampleだけでdaemon起動責任や全Server停止を証明したとはしない**。cache daemonや無関係processを停止・global killする操作はしていない。

## 次に必要な条件と保全/整理候補

- 現在の約8.42GB availableのまま新しいheavy runを開始しない。少なくとも8GiB安全guardを上回り、今回測定した約31.40GBの追加消費と内部build/DB/temp/cacheの増分をさらに収容する余裕を、所有者が容量計画として確認する。**31.40GBは次回の必要量の上限でも確定下限でもない**。cache/profile/sourceが変われば再build需要も変わる。
- 次の正規枠はbuild489秒だけでなく全discovery＋本文/doc/内部build＋取消/保存を収める必要がある。全本文の所要時間は未測定なので具体的な完走秒数を保証できない。T898のsource納品やclosedを稼働長時間経路の配置証明にせず、現公開Tool/権限/実効期限を別確認する。既存source/cacheでrunだけを続けても、別の部分実行であり本rootの完走や一律成功へはならない。自動再開しない。
- **保持必須**: source/tree、config/lock/driver hash、metadata/build JSON・stderr、inventory/全list、summary/全suite結果とstdout/stderr（特にFAILED行）、outer start/monitor/result、公開Tool terminal記録、binary hash/feature/profile、sccache統計とその共有counter限界。raw通常runは約8.8MiB、正規化記録は約2MiBで、大量binaryより小さい。
- **所有者が後で検討できる再生成可能資産**: target/debug（観測38GiB、うち今回134 executable合計8256950456 bytes）、先行immutable比較binary等target/t921-repeat約719MiB、guest/trybuild/incremental/dependency cache。root failed binaryを含む当時のbytesを捨てれば、再buildが同一hash/同じ性能になる保証は失う。整理は保持必須証拠の退避と所有範囲/利用者を確認して別判断する。共有sccacheは観測62GiBだが開始時disk使用量の比較はなく、今回だけの増分や削除対象としない。ここでは削除・daemon停止を許可/実施していない。

今回でRUST-X1のartifact/list部分は通常46 packageの実名まで具体化したが、ignored総数・全実行/保証対応・doc全体・最終wall/critical path・失敗分類は残る。固定54未完/24未知を勝手に完了へ変えない。局所streaming約0.20秒、Service通常target約0.095秒/CPU約7.95秒削減と、Service crate全体正味短縮ゼロは以前の証拠として維持し、本rootの全体改善率は**未測定**とする。
