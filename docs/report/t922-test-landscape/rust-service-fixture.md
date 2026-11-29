# T921有限観測: Serviceの不変compile準備

**固定guestを6ケースでcompileしていた反復費を、process内で1回へ減らした。通常並列の対象単位では小幅な短縮を確認したが、crate全体の短縮は今回の比較ではゼロである。** 標準root全体の待ち時間改善・T921完了は主張しない。

## sourceと条件

比較基点は`10a40928ebfd388cb16950d01d96b28ed007a230` / tree `0914bbb7939acde684942abd4f81ad3710da3b0e`。変更codeは`cd0d58bf70ed43508c56bbd08377f4fa8db0b33b` / tree `32c9c61e77361e84adb1205984889ff852129fcd`。差分は`crates/plugin-runtime/tests/service_component.rs`のみで、製品・公開型/API・認可・依存・Cargo.lock・features・guest・WIT・生成物・runner設定は不変。後続のreportだけの変更では、このcodeの実行証拠を再利用する。

[36 top-level invocation / 108 raw fileのhash・command・条件・一次結果](inventory/rust-service-runs.json)と[最終packageの62登録](inventory/rust-service-observed.tsv)を残した。内部Cargo/compiler/補助actorを含めた全OSプロセス数ではない。rawは専用Workdirの`target/t921-repeat/<id>/`にあり、JSON内の`$CHECKOUT`はそのrootを表す。driver全文と一時phase patchもJSONに保存した。生ログをreportへ転載せず、rawのbytes/SHA-256と結果を照合できる形にした。

Linux x86_64、rustc1.99.1/LLVM23.1.3、Cargo1.99.0、Deno2.9.8、論理CPU24。通常dev/test profile（opt0、line-tables-only、debug_assertions/overflow_checks有効）、実artifactのcrate featuresは`[]`。Wasmtime38.0.4と既存Craneliftを維持。`tools/test.ts`の`prepareTestIsolation`/`execute`/取消・process group回収を使用し、HOME/config/Runtime socketを隔離。compiler wrapperは空、SCCACHE_DISABLE=1、Cargo/Rustup homeは既存、RUSTFLAGS/CARGO_BUILD_JOBS/RUST_TEST_THREADSは未設定。top-level逐次1、比較中は他の自Worker試験を重ねない。終了時load averageは2.87/3.67/4.65で、他利用者の負荷まで固定したとは言わない。

初回選択compileは69.974秒。native依存は既存warmを含み完全coldではない。guest std/lldは存在し、内部Cargoは`--locked --offline --release --target wasm32-unknown-unknown`の既存条件。初回とwarmの差を今回の最適化効果に数えない。

## 反復の実費と採用した境界

baselineの9ケースを逐次実行すると約10秒だった。一時的な軽いInstant計測では、guest Cargo0.138秒、encode/write0.021秒、既存component OnceLockの後のpackage約0.060–0.064秒、同じ`compile_service`が**6回、各1.491–1.577秒**だった。Engine作成は約0.00005–0.00019秒。包含区間・起動順のあるdiagnosticであり、足し算で全体時間を再構成せず、instrumented値を通常時間として扱わない。phase patchは採用codeから除去した。Server側には既にOnceLock/PreparedFixtureがあり、未測定のDB費用を主コストと断定していない。

`OnceLock<(Executor, CompiledService)>`が共有するのは**この固定MANIFEST/guest、default Limitsの不変準備だけ**。各呼出しの本番`service_call → run_service`はそのままで、child cancellation、Effects、Store、resource table、fuel/limits、Linker/instance、context、Host/Owner/receipt/send状態を作り直す。EngineとComponentのaffinityも同じpairに閉じる。epochは共有Engineで増えるが、本番Storeのepoch callbackはyield/updateであり、別呼出しの取消tokenを共有しない。

MANIFEST改変の拒否試験、start-section改変component、artifact delivery/cacheのmetadata不一致検査は各入力でpackage/compile/verifyを続け、固定fixtureへ置換していない。guestからOwnerHostまで本番adapterを通り、storage/networkのOwnerだけを決定的代替にする既存境界を保つ。実SQLite/署名/current policyの保証を本試験の成功へ移していない。

取消の既存HttpWait/DataWait両分岐でCancelledかつIndeterminateを保持し、その直後に**別Owner/Host/tokenで同じcompiled pairを使い**Ack/ResponseObserved、write/send各1を確認するassertを追加した。既存assert削除、skip、成功結果cache、timeout延長はない。

## 同条件の交互3対

成功buildの実binaryをcopyしてhash固定し、旧/新を同driver・同じ9登録で交互実行した。baseline SHA-256は`3fd152cdc157c4de00e5e6bbe29b5f405e211685e0a666aab5b75beef36396a8`、candidateは`9778bb04a5b498d030a11dace04443445411af9b9683faf5959494996c7515de`。各起動で新しいprocess内OnceLockが初期化される。copy/hash/isolation準備はexecute時間の外、両側同じdriver処理。内部guest artifactは両側warmで、component hashは`606a260c1a78e0a7d97a55887835aa78ed9b750b7c20c17bdc161c686f7d8afa`。

