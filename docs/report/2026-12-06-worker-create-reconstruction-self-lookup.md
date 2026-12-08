# Worker作成のreconstruction失敗と独立Runtimeへの自己照会

独立RuntimeのHTTP executorを同期作成待ちで塞ぎ、その作成処理からServer経由で同じRuntimeへ照会する循環を確認した。今回の約10秒の失敗と整合する有力原因だが、保存診断だけでは個別のlookup timeoutまで確定できない。

## 対象と確認済み事実

利用者の報告はHTTP 500、`startup_failed`、段階`reconstruction`、相関ID `worker-8cd21b3061e31935c167f29631cc067959e41e2ab3a6b727a679289a4ab71a57`。Runtime/Serverのtmuxログと、Serverの`worker_create_reservations.startup_failure_json`を読取り専用で照合した。

- Workspace: `0197a949-4b6b-7f2a-9d9a-1f87e3a4c5b6`、Runtime: `arcadia`、Worker: `01a24b66-9044-77e3-8c82-f5857874cb7e`。
- 作成予約は2026-12-06 12:49:02.532 UTC。Runtimeの作成失敗ログは12:49:13.011 UTC、処理時間10,325msで、相関IDが一致する。
- 12:49:12.965 UTCに同じWorkspaceの`GET /api/w/{workspace}/workers/self/workdir-attachments`がHTTP 400。「Runtime-bound Worker identity does not exist」と記録されている。このログには照会元Worker IDがなく、対象Workerとの直接相関は未取得。
- 保存primaryも`reconstruction / startup_failed`で、`context.causes`は空。resourcesは`unproven`、cleanupは`confirmed`、Server補償は`completed`、予約状態は`removed`。Serverは失敗結果を`persisted`と記録している。
- 対象WorkerのRuntime aggregateディレクトリは調査時に存在しない。これは観測したcleanup結果と整合するが、それ自体を起動失敗の原因とは扱わない。

## ソースで確認した循環（修正前）

調査sourceは`0aea8107f93230d71915249463ff53005910af1a`。これはsourceの識別であり、稼働binaryとの一致を証明したものではない。

1. [独立Runtime main](../../crates/worker-runtime/src/main.rs)の`run`は`new_current_thread()`のTokio runtimeでHTTP serverを実行する。
2. 実際のrouterは[HTTP server](../../crates/worker-runtime/src/http_server.rs)からgenerated管理APIへ接続する。[管理API](../../crates/worker-runtime/src/http_server/runtime_management_api.rs)の`create_worker`はasync関数内で同期の`Runtime::create_worker_scoped`を直接呼び、blocking処理へ分離していない。旧handwritten handlerだけを根拠にはしていない。
3. [Worker backend](../../crates/worker-runtime/src/worker_backend.rs)の`spawn_controller_retained`は別のadapter runtimeへfactoryを投入するが、呼出元は`wait_pending_spawn`→`run_joined_on_adapter_runtime`→`rx.recv()`で同期的に完了を待つ。この間、単一のHTTP executorは別の要求を処理できない。
4. fresh createのfactoryはlogical attachmentを即時に開く。[attachment opener](../../crates/worker-runtime/src/attached_workdir.rs)の`resolve_source`がServerのattachment inventoryを取得する。
5. [Server](../../crates/workspace-server/src/server.rs)のinventoryは`current_worker_identity`→`authenticate_worker_mutation_source`→`api.runtime.worker`で同じRuntimeへ照会する。そのHTTP GETは作成完了を待つexecutorへ戻るため処理されない。

これはmutexの相互待ちではなく、HTTP executorの待ち合わせ循環である。[Runtime](../../crates/worker-runtime/src/runtime.rs)はspawn前に`Creating`のWorker recordを登録している。`worker_detail`もoperation lockの`try_lock`失敗時にrecordを返せるため、「まだWorkerが登録されていない」とは説明できない。

[Remote Runtime lookup](../../crates/workspace-server/src/hosts.rs)の既定timeoutは10秒。lookupがtimeoutするとServerがinventoryを失敗させ、factoryが戻り、ようやく作成側のexecutorが解放される構成になっている。実測10.325秒とは整合する。ただし今回の下位lookup errorは保存されておらず、timeoutの個別実測や隔離再現は未実施。

