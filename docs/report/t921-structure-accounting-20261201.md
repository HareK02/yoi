# T-921 通常suiteの時間会計とtransaction fixtureの有限改善（2026-12-01）

## 結論と範囲

今回の採用候補は、transactionだけを検証する4箇所で既存の検証済みschema templateを独立した実SQLiteへコピーする変更である。同一processの4case集合は非診断ABABで平均1.318→0.698秒になった。これは約0.619秒の局所改善であり、全体の短縮量ではない。並列枠は採用済みの12、Serverの束は16名、内部thread数は不変。

**全時間の原因説明は未達である。** 通常入口から結果までの会計、case被覆、包含・重なり・残差は具体化したが、未説明区間を説明済みとはしない。失敗の全面修復、T-921の完了、次の実験の実行許可をこの記録から推定しない。

比較基点は `b38709344b771f9f7572711a13defed8b0a7ec63`、tree `30faa3b2e74e0ac7a3bbf331f4ce0198cabf1f5c`。候補のRust差分は次の3file・4callとpasskey testの責務コメントだけで、診断コードは含まない。

- `content_history_tests.rs`: Ticket snapshot/history復元と別business eventの保持。
- `passkey_addition_code_store_tests.rs`: session再認可、hashのみ保存、期限、失効後の拒否。
- `workspace_members_store_tests.rs`: active user/owner・pagingの拒否と、並列add一勝・失敗receiptのgrant rollback。

migration・fresh schema・persisted reopen・native catalogの所有testは変更しない。schema templateの既存所有testがschema一致、データ/DDL隔離、foreign key、別接続のcommit可視性、drift拒否とpersisted reopenを検証する。成功結果や可変DB、認証/署名keyは共有しない。各caseのassert・同期・取消/回収を削減せず、timeoutは延長しない。

## 実行条件と再利用

Linux x86_64、rustc 1.99.1 (`58cf8f9c35b3`)、LLVM 23.1.3、Deno 2.9.8、Node 24.22.2。明示featuresなし、Cargoの通常test profile（opt-level 1）、既存target/cacheを保持。外側buildは通常sccache/KACHE設定を継承し、実testは通常runnerの子専用HOME/YOI/Git/temp隔離とwrapper無効化を利用した。`CARGO_TARGET_DIR`・`RUSTFLAGS`・`CARGO_BUILD_JOBS`は追加設定していない。

現行標準入口は `deno task test`。有効jobs=12で、Cargoが列挙した134 Rust binaryの全8,419名（ignoredを含む）を404 suite/shardへ分割し、doctest、Web unit/component、Web-UX unit、tool unitを合わせ409 suiteを実行する。明示E2E/browser/live ignoredは今回未実行であり、標準成功の代用品にはしない。各case上限180秒、build/check上限1200秒、root上限1800秒、全scope期限13:17:58Z。新rootは診断1＋非診断A/Bの2＝3回で終了した。

旧throughput比較の4rootは保存結果を再利用し、再実行していない。今回の診断時計を旧rootや非診断rootへ移植しない。標準対象・features/profile・全選択名は今回のinventory/artifact列挙で照合した。

## 診断rootの壁時計会計

source基点＋一時timer patchを実行した。時計はguard入口/出口のmonotonic elapsedとrunnerのphase/command境界である。Rust `Instant`とDenoの`hrtime`は数値epochが異なるため、そのまま引算していない。保存byte受信時刻による定rate/定offsetモデルの可能幅は5.750msだが、時計API同一性や厳密な変換を証明するものではない。

| runner内の排他phase | 秒 |
|---|---:|
| prepare | 0.003709 |
| metadata | 0.044623 |
| root warm build包絡 | 0.343868 |
| discovery / inventory / task構築 | 0.711053 |
| execution phase | 781.188096 |
| drain marker→summary marker | 0.000139 |
| summary書込み前まで | 782.291534 |
| 外側command caller→result | 782.354967 |

末尾0.063432秒差は起動/終了等を含み、純summary保存費へ帰属しない。summary markerは保存前であり、実保存の内訳は未測定。既存`executionSeconds`はdiscovery前から計時するため、execution phaseと同義にせず二重加算しない。

409 commandの時間和は9,300.912 command秒、unionは781.172635 wall秒。callbackのunionは781.187885秒。execution内でexecuteが1本もactiveでない時間は0.015461秒。dispatch/隔離wrapの包含和3.126394秒、result→callback returnの包含和0.414526秒、leader exit→pipe closeの包含和0.006748秒、pipe close→log close markerの包含和0.251318秒。12枠の間で重なるので、これらの和をwallへ加算したり削減可能wallとしたりしない。

