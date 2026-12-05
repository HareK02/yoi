# Workdir API処理中のServer stack overflow

## 結論

2026-12-06にgdbで捕捉したServerの停止は、Workdir APIのasync blockがスレッドのスタック下端のguard pageへ書き込んだことによるstack overflowである。停止命令、fault address、guard markerを直接照合した。HTTP dispatch、監査、診断の呼出し経路で大きなstack frameが累積しており、今回の172 frameに循環的な再帰呼出しは確認していない。

恒久修正の候補は、大きなFutureを監査・診断・HTTP dispatchの境界で間接化し、生成されるframeを小さくすることである。Future型ごとの実サイズと修正効果は未測定であり、stack増量だけで解決したとは扱わない。

## 対象と試みた操作

- 調査時のソースHEADは `8c84c3d5d834be6b71cd084e9c1a96a8a5cf2a93`。既存の `flake.lock` の変更は保持した。これは調査時のソース識別であり、artifactの正確なbuild元commitを独立に証明したものではない。
- 対象はdev artifact `target/debug/yoi-server`。SHA-256は `444fa4b663a549e9a1f9a636b4c9b97255f83de0e56acf6237a9b7782a7dd5b8`。
- 先行する同じartifactのクラッシュは、2026-12-06 02:42:55 JSTと03:00:13 JSTの2件。いずれも `tokio-rt-worker` のstack overflowとSIGABRTを確認したが、core dumpは保存されていなかった。
- 利用者の依頼に従い、tmux `2:1.0`（window名 `server-gdb`）でgdb 17.2の下にServerを起動した。対象ServerはPID 110783、gdbはPID 110768。待受は `127.0.0.1:8787`、既存の開発用DBを使った。`RUST_MIN_STACK` はServer環境で未設定だった。
- SIGSEGV/SIGABRTで停止・trace保存する設定とし、引数値・localsを採取せず、外部debug情報の自動取得も無効にした。捕捉後の解析ではinferior内の関数実行、再開、detach、signal配送、再起動を行っていない。

既存DBを使う起動自体は読取り専用の隔離試験ではなく、通常のServer起動・要求処理に伴う副作用があり得る。捕捉後の追加調査は停止中のレジスタ、命令、frame、`/proc` の読取りに限定し、DBや権限の直接編集は行っていない。

## 直接確認した事実

### stack probeがguard pageに到達した

停止threadは22、TIDは110806。停止位置は [scoped_execute_current_worker_workdir_operation](../../crates/workspace-server/src/server.rs) の24387行に対応するasync blockの入口で、[diagnostic::scope](../../crates/workdir/src/diagnostic.rs) からpollされていた。

- signalはSIGSEGV（11）、`si_code` は1。
- fault addressと停止時RSPはともに `0x7230f2ff8e38`。
- 関数入口はRSPを4 KiBずつ減らして書き込むstack probeだった。総予約量は `0x28308`、164,616 bytes（約160.8 KiB）。停止命令は `movq $0x0,(%rsp)` であり、処理本体へ進む前の予約途中でfaultした。
- Linux 7.3.5の `/proc/110783/pagemap` を読むと、faultを含む `0x7230f2ff8000` のページはguard marker（bit 58）が立っていた。
- 隣接guard間の区間は `[0x7230f2ff9000, 0x7230f31f9000)`、2,097,152 bytes（2 MiB）。512ページ内に別のguard markerはなかった。faultは下端の456 bytes下に位置した。

`/proc/maps` ではguardを含めて連続した `rw-p` のVMAに見えていたため、VMA境界だけではguardの位置を判定できなかった。guard markerと実際のfaultを照合してstack下端への到達を確認した。

### 大きなframeが複数の層に累積していた

停止threadの172 frameを保存した。最上位から最下位までのRSPの差は2,091,336 bytes。主な隣接frame間のRSP差は以下の通りだった。

| 捕捉時の位置 | RSP差（bytes） |
| --- | ---: |
| Workdir処理のasync block入口 | 98,312 |
| `diagnostic::scope` のawait | 65,616 |
| `scoped_execute_current_worker_workdir_operation` のawait | 84,448 |
| `audit::capture` のawait | 249,936 |
| Server API実装から監査付き処理をawaitする箇所 | 260,544 |
| `server-api` の生成handler | 220,000 |
| その外側のAxum handler | 223,440 |