## エラー表示が直接原因を示さない理由

Serverの`authenticate_worker_mutation_source`は、Runtime lookupのあらゆる失敗を「identity does not exist」へ変換する。そのため、この文言から実際のWorker不存在とtimeout・通信・応答検証失敗を区別できない。

inventory失敗はattachment openerでHTTP status主体のエラーとなり、routerで文字列化される。[factory失敗変換](../../crates/worker-runtime/src/worker_backend/startup_failure.rs)の`From<String>`は`Reconstruction`の汎用fallbackへ変換する。この経路では今回の保存primaryと同様に、下位causeを持たない`startup_failed`になる。fresh create自体もこの段階名を使うため、`reconstruction`だけを根拠に既存Sessionの復元障害とは判断しない。

## 必要な対応と未確認範囲

同期のWorker作成待ちをHTTP executorから分離し、作成中も認証されたWorker identity照会を処理できるようにする必要がある。要求の取消と実作成処理の寿命を分け、完了・cleanupを所有する処理を失わないことも条件となる。権限検査を省略したり、Worker不存在を包括許可へ変えたりする対処ではない。

別に、lookupのtimeout等を不存在へ潰す変換と、attachment inventory失敗を文字列化して原因を落とす境界を修正対象として扱う。自由文の生ログをそのまま外部公開するのではなく、typedな理由を保持する。

調査では製品コード・DB・権限を変更していない。Worker作成の再試行、復元・停止、Server/Runtimeの再起動も行っていない。稼働binaryのsource対応、inventory要求のWorker単位相関、隔離した署名HTTPでの再現は未確認。確認対象は本報告文書の差分・リンク・命名で、製品テストは実行していない。

## 同期create分離の修正と隔離検証（第1段階）

利用者の修正指示を受け、generated管理APIの同期createを`spawn_blocking`へ移した。task-localな認証済みWorkspace scopeは移動前に取得し、要求とRuntimeをblocking taskへ所有させる。HTTP待機側の取消は作成処理の取消やcleanup完了とは扱わず、join失敗時も作成結果不明と返す。Serverのidentity検査は実在しないWorker・未登録Runtimeへの従来の拒否を残し、その他のlookup失敗は既存のtyped Runtime causeを保持する。公開DTO・schemaの変更はない。

新しいRuntimeテストは、単一スレッドの実HTTP listenerとgenerated create/get route・署名検証・実Runtime catalogを接続し、同期backendから作成中の同一WorkerへHTTPで再入照会する。executionだけを代替しているため、Server inventory全体の結合を証明するテストとは区別する。通常作成と待機取消後の継続を確認し、scope不一致の拒否と同一要求再送による元処理の完了も検査する。Server側の別テストでは署名付きself inventoryから実registry・remote clientを通し、remote GET応答だけを代替して不存在・timeout・接続失敗・不正応答を区別する。

比較sourceは`c7acd2506b50f969b1e7aa6154e7bcf86cb3cc70`。追加テストを残してcreate関数・identity変換だけをそのcommitの実装へ戻すと、再入照会は5秒のsocket上限で失敗し、inventoryのtimeoutは期待504に対して400「identity does not exist」となることを実際に再現した。比較は各1件で、build込み112.115秒・320.407秒、テスト本体5.52秒・3.13秒。修正後の各テストは成功した。ただし、稼働イベントそのもののlookup timeoutが保存されていないという確度の限界は変わらない。

### 検証source・環境・対象

未commitのコード5ファイルをSHA-256 manifestで識別した。最終snapshotは`06f6af3889b42d2da0ffcd6b98fe799b9fc63bc8631cdc0812adf72457f943b7`、通常suite全targetを実行した直前候補は`8190f62e481950d620a5368b89133a2b8b3215e603a3e824481ba67194a61045`。差はServerで未登録Runtimeへの従来のidentity拒否を保つmatch armのみで、全targetの結果を最終snapshotでの再実行とは称さない。manifest・個別ログ・全コマンドはローカルの`target/validation/startup-self-lookup/`に保存した。無視対象の検証資料であり、製品の正本ではない。