12 commandが同時activeだった時間は768.251秒（executionの98.34%）。固定観測仕事のload下限9,300.912/12=775.076秒に対し、完全再配分の余地は約6.112秒である。このrunだけから16→8やcost分配で数分短縮するとは言えない。template準備等のprocess反復も増えるため、束の細分化・履歴cost cache・並列許可の拡張は採用していない。将来のsourceや失敗到達仕事に対する束の妥当性まで証明したわけではない。

## caseとhelperの被覆・残差

診断rootは361 suite pass / 48 nonzero、親Rust名は8,310P / 54F / 55I、未解決status・未到達名は0。親選択case spanは8,309件、実行された55名のspanが欠落した。内訳はServerのmacro生成51名とconfig-sourceの生成4名で、全55名のpass出力は存在する。lexical timer挿入数を列挙/到達数と同一視しない。別PIDの6可視child spanを親選択へ重複加算していない。

| helper包絡 | 件数 | 包含和・秒 | 全PID union・秒 |
|---|---:|---:|---:|
| DB configure | 6,822 | 77.798 | 73.809 |
| DB migrate/verify | 2,466 | 445.773 | 317.478 |
| DB fixture | 5,368 | 962.136 | 459.305 |
| SQL/connection closure | 957,981 | 2,543.994 | 680.727 |
| API fixture | 2,173 | 3,075.945 | 609.580 |
| Git init | 421 | 6.125 | 6.125 |
| teardown wait | 90 | 14.174 | 13.652 |
| cleanup wait | 68 | 97.056 | 88.792 |
| Job wait | 11 | 11.988 | 11.988 |
| check wait | 5 | 3.616 | 3.616 |

SQL包絡はlock・native fence・closure・commit等を含み、純SQL CPU時間ではない。API/DBの包含・cross-thread重なりを足して削減量にしない。helper全phaseのunionは706.395512秒だが、別caseとの重なりもあり原因説明率ではない。

親case包含和9,292.936150秒から同PID/entry-thread-nameのhelper unionを引く保守的な残差は**6,748.698142 case秒**。thread名は一意なtask IDでなく、asyncの跨り/交差もある。suite内の全helperとの単なる時間重複を使ってもcase unionの未被覆は4,566.912142 suite秒残る。並列和であり、root wallへ追加する時間ではない。case終了後のtimer保存/flushや欠落macro case等も未分離。

主要な未説明区間の例はMR conflict caseの連続65.940秒、canonical provenance caseの54.825秒、256MiB retention caseの44.930秒。これらをGit・migration・CPU・待機へ推測配賦しない。Web unitの最初のtest受信前150.494秒、doctestの最初のtest受信前143.226秒には生成/internal compile等を含むが、受信時刻を内部phase境界としない。全件のcase/unknown interval表に帰属と限界を残した。

## 候補の比較と不採用案

### transaction-only fixture

非診断の保存A/B binary、同じ4 exact名、libtest1、同じ通常隔離でABABを実行した。4 invocationとも4P/0F/0Iで、timeout/取消なし。

| 順 | A秒 | B秒 | A−B秒 |
|---|---:|---:|---:|
| 1 | 1.418364 | 0.701617 | 0.716747 |
| 2 | 1.216895 | 0.695066 | 0.521829 |
| 平均 | 1.317629 | 0.698342 | 0.619288 |

4caseを同processへ集めた局所比較であり、通常の4別shardのcase秒ではない。coldなtemplate初期化も集合内に含む。標準root中では元のmigration包絡は0.187/0.201/0.212/0.703秒だったが、異なる同居/負荷条件の値を改善量へ合算しない。

### TLS material・doctest cache・native fence

TLS2代表を各1回診断し、4peer/caseのRSA2048 OpenSSL生成は包含和0.089/0.180秒、read+parseは0.00258/0.00260秒、peer全体0.092/0.183秒。caseは7.452/8.601秒・2P。現代表では非支配で、共有による大きい短縮の根拠はない。他のABA/matrixへ外挿せず、`Peer::new`の意味や鍵/TLS/trustの所有testは不変。

doctestのcompiler-cache継承だけを変えた非診断ABABはA18.949/B19.947/A20.054/B19.476秒、全47 footerの合計は各13P/0F/21I。方向が再現せず、この案は不採用。rootでの169秒→23秒をこの案の効果へ付け替えない。

native SQL包絡を3代表で追加診断した。Delegation/ABA/key-replaceは53.049/24.102/7.676秒・3P、native verify前後の包含和は9.949/4.967/1.558秒（入口12,014/6,200/1,936回）。operation包含和58.039/16.161/5.129秒は同thread-name内のネストで重複しており、各unionは33.885/9.849/3.021秒だった。operation同士のcross-thread-name重複は今回観測されず、fixture/startupとnative処理のcross-thread重複とは区別する。fixtureを含む全helper unionは43.990/15.529/5.115秒、case内でhelperが1つもactiveでない時間は8.997/8.535/2.537秒（計20.068秒）残る。これは時間被覆であって原因説明率ではなく、wallへ包含和を加算しない。native fenceの動的検査をcache/省略する最適化は行っていない。最初の同3試行は3Pだがlibtest captureでspan出力が隠れ、phase数値の証拠にせず、保存binaryに`--show-output`を付けた訂正3試行だけを解析した。一時4sourceはhash一致で復元し、診断後に正規Cargoで通常artifactを再構築した。