これらはunwindで得た隣接frame間の差であり、Futureオブジェクト自体のサイズや、各frameが実際に触れた全メモリ量とは同一ではない。特に最上位frameはprologueの途中であり、98,312 bytesは関数の総予約量ではない。

ソースでは、[audit::capture](../../crates/workdir/src/audit.rs) と `diagnostic::scope` がgeneric Futureを値で受け取り、task-local scopeをawaitしている。Serverはこの両方でWorkdir処理を包み、さらにHTTP handlerとDB実行lifetimeの層を通している。大きいFutureを包含・移動するための領域が各層へ波及する構造と、大きなframeの観測は整合する。ただし、既存のframe引数metadataからFuture型ごとのサイズは取得できず、どの内部awaitが型サイズをどれだけ支配するかは未確定である。

## 影響と未確定事項

このfaultは個別操作の通常エラー応答になる前に発生している。デバッガなしではServerプロセス全体が終了し得るため、同じServerを使う別のWorkerや要求にも影響する。

- 今回の停止はWorkdir API経路であると直接確認できた。一方、先行2件にはtraceがなく、3件が同一の個別操作・同一の分岐で発生したとは証明していない。
- 停止位置は操作分岐を実行する前のprologueであり、この停止位置だけから `authorize_scope`、`command_start` などの具体的な操作種別は決められない。
- 診断scope追加部分のblameは `51bd4b9a3` を示すが、その追加だけが回帰原因だったとは確定していない。監査や外側のdispatchにも大きなframeがあり、比較artifactによる回帰点の検証は未実施。
- release artifactでの発生有無、最適化による差、stack増量時の余裕は未確認。

## 対処方針

修正では大きなFutureを保持する境界を特定し、`Pin<Box<...>>` などで内側のFutureを間接化する候補を隔離環境で測定する。外側だけをbox化しても内側のpoll frameが小さくなる保証はなく、box構築時の一時領域も含めて確認する必要がある。

監査receipt、診断用task-local、取消時のdrop、既存のlifetimeを維持したまま修正する。別taskへspawnしてscopeを失わせる変更を、単なるstack対策として導入しない。通常stackでの実際の署名済みWorkdir要求を回帰確認に使い、操作のprovider dispatchまで到達したことも確認する。

stack増量は一時的な緩和策の候補にとどめる。今回の解析では稼働設定・実装を変更せず、Serverはgdbのtraced stopのまま保持した。調査用traceが確保できていても、再開・終了は別の操作判断である。

## 証拠と検証範囲

ローカルの無視対象資料は `target/stack-overflow-investigation/live-gdb-20261206/` に保存した。`gdb.log` は全threadのtrace、`analysis.log` はsignal・命令・frame解析、`frames.json` は172 frameの位置とRSP、`stack-boundary.json` はguard markerと境界の観測、`metadata.json` は起動時の識別情報である。これらはローカル調査資料であり、repositoryから再取得できる正本ではない。

先行する隔離probeは401、またはWorker identity確認で400となり、provider dispatchまでの再現ではなかった。通常stackと増量stackの双方で400だった結果を、stack対策の成功証拠には使わない。テストartifactの準備build（`env -u RUSTC_WRAPPER cargo test --offline -p yoi-workspace-server --lib --profile dev --no-run --message-format=json`）は270.114秒でtimeoutし、テストは実行していない。

調査段階の変更は報告文書のみで、製品コード・test・schemaの変更はなかった。以下は、その後の利用者の修正依頼に対する追記である。

## 修正と検証（追記）

Server側のWorkdir処理を `audit::capture` へ渡す境界と、処理本体を `diagnostic::scope` へ渡す境界の2箇所を `Box::pin` で間接化した。genericな監査・診断utility全体や、認可、実行task、scopeの範囲は変更していない。stack設定の増量も行っていない。

[追加したテスト](../../crates/workspace-server/src/server/tests/api_logging_tests/workdir_stack.rs) は、通常のServer lib suiteから期限付き子プロセスを起動し、catalog admissionと署名検証を通したWorkdir readを実local providerまで実行する。Tokio workerは1 MiB（通常stackに対する余裕の確認）と2 MiBの両条件を明示指定し、既知のファイルbytesをassertする。Runtime session lookupのみ既存fixtureで置換している。overflowによるabortやtimeoutは親が失敗として回収し、fixtureの一時ファイルも親が所有する。ignoredな子ケースは通常の親ケースから必ず実行する。