| 同じ9ケース、各回9pass/0fail/0ignored | before 3回、execute秒 | after 3回、execute秒 | 判断 |
|---|---|---|---|
| 逐次診断（`--test-threads 1`） | 10.110 / 10.017 / 9.906 | 2.269 / 2.297 / 2.283 | 反復compileを除去、中央値約77%減。通常並列の速度比ではない |
| 通常並列（threads未指定） | 1.777 / 1.796 / 1.784 | 1.689 / 1.678 / 1.722 | 中央値約0.095秒、約5.3%減。対象単位の局所効果 |

通常並列の外側`time`はbefore real2.043/2.072/2.045秒、user10.247/10.259/10.227、sys0.290/0.314/0.291。after real1.956/1.939/1.995秒、user2.299/2.280/2.333、sys0.255/0.249/0.248。user CPU削減は約7.95秒/process、約78%で、並列CPU秒をwallへ加算しない。`tools/test.ts::shardRustCommand`では本targetの9名は72以下なので分割せず内部並列を維持し、この変更は通常runnerからそのまま使われる。全rootの他suiteとの競合時効果は未測定。

## crate全体、build差引き、故障検出

通常`cargo test -p yoi-plugin-runtime`は4 binary（lib/executor/service_component/ticket_component）とdoctestを実行。**61pass / 0fail / 1既存ignored、doctestは起動して0登録**。ignoredの`delivery::tests::process_cache_actor`は通常cache試験から起動する補助actorで、新たなskipではない。

| 新規実行 | 結果とwall秒 | build/test phase・限界 |
|---|---|---|
| candidate初回crate全体 | exit0、40.957 | Cargo build表示9.23、lib1.71/executor14.98/service1.70/ticket13.04秒。別guestの初回準備を含み比較対にしない |
| warm baseline crate全体 | exit0、17.570 | build表示6.71、lib1.70/executor5.30/service1.76/ticket1.80秒 |
| warm candidate crate全体 | exit0、17.812 | build表示6.97、lib1.63/executor5.39/service1.71/ticket1.83秒 |
| crate check | exit0、44.377 | `cargo check -p yoi-plugin-runtime`、testsではない |
| workspace root check | exit0、106.014 | root `cargo check`、通常compile closure。180秒上限内で完了。Server等のwarningを成功から隠さず、testsの全到達とは別 |

warm比較では両側sourceを切替えservice targetを再compileし、他guest/依存はwarm。baseline側はHEAD cd0のdirty snapshot（hash `b2a0971af6753a6f6724d9ebf68b9d9cf5cef98a64f8a3fc201617c60b887fd0`）で、実行直前に`git diff 10a40928 --exit-code`が成功し全tracked codeがbaselineと一致した。clean cd0の成功へ読み替えない。build表示は丸め、test秒もlibtest表示であり、executeから精密差引きして新しいphaseを作らない。

**crate全体は0.242秒悪化、buildは表示上0.26秒増で、build込みの正味短縮は確認できなかった。** これは単発比較でbuild増加の安定した回帰とも未確定。採用効果は同targetの反復費/CPUと通常並列の約0.095秒だけ。root待ち時間の大幅改善をこの約77%へ付替えない。

取消状態の誤共有に対する負例として、追加回復試験のfresh Host生成だけを一時的に直前のcancelled Host再利用へ変え、他の本番経路を維持した。結果は0pass/1fail、exit101、1.724秒、Cancelled/NotDispatchedで回復assertが失敗した。通常suite成功ではなく期待故障検出。復旧再build6.790秒後、正例1pass/0fail/8filtered、1.783秒、binary hashは上記candidateと一致。後続warm crate全体でも61pass。最初のcontrol作業はpython3不在でshell127となったが、trapでsourceを復旧し、Rust実行へ未到達だったため負例成功に数えない。

`cargo fmt --all -- --check`、命名検査（634matching/未承認0/stale0）、`git diff --check HEAD`は新規成功。今回の通常コードの未分類failure/timeoutはない。負例failと初回shell未到達を区別する。

## 標準全体との対応、残件

現標準は`deno task test`の通常Rust workspace build/list/shards、workspace doctest、Web unit/component、UX unit、tool unit。今回**新規**に実行した通常対象はplugin-runtime crate全体とそのdoc0、root/crate check、format/命名・局所比較で、標準全体ではない。workspace root check成功は全Rust test artifact/list/doctest成功ではない。

Web/toolの非影響証拠は[前区間](js-observation.md)のcode660414d04、workdirは[rust.md](rust.md)のcode2c814f350を参照して再利用する。そこから変わったshared initはこのservice target内だけで、依存/lock/features/生成物/JS/他crateのinitに変更はない。再利用を新sourceでの再実行と呼ばない。

全Rust artifact/list/doctest、標準root wall、明示Server/Runtime E2E、browser/manualは未完。有限scopeを全workspace buildの反復や広域inventoryへ戻さず、長時間経路T898の稼働更新・無監視実行も行わなかった。次に全体効果を判断するには、利用可能な正規長時間経路で固定sourceの標準runnerを同じ並列数/負荷/cache条件で観測し、buildとcritical path・CPU競合を分ける必要がある。固定check54未完/24未知を本局所成果で完了へ変えない。