## 標準全体A/Bと回帰確認

| 対象 | A | B |
|---|---:|---:|
| `deno task test` caller→result秒 | 782.800051 | 743.901347 |
| warm build秒 | 0.451277 | 0.356231 |
| 全409 suite | 361P / 48 nonzero | 361P / 48 nonzero |
| 全8,419親Rust名 | 8,310P / 54F / 55I | 8,310P / 54F / 55I |
| doctest | 13P / 0F / 21I | 同左 |
| Web unit / component / Web-UX / tools | 940P / 923P / 26P / 27P | 同左 |

全404 Rust task/全名の所属・順序・statusとfeatures/profile variantが一致し、欠落/重複/未到達なし。非診断なので個別case秒や精密unionは未計測。4変更名は両root全P、包含4suiteの和はBが0.745 command秒遅い。root差38.899秒（4.97%）をfixture4callの因果効果とはしない。doctest、compile-fail、Web等の未変更群にも大きな差があり、cache内容/準備仕事・背景負荷が同一とは言えない。

同じ54失敗名のうち、限定normalization後のfull failure blockは49一致・5未確認。1名はpanic位置/headlineも異なる。失敗が新規に増えなかったことと、全失敗原因が同じ/今回回帰が完全にないことは別。失敗修理の監査・統括は今回重複実行していない。

A/Bとも認識可能な外部compiler/共有target競合のsampleは0、最小free disk167.468/166.321GiB、MemAvailable41.272/46.032GiB、容量停止・timeout・取消・最終survivorなし。ただし10秒間隔の限られたprocess名検出であり、背景処理ゼロや同負荷の証拠ではない。CPU busy excluding iowait32.118/30.833%、I/O PSI some60.299/53.917秒はhost全体の値で、差を改善原因へ配賦しない。

変更の負例/所有testを含む10 exact testは候補で10P/1.843秒、診断復元後の通常再build binaryでも10P/2.810秒。`cargo check`25.658秒、`cargo fmt --all -- --check`6.226秒、状態契約命名検査0.969秒、`git diff --check HEAD`はpass。UI描画/LLM Prompt/schema/migration変更はなく、画像確認・明示E2Eは未実行。

準備buildは初診断失敗360.564秒、訂正20.113秒、TLS診断140.792秒、非診断baseline355.770秒、候補117.615秒、native診断308.610秒、復元通常304.106秒を**別費用**として保存した。前後のcache/変更範囲が違うのでbuild高速化率にしない。最終artifactは再buildでhashが変わったが、Rust source・dependencies/features/profileはroot Bと同じで、通常root Bをcode-equivalent証拠として再利用し、診断marker不在と10 owner testを新規確認した。標準rootを記録目的で反復していない。

## 一次資料と再現可能性の限界

一次資料は実行Workdirの無視対象 `target/t921-structure-20261201/` に保全した。Git/別cloneからの可読性は保証されない。生の製品会話や秘密情報は本reportへ転記していない。

- `preflight.json`, `run.ts`, `*-closure.json`, 各`build-/root-/selected-/check-*/final.json`とcommand/result/stdout/stderr/monitor: 条件・source/dirty patch・実結果。
- `raw-path.json`: 診断rootの実パス。非診断rootの実パスは `root-1796122883741/root.stdout` と `root-1796124133526/root.stdout` のLogs行。
- `accounting/REPORT.md`, `verification.json`: 545command・全stream byte範囲・inventory/footers・4,616整合検査、phase/case/helper/unknown CSV。
- `accounting/normal-comparison/REPORT.md`, `verification.json`: 全A/B inventory・status/54失敗block・features/profile・負荷・7,615整合検査、全409suite/全8,419名TSV。
- `accounting/native-analysis/REPORT.md`, `verification.json`: 100,753spanの全marker読取・55整合検査、native operationのネスト/union/被覆・残差とraw hash。
- `native-diagnostic.patch`, `native-instrumentation.json`, `native-restoration.json`, `native-summary.json`: 一時境界と復元。
- `candidate-final.patch`, `restoration.json`: 診断撤去と候補差分のidentity。

抽出scriptの整合検査はproduct test件数に加えない。上記の未説明区間、55名のspan欠落、非Rust/internal build・同期/HTTP/protocol/保存/回収の内部内訳、因果帰属は残件である。有限fixture改善の採用と、元要求の「全時間を説明しsuite全体を改善する」達成は別に判断する。