Linux x86_64、rustc 1.99.1、cargo 1.99.0、default features、既存のwarm Cargo cacheを使用。`cargo test -p worker-runtime -p yoi-workspace-server --no-run --message-format=json`で通常targetを毎回build・列挙し、`tools/test.ts`の隔離・列挙・分割・実行関数をローカルdriverから再利用した。top-level並列6、各Rust process内は1 thread、上限180秒。隔離HOME/YOIディレクトリ・Git設定・loopback・一時DBを使い、稼働先を借りていない。

| 通常target | pass | fail | ignored | timeout |
| --- | ---: | ---: | ---: | ---: |
| worker-runtime（lib、worker-runtime、yoi-runtime） | 999 | 11 | 2 | 0 |
| yoi-workspace-server（lib、yoi-server、server_config_cli） | 2284 | 88 | 46 | 0 |

通常targetは計3430件を列挙・選択し、3283 pass / 99 fail / 48 ignored。両crateのdoctestも実行したが対象は各0件。全体wall-clockは1687.834秒、buildは347.175秒、doctestの外側wall-clockは29.176秒・2.911秒。列挙とテストの各process時間は`candidate/results.json`に記録した。両crateのprocessは並行しており、個別時間の合計をcrate別・全体wall-clockにはしない。

失敗99件だけを比較sourceで再実行した結果、Runtimeの11件とServerの87件は同じケース名で失敗が再現した。残るServerの`ticket_tag_routes_require_workspace_authority_and_reject_forged_worker_source`は、未登録Runtimeの拒否を400から404へ変えてしまった今回の回帰だったため、上記match armを修正した。baseline再実行全体は426.621秒、build305.318秒。残る98件には既存fixtureの退役したassignment API・provider権限前提・Session保存物等の失敗が含まれるが、個別根本原因をすべて確定したとは扱わない。baselineは失敗ケースのみの縮小実行で負荷も異なるため、通常suite全体の性能比較には使わない。

最終snapshotでは再入・待機取消2件、Serverの4分類・上記回帰・cross-Workspace拒否3件の計5件がpass。最終lib build334.309秒、Runtimeの実行process0.175秒、Serverの実行process6.190秒、rootの`cargo check`39.848秒、最終検証全体380.546秒。`cargo fmt --all -- --check`、`git diff --check HEAD`、状態契約命名検査も成功。全targetの証拠は変更影響を評価して再利用し、同じテストを記録のためだけには繰り返していない。

標準全体の定義はrootの`deno task test`（通常Rust全crate・doctest・Web unit/component・検証tool）で、今回は影響2 crateの通常全targetとdoctestを選んだ。他crate・Web・検証toolのテスト、opt-in E2E・systemd・実API suiteは未実行。MR最終候補の標準全体成功や、全テスト成功を主張しない。稼働データ`yoi.local/`への書込み、Workerの再作成・停止・復元、Server/Runtimeの再起動・稼働binary更新は行っていない。

Serverから返るlookup失敗のtyped causeは今回保持したが、attachment opener/routerの文字列化から汎用`startup_failed`になる別の境界は未変更である。これを下位causeの端から端までの保持が完成したとは扱わない。

## inventoryの逆向きidentity照会を削除（第2段階）

利用者の指摘を受け、attachment inventoryからRuntimeへのidentity照会を削除した。入口の[Runtime request proof検証](../../crates/workspace-server/src/worker_source/runtime_request.rs)は、すでにRuntime署名・Workspace/Worker・操作と本文・期限・JTI・Server側のWorker登録または有効な作成予約・singleton所有条件を検査している。したがって、このsnapshot取得のidentity確認にRuntimeのWorker取得APIを重ねる必要はなかった。第1段階の説明ではこの既存検証を十分に評価できていなかった。

`current_worker_workdir_attachment_list`は、middlewareから`ServerRequestContext.runtime_source`へ渡された検証済みidentityを直接使用する。認証されていないヘッダをidentityに昇格させず、検証済みsourceとhint headerの不一致拒否、Workspace scope検査、Server DB上の当該Workerのlinkに限定したinventory取得を維持した。この変更はself attachment inventoryが対象であり、他の操作が持つRuntime照会を一括削除したものではない。同期createのblocking task分離も維持している。

