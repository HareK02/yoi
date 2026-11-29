# T921 通常rootの有限1試行（source 2402cce1）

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
