# T-921 大archive fixtureのprefix再読削減（2026-12-01）

## 成果と対象

**大archive testの入力準備だけを変更し、非診断ABABでcase全体を平均41.775→12.735秒へ短縮した。** 257件×1MiB、1件ずつdecode可能な形、同じSession/Segment/order/metadata、合計>256MiBを保つ。実archiveのchecksum/copy/sync/canonical reader、原本除去、保存receiptと同request再試行、全assertは変更していない。製品のappend/保存/retention処理にも変更はない。

比較基点はsource `053f0e8337a9891835aa05fbd71ced4ffa91e39b` / tree `1cf024f8a249d037548cdd2a84145189f9a59fae`。コード差分は `crates/worker-runtime/src/retention.rs` の `archive_removal_preserves_history_larger_than_256_mib_and_replays_receipt` のseed部分だけである。このreportは当時の有限比較記録であり、T-921全体や全時間説明の完了を主張しない。

## 変更理由と保持する故障検出

元のfixtureは `WorkerSessionStore::append` で1MiB原文を257回追記する。本番appendは各回、先行ファイル全量をread/parseしてから書くため、このseedだけでtextの先行prefix再読対象は0+…+256MiB＝32.125GiBとなる。これはソース上の仕事量であり、OS実I/O byte数やCPU測定値ではない。今回の診断rootでこのcaseは44.929829秒だったが、そこへ静的仕事量を秒配賦してはいない。

候補は、同じAnnotatedSegmentStartと257件のAnnotatedUserInputを既存の `Store::create_segment(entries)` でまとめて実JSONLへ保存する。create_segmentは各entryのinput metadataを検証し、Sessionのpublication lockとidentityを通ってatomic writeする。可変結果cache、新しい保存API、直接生ログ作成は導入しない。準備Vecはブロック内で破棄し、archive本体まで保持しない。

失う反復は「257回のappendごとのprefix検証・publication」であり、archive test自身の寿命サイズstressではない。小さなappend/rewrite/reopenとcanonical metadataの故障検出はsession-store所有testへ分担する。archive本体は実原本のchecksum→copy+sync→archive検証→public canonical read→原本除去/receiptのままで、保持lock・hash・fsyncを削らない。全fileのseed前とmetadata設定以降のbyte一致を機械照合し、検証部を変更していないことを確認した。

## 条件・費用・非診断ABAB

12:12:19Z開始、2400秒上限の12:52:19Z（元13:17:58Zより早い）を固定。case180秒/build-check1200秒、追加root0。Linux x86_64、rustc1.99.1、Deno2.9.8、既存target/cacheを保持した。通常workspace no-run closureから得たworker-runtime artifactはopt-level0、features `default,fs-store,http-server,test-support,ws-server`、line-tables-only/debug assertions/overflow checks有効。前のServer opt1測定と混同しない。

外側buildは通常sccache/KACHE設定継承、testは通常runner `prepareTestIsolation/execute` の子HOME/product/Git/temp隔離・compiler wrapper無効化を用いた。libtest1、元の同期test設定、同exact名、保存したA/B binaryで逐次ABAB。追加timer/traceは入れず、全4試行は非診断である。

|試行|A秒|B秒|A−B秒|
|---|---:|---:|---:|
|1|41.836615|12.573627|29.262988|
|2|41.713465|12.895925|28.817540|
|平均|41.775040|12.734776|29.040264|

全4 invocation各1P/0F/0I、timeout/取消0。約69.52%の局所case短縮で、root短縮率ではない。A/Bのfixture以外のソース/全下流assert、runtimeの865名listing、890 Cargo artifactのfeature/profile variant multisetは一致する。どちらも同じ257descriptor/元サイズ境界/原本消去/receipt replayへ到達した。これは同じarchive仕事の保持証拠であり、fixture/archive/reader/replay各phaseの所要秒を測ったものではない。