旧lookup分類テストを、署名付きHTTP・実middleware・実SQLiteを使う2件のテストへ置換した。応答を処理しないloopback Runtimeを設定しても、登録済みWorkerには保存linkと一致するinventoryが返り、登録前の作成予約中Workerにも正しく空のinventoryが返る。未署名、別鍵の署名、Worker欠落、登録/予約なし、偽装hint、他Workspace、同じproofの再送は拒否される。新規2件はいずれもpass。公開DTO・schema・依存・features・lockfile・稼働データは変更していない。

第2段階の検証sourceは同じcommit `c7acd2506b50f969b1e7aa6154e7bcf86cb3cc70`に対するdirty snapshot。コード5ファイルのSHA-256 manifest識別は`89e6a2549d7d0b70c5167fbbfdefb401b3a2df25ef602b412aab1e3273023657`。証拠はローカル`target/validation/inventory-no-callback/`の`source-hashes.json`・`inventory.json`・`results.json`・`counts.json`とprocess別stdout/stderrに保存した。これも無視対象の検証資料である。

Server crateの通常全target（lib 2403件、yoi-server 14件、server_config_cli 2件）を同じ`tools/test.ts`の隔離・列挙・分割処理で新規実行した。環境・toolchain・default features・6並列/各process 1 thread・180秒上限は第1段階と同じ。buildはpackage選択とfeature合成を揃えるため同じ`cargo test -p worker-runtime -p yoi-workspace-server --no-run --message-format=json`を使い、実行はServerの全通常targetを選択した。結果は**2286 pass / 87 fail / 46 ignored / timeout 0**。doctestは0件、rootの`cargo check`はpass。

この87件は、第1段階で比較sourceにおいて実際に再現したServerの87件とケース集合が一致しており、その比較証拠を再利用する。新たな失敗ケース名はない。前段に残したbaseline失敗の修正や個別原因の全確定を行ったものではなく、全テスト成功とも扱わない。

第2段階の全体wall-clockは1348.581秒、build171.311秒、doctestの外側実行2.683秒、root check28.942秒。suite/process別時間は`results.json`に記録し、並列時間を加算して全体時間とはしない。前段の1687.834秒はRuntimeのテストも含むため、全体の差をServer性能改善の証拠にはできない。cacheもwarmな再buildで、同等負荷の全suite性能比較は行っていない。

Runtimeの3コードファイルは前段の検証済みhashと一致し、依存・features等も不変のため、その通常targetと重点テストの証拠を再利用した。今回はServerの全通常target・doctest・root checkを新規実行し、format・差分・命名・文書リンクも確認した。root標準全体（他crate・Web・検証tool）とopt-in E2E等は未実行。`yoi.local/`への書込み、稼働Server/Runtimeの再起動、Workerの再作成・停止・復元は行っていない。

## 2026-12-07の再報告：828msでの汎用reconstruction失敗

利用者が提示した04:58:29.500179 UTCの相関ID `worker-a3f2f6e1b3d738af149bb51cce86eaa81cfd252688f9b1265b6b5cffaa37b080`を、`yoi.local/server/server.db`の作成予約とtmuxのRuntime/Server出力へ読取り専用で照合した。対象は同じWorkspaceの`arcadia / 01a24ede-1956-7772-9e32-01a7689b7d12`。

- Serverの予約作成は04:58:28.054968652 UTC、失敗保存・予約更新は04:58:29.419929122 UTC、状態`removed`。
- 同じWorker・相関IDのRuntime `worker_create_failed`は04:58:29.058283 UTC、`duration_ms=828`。Serverは04:58:29.461661 UTCに補償の`cleanup_completed=true`を記録し、その後に利用者提示の`worker_create_result`を記録している。
- 保存primaryは`worker_startup / failed`、detailsは`reconstruction / startup_failed`。cause・diagnostics・secondaryは空、`io_kind`もない。cleanupは`confirmed`、Backend補償は`completed`、結果は`persisted`。
- 調査時点で対象のRuntime aggregateディレクトリとWorker Workdir linkは残っていない。これはcleanupの観測であって、起動失敗原因の証拠ではない。

今回の828msという観測は、前回の約10.325秒の自己照会timeoutと同一原因だと判断する根拠にはならない。確認できた保存結果・該当時刻のtmux出力には直接の下位原因がなく、今回のfactory内のどの処理が失敗したかは未特定である。稼働binaryと第2段階のsourceの一致も確認できていないため、逆照会削除が適用済みか・その修正が無効だったかをこのログだけで判定しない。