### sourceと条件

検証sourceは前述のHEADに修正・新規テストを加えたdirty snapshot。既存 `flake.lock` の変更は保持した。主要なファイルのSHA-256を以下に示す。

- `server.rs`: `e5f8f42982aec396f238cccaf38bd7cc7a4ba233a431be3e2596f9d2f5ca4cf7`
- `api_logging_tests.rs`: `fc572fb866c244c84bb343209d8e9ad6d8c0696b10a81652409c4278821d9bd4`
- `workdir_stack.rs`: `a2f53ecb9b6b8435bb1ce384b425df9d768ef308e28ea23ba4829a9f01c5e66b`
- `flake.lock`: `175cbb5e63b0132e7cf0e1d754d5349d16d7b2179ae04f9afc2de88a5c7ff812`

Linux、rustc 1.99.1、Cargoの通常features、unoptimized test profileで実行した。Cargoの既存target/cacheを再利用し、cache coldの比較ではない。crate全体と対象テストのlibtest並列数は4。追加テストの子Runtimeは2 workerである。証拠はローカルの `target/stack-overflow-investigation/fix-validation/` に保存した。

### 実行結果と制限

- `cargo check --offline`: 最終sourceで成功、32.389秒。初回の製品変更確認も成功していたが、その107.165秒を最終checkの時間には混ぜていない。
- `cargo test --offline -p yoi-workspace-server -- --test-threads=4`: 1,500.114秒でtimeout。buildログは5分08秒、test実行とその他の残時間は約1,192秒（build表示が秒単位のため概算）。列挙2,383件に対し、途中ログでpass 1,898、fail 151、ignored 45、完了結果なし289。正常終了の集計ではなく、残りには未到達・実行中が含まれ得る。後続bin target/doctestも成功とは扱わない。
- 同じ修正済みtest artifactを再利用して `target/debug/deps/yoi_workspace_server-1d58f7eabb456fa4 server::tests::api_logging_tests:: --test-threads=4`: 19 pass、0 fail、1 ignored、14.275秒。ignoredは追加した子ケースで、親からの実行は成功した。1 MiB・2 MiBのprovider readを含む。buildを再実行していないため、この時間はtest側の経過時間である。
- `cargo fmt --all -- --check`: 成功、6.628秒。`git diff --check HEAD` と状態契約命名検査も成功。

全体testの代表的な失敗1件を個別に再実行すると、`launch_policy::tests::assignment_delegation_keeps_finite_empty_bound_and_rechecks_revoked_parent_after_reopen` がfixture構築時の `no such table: accounts` で失敗した（0.202秒）。この151件全体の原因や修正前の同等条件での再現は未確認であり、baseline failureとも修正による回帰とも分類していない。`representative-failure.log` と `fixed-crate-tests.log` に証拠を残した。この問題をstack修正へ混ぜて直してはいない。

修正前の `HEAD:server.rs` と同じ新規テストを一時的に組み合わせた比較も実行したが、今回のtest artifactでは1 MiB・2 MiBの双方が成功した。最初の2 MiBのみのケースは451.727秒（build表示7分29秒、test表示2.34秒）、両条件のケースは330.155秒（build表示5分24秒、test表示5.25秒）。各比較後に修正済みsourceへ復帰した。これらは修正前にクラッシュを再現した証拠ではなく、追加テストだけで元のdev artifactのクラッシュ解消を証明したとも扱わない。比較はbuild cache状態も異なるため、修正の速度差の指標にはしない。

全体testのbuildでは `target/debug/yoi-server` も再生成された（SHA-256 `11bd9486ec505678db51e4c02a22e21461748ce930acadc77fdeafa785224b64`）。停止中プロセスの `/proc/110783/exe` は元の `444fa4b6…` のままであることを再確認した。新しいartifactの静的prologue scanでは対応async blockの予約量の下限は8,920 bytesだったが、元のartifactとのbuild条件の一致を証明していないため、この差を修正単独の効果や実行時の総stack量とは扱わない。結果は `fixed-product-workdir-frames.json` に保存した。

workspace全体の標準suite（`deno task test`）、修正した製品エントリーポイントの隔離起動、元のartifactと同等条件のクラッシュ再現・stack量測定は未実施である。crate全体の失敗とtimeoutが残っており、全体検証完了・MR最終候補の検証成功とはしていない。停止中のServerへの新artifact反映、再開・終了・再起動は行っていない。