**残るBの約12.7秒は内部phase未分離。** timerなし比較を優先したため、29.04秒を直接計ったseed純CPU時間、または残りをarchive純費用とはしない。まとめた257MiB entry Vecとserialized bufferが同時に存在する準備時memory費用がある。process peak RSSは未測定。全scope56監視sampleで最小MemAvailable35,859,607,552byte/free disk173,504,675,840byte、認識可能な外部compiler/共有target/reparented子0、最終survivor0。10秒sampleなので無競合/全離脱task回収の証明ではない。

正規準備buildはA0.525021秒/B102.158301秒、別費用。前者は既存正常artifactがwarm、後者は変更されたtest binaryのbuildであり、恒久build時間の増加102秒とは断定しない。今回の準備費を局所短縮へ混ぜず、仮に全準備102.683秒を含めると今回単発の29秒改善だけでは償却していない。

## 新規検証と再利用・未実行

- archive所有6 exact test：6P、0.105531秒。archive検証後の原本消去/retry、壊れた既存archive時の原本保持、並列retry一archive、診断archive破損拒否、delete→receipt crash window回復、Workspace違い拒否を含む。
- session-storeの `worker_session_store::tests::` 全17、`history::tests::` 全3、`input_metadata::tests::` 全8：28P、0.282141秒。実append→rewrite→reopenでid/origin/derivation維持、unannotated現形式拒否、不正metadata construction/restore拒否、malformed/unterminated/chunk境界、Session/manifestの隔離とreopenを含む。これは大archiveの256MiB境界を代替するtestではない。
- `cargo check`7.318309秒、`cargo fmt --all -- --check`6.024126秒、状態契約命名検査0.292746秒、`git diff --check HEAD` pass。
- 新規product testは比較4＋所有34＝38P、skip/ignore/timeout/取消0。build時間と個別test時間和、driver wallは `EVIDENCE.json` で分離する。ABAB driver wall109.467399秒、owner driver wall0.698708秒。並列実行の合計を全体経過時間にしない。
- 標準入口は `deno task test`、134 Rust binary/8419名/409 suite（Rust、doctest、Web unit/component、UX、tools）。Subjectの追加root0指示に従い**この候補で標準全体・worker-runtime crate全体は再実行していない**。影響のない通常rootの直近証拠は `docs/report/t921-structure-accounting-20261201.md` とMR01a23175の検証seq3/独立review seq5を再利用する。基点とcode-equivalentのroot A/Bは361P48nonzero、Rust8310P54F55Iのままでgreenではない。この候補が全体を再通過した証拠にはしない。
- 変更は単一testの準備のみで、製品・共有fixture・依存/lockfile/features・生成物・schema・migration・runner・並列数・UIは不変。新しい全体速度、全failure修復/回帰完全除外、明示E2E/ignored/UI確認は主張しない。current_history seedやService native fenceへの別案は実装していない。

## 証拠

実Workdirの無視対象 `target/t921-archive-20261201/` に保全する。別clone可読は未保証。

- `preflight.json`, `run.ts`：期限・資源・環境snapshot、通常実行/取消・TERM/KILL/drain経路。
- `baseline-/candidate-closure.json`, `*-artifacts.json`, `*-binary`, `retention.before`, `candidate.patch`：source/tree/dirty patch、artifact/profile/features/hash。
- `build-1796127155666/`, `build-1796127191784/`：正規準備command/stdout/stderr/result/monitor。
- `selected-1796127317027/`：ABAB4本のactual argv/raw/footers/results。
- `selected-1796127491643/`, `owners.json`：34 owner testの選択と結果。
- `check-*/`：check/fmt/namesのactual command/result。
- `verify.cjs`, `EVIDENCE.json`：全下流byte不変、seedのmetadata/形、listing/variants、raw結果と資源を照合。整合検査をproduct test件数へ加えない。
- `target/t921-structure-20261201/residual-map/REPORT.md` と `build-analysis/REPORT.md`：前段の既存残差/内部build分析。今回の改善で6,748.698case秒全体を説明済みとするものではない。