現行sourceでは、factory内の複数の文字列エラーが`From<String> for RuntimeRestoreFailure`で`Reconstruction / StartupFailed`へ集約される。元の文字列はprivateな`legacy_diagnostic`に保持されるが、このtyped primaryのcauseにはならない。今回の保存形はその経路と整合するものの、具体的な文字列エラーを復元する証拠にはならない。次に必要なのは、失敗した処理と安全なtyped下位原因をfactory境界から診断・保存結果まで保持することであり、根拠のないWorkdir障害や通信断への決めつけ、稼働Workerの再作成ではない。

この再報告では製品コードを変更せず、稼働データへの書込み・プロセスやWorkerの操作もしていない。文書向けの差分・リンク・命名検査のみを実施し、製品テスト・隔離再現は新規実行していない。

## 原因保持の修正

追加指示により、fresh Profile factoryの暗黙の文字列変換を操作別の固定reasonへ置換した。Profile source・manifest解決・Feature binding・Prompt projection・store初期化・Plugin等のどこで失敗したかをtyped primaryに残す。Workdirは独自の分類を重複定義せず、既存の`WorkdirFailureDetails`をrouterから引き継ぎ、`session_open`等の操作・分類・観測済み理由を保持する。restore側でもWorkdir primaryを捨てない。資源の所有・cleanup・補償結果は変更しない。

Worker/Runtime APIの内部・公開・Telemetry・Storage projectorとTool表示にWorkdir domainを接続し、OpenAPIとTypeScript生成物を更新した。公開時は現在のcause visibilityを検査し、各domainのallowlistで再projectionする。元のエラー文や内部パス・credentialsは転記せず、`RuntimeRestoreFailure`のDisplayにもlegacy文字列を出さない。過去の828msイベントの下位原因がこの修正で復元できたわけではない。

実factoryのWorkdir接続失敗→Runtime create結果→Storage codec、manifest解決失敗の識別、Workdir causeの公開・Telemetry・Storage往復、metadata保存後の再読取り、現行visibility拒否と秘密・注入context除外を追加5テストで確認した。修正前の文字列変換では区別できなかった原因を検証するものであり、全factory障害の詳細原因を網羅したものではない。

### 検証記録

sourceは`c7acd2506b50f969b1e7aa6154e7bcf86cb3cc70`＋未commit差分。文書を除く変更ファイルのhash manifestは`target/validation/startup-cause/source-manifest.json`、manifest SHA-256は`56b547e03fb0389f9821633c9a00ef1e110834b0d8f29de9d46100a6601304ce`。Rust sourceの通常テスト後に生成物だけを更新し、生成元との一致を別途確認した。Linux x86_64、rustc 1.99.1、cargo 1.99.0、default features（選択packageのfeature合成）、6 process並列・各1 test thread・180秒上限。Yoi保存先はrunnerがprocessごとに隔離した。依存cacheはwarm、`RUSTC_WRAPPER=`でcompiler wrapperを無効化した。開発途中に旧protocol artifactを参照したビルド失敗があり、`cargo clean -p protocol`後の再buildで解消した。稼働binaryは変更していない。

`target/validation/startup-cause-suites.ts`で`tools/test.ts`の列挙・隔離・分割処理を使い、`cargo test -p protocol -p runtime-api -p worker -p worker-runtime --no-run --message-format=json`が選んだ通常targetをすべて実行した。package別はprotocol **110 pass / 0 fail**、runtime-api **59 pass / 0 fail**、worker **1680 pass / 68 fail**、worker-runtime **986 pass / 11 fail / 1 ignored**。合計**2835 pass / 79 fail / 1 ignored / timeout 0**。追加5件はすべてpass。各crateのdoctestはworkerの4件pass、他は0件。root `cargo check`もpass。

全体wall-clockは422.110秒、build123.183秒。doctest外側wallは順に6.165 / 25.621 / 91.135 / 1.473秒、root check93.767秒。各suiteのコマンド・時間・結果・ログは`target/validation/startup-cause/suites/results.json`と`inventory.json`に保存した。各processの時間を加算して全体時間とはしない。

失敗79件だけを、`git archive`で別ディレクトリに展開した同じHEADの変更前sourceで、同じpackage選択・toolchain・並列数・隔離規則により新規照合し、**79件すべて実再現**した。baselineの全体197.907秒、build188.386秒。記録は`target/validation/startup-cause/baseline/results.json`、比較集合は`comparison.json`。baselineは失敗ケースのみでcache条件も異なるため、全suiteの時間差や性能改善の根拠にはしない。既存失敗の個別原因を全確定・修正したものではない。

利用者から検証範囲が大きすぎるとの指摘を受け、以降の追加全体テスト・製品binary build・doc生成は行わず、差分と変更Rustファイルのformat、命名、生成物整合性、文書リンクの軽い検査だけに限定した。全workspace format検査は取消で未完了。標準の`deno task test`全体（他crate・Web・検証tool）、opt-in E2E、Server API全テストは今回未実行であり、4 crateの結果を標準全体の成功とは扱わない。未commit・未deployで、`yoi.local/`、稼働process、Workerには変更していない。

## 07:13 UTCの再報告：Workdir接続確定前のopen

利用者の指示でtmuxのRuntime（%5）とServer（%8）を読み取り、07:13:02.060439 UTCのRuntime失敗と07:13:02.109371 UTCのServer結果を同相関ID `worker-a6746aaee48e1699bd5443c154fe1f18b9018180dd2a7f323606649457813e0c`で照合した。対象は`arcadia / 01a24f59-4ac9-7722-b55d-f6efe58503cc`、Runtime処理306ms。DBをread-onlyで確認した保存primaryは`workdir / provider_unavailable`、detailsは`session_open / unavailable / provider_unavailable`。下位cause・diagnostics・I/O種別はなく、cleanup confirmed・Backend補償completed・結果persisted、作成予約removed。対象WorkerのWorkdir link行は照合時点で0件。

現行sourceには、fresh factoryが`worker_backend.rs`の`LogicalWorkdirOpening::Immediate`で接続を開く一方、Serverの`spawn_workspace_worker`側はRuntimeのspawn成功後に`finalize_reserved_worker_workdir_attachment`で接続を確定する順序不整合がある。inventoryは`worker_workdir_links`の確定済み・未切断行だけを返し、作成予約を接続として投影しない。Runtimeの`WorkspaceAttachmentOpener::resolve_source`は要求aliasが一覧にない場合、`Unavailable`を返す。この順序ではfresh Workspace attachmentの接続が必要な時点にまだなく、今回の短時間の`session_open / provider_unavailable`と一致する。以前の逆向きidentity照会timeoutとは別の問題であり、provider processの停止を示す証拠ではない。

個別のinventory HTTP応答・要求aliasは保存primaryと該当tmux出力にないため、その実測内容まで取得できたとは扱わない。稼働binaryの完全なsource同一性も未確認。対応方向は、起動中に未確定の接続を要求せず参照を保持し、Serverの接続確定後にproviderを開くことであり、認可を省略したり予約を確定済み接続と偽装することではない。この照合では製品コード変更・テスト実行・稼働データ変更・process/Worker操作を行っていない。

## 作成段階の修正：Runtime起動前にServerの接続を準備

利用者の指摘を受け、前節末尾の遅延接続案ではなく、作成要求の中で必要な段階を先に完了する修正を行った。先行する原因保持とinventory逆照会削除は`36e077c80218de414086bbcbdac36b888002c8e3`へコミット済み。その後の本修正は未commitである。

外側のHTTP要求は、引き続き作成結果を待つ同期完了型である。非同期受付APIや新しい永続状態機械は追加していない。[Server](../../crates/workspace-server/src/server.rs)の`spawn_workspace_worker_inner`は、認可とWorker ID予約の後、Runtimeへの作成POSTより前にServer-owned Worker registryと正式なWorkdir link・connection IDを用意する。registryは所属の記録であり、Runtimeが作成済み・稼働中であるという観測は偽造しない。起動に使ったconnectionは成功後に付け直さず、既存の完了済み再送でも初期入力を再実行しない。

既存Workdirに加え、新規materialize要求もBackendが先に採番したWorkdir IDへ結び付ける。実体のmaterialize・bindとfactory起動、初期Submit、Runtime側の作成commitは引き続きRuntimeが所有する。新規の物理attachmentはRuntime内で直接開かれる場合もあり、すべての起動がServerのsession/openを通ると主張しない。ServerはRuntime成功後に実観測と作成予約の完了を記録する。

[session/open](../../crates/workspace-server/src/server/provider_source_environment.rs)に残っていたlive Worker取得も削除し、入口の署名検証済みidentityを使用する。未検証ヘッダを信用せずhintとの不一致拒否を共通化し、Workspace・正式link・connection ID・現行grant/Profile/providerの検査は維持する。これにより、起動中のServer inventory・session/openが、Runtimeの作成完了後のpublicationをidentity確認の条件にしない。

失敗時は既存のRuntime不在確認を保ち、その後にServerが保持したprovider sourceをsession fence内で閉じてからcatalog/linkを削除する。closeを確認できなければ参照を残し、補償完了とは報告しない。公開DTO、保存schema、依存、features、lockfileは変更していない。

### 限定検証と限界

実Server・署名検証・SQLite・Runtime HTTP・Profile factory・materializerを接続する既存のExternal読取り/書込み拒否・混在attachment・完了済み再送テストを利用した。新規1件はRuntimeのPOST入口でWorker registryと新規Workdir linkがすでに存在すること、成功後もconnectionが同じこと、認証されたprovider open後の補償がsource・registry・linkを解放することを確認する。代替するのはモデル出力とExternal providerのsocket transportで、稼働環境は使わない。

最終の対象は同じServer lib binaryの11件に限定し、**11 pass / 0 fail / 0 ignored / timeout 0**、残る2393件はfilter外で未実行。内訳は`external_spawn_connected::`の3件、`worker_identity_lookup_tests::`の2件、Runtime拒否時rollback・strict remote HTTP・catalog補償・Worker control再送・attachmentなし作成・不正relative cwdの6件。`final-targeted.log`の実行wall-clockは16.833秒（libtest 16.81秒）。root `cargo check`は121.093秒でpass。変更Rustの`rustfmt --check`、`git diff --check HEAD`、状態契約命名検査もpass。

buildは`cargo test -p yoi-workspace-server --lib <対象filter> -- --test-threads=1`、最終の11件はその生成済み`target/debug/deps/yoi_workspace_server-1d58f7eabb456fa4`を同じfilter群で直接実行した。Linux開発環境、rustc 1.99.1、cargo 1.99.0、default features、既存Cargo cache、`RUSTC_WRAPPER=kache`、`RUSTFLAGS`未設定。Cargoのjobsは未指定、実効並列数は未測定。テストprocessは1 thread、接続fixtureのTokioは6 threads。ソースのhash一覧は`target/validation/create-startup-bindings/source-sha256.txt`、一覧SHA-256は`7a39d22d7ef77b6da372d0d6cb31519aeb4e8ff2852c37523ec5a50d4e6cdafa`。実行後の差はテストmodule説明の`Browser create`を`Worker create`へ直した1行と本報告だけで、実行コードは同一である。

途中の初回buildは誤ったexact filterにより0件であり、成功件数に含めない。追加テストは、remote Runtimeが対応しないSocketReady受付と、新規物理attachmentも必ずServer sourceを開くというfixtureの誤った前提で各1回失敗し、前提を訂正した。これらをbaselineで実再現した製品不具合とは扱わない。Server libの再buildは4回、Cargo表示で約430 / 296 / 308 / 330秒を要した。最終のbuildと追加1件実行を含むコマンドは333.184秒、対話作業全体のwall-clockは別途測定していない。コマンド・途中失敗・最終結果は同じローカル検証ディレクトリのlogに保持した。

比較sourceは上記commitだが、追加のbaseline buildを避けるため同等条件の再実行・性能比較はしていない。先行段階の広いsuite結果を今回の成功証拠に流用せず、最終sourceで上記11件を新規実行した。利用者の指示に従い、標準`deno task test`全体、Serverのfilter外・integration/bin target・doctest、他crate、Web、検証toolのテスト、opt-in E2Eは未実行であり、標準suite全体や全障害/再試行条件の成功は主張しない。`yoi.local/`への書込み、稼働Workerの作成・停止・復元、Server/Runtimeの再起動・binary更新は行っていない。
