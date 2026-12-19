# Rust / doctest: 所属・保証・未把握

## event12のA/B返却：既存IDへの追補（b079既存raw）

初回の未実行記述は歴史的snapshot。Aの[REPORT](../../../target/t921-area-runtime-worker/REPORT.md)・[evidence](../../../target/t921-area-runtime-worker/evidence.json)・[validation](../../../target/t921-area-runtime-worker/validation.json)、Bの[REPORT](../../../target/t921-area-other-rust/REPORT.md)・[110target](../../../target/t921-area-other-rust/TARGETS.md)・[doc所有/全名](../../../target/t921-area-other-rust/DOCTESTS.md)・[evidence](../../../target/t921-area-other-rust/evidence.json)・[verification](../../../target/t921-area-other-rust/verification.json)を実読し、以下へ接続した。詳細全表は再複写しない。sourceはb0794e9/tree310bec55、両runの再集計で新測定ではなく、無視対象rawの別clone可用性は保証しない。

| 既存ID／範囲 | 説明できたこと・判断 | 残る具体的な問い |
|---|---|---|
| RUST-X1/X3/X4、R-G03のWorker/Runtime（A） | 14binary/82suite/2617登録、両run2607pass/9fail/1ignored。Runtime lib425.198・Worker lib132.775suite-s（warm）。9失敗は同sourceで反復、変更前baseline認定ではない。新最適化採用0 | Workerの空pageを返す現契約と旧350ms long-poll期待1件の主担当を照合。Runtime8失敗はpending workspace/retained identity/erase後inventory/cleanup数/fence/checkpointの6群を混同しない。lost-ACK9秒×2は実時計だが、cleanup5秒はb079ですでにstart_paused=trueの論理期限であり実5秒削減仮説は撤回。257MiB保持・Git/profile準備と各代表phaseは未測定。全thread増加、負例削除/timeout延長は選ばない |
| RUST-X1〜4、R-G01/02/04/05（Server除外）/06/07/08（B） | 40package/110binary/164process/3230登録、両run3221pass/1fail/8ignored、warm289.423suite-s。箱内の名別status不明0は全8415名監査ではない。新最適化採用0、既存stream/Serviceの局所成果だけ再利用 | R-G05 DB群219.730suite-s：Subjektiv `bounded_memory_reads_are_scoped_ordered_and_immutable` のopen_store、Ticket `sqlite_backend_persists_core_ticket_operations` のopen→open_verifiedを各代表callerとして分ける。期待shape共有は既存。agen trybuildはE0599拒否を保ったrender差、履歴/同toolchain比較は未実施。protocol/typescript非到達・Engine fixture早期return/表示のみの保証gap、R-G04実保存、R-G08製品/目視境界を残す |
| DOC-X1/X2（B） | 46所有/34登録、13pass/21ignored、compile_fail9・no_run1をinclude元まで対応。47footerはfeature-permissionsのrun/compile_fail分離。全名/所有対応の旧未知はこの通常条件で減った | ignore例の実compileや他feature/明示docは未実行。Cargo表示117秒、lock4行、rustdoc小区間の包含を説明できても精密なcompile/lock/body秒は未分離。timeout延長/除外/成功cacheは棄却 |

[AのR-G03追補](../../../target/t921-area-runtime-worker/R-G03-remainder.md)と[CのW/C照合](../../../target/t921-area-web/rg03-gap.md)で、standalone/flow/jobの所属穴は7binary/12suite/267登録、W/Cとも265pass/1fail/1ignoredまで補完した。warm200.689suite秒はwallではない。flow22名は低層遷移、job11名はstrict contract、Standaloneは実Host/Controller/DB/子processの保証を所有し代替不可。唯一のcompaction caseはrestore attribution拒否で後段compact/seed未到達、原因未分類。ignored子helperを親が起動することとOS回収監査は別。親がAの24stdout hashを再照合し差0。R-G03全phase/全assert保証対応、B以外のServerは未完。

選択済みA/B4caseは[親の新単独診断](../../../target/t921-phase/ab-saved-1795942814536/summary.json)でlost ACK18.375601秒、paused cleanup0.011772秒、Subjektiv memory0.258754秒、Ticket core0.153953秒、各1pass/timeout取消0。既存binaryの現hashと条件は同directoryのidentity.json、通常隔離・内部1thread/top-level逐次、buildなし。historical run時bytesの独立証明やphase別測定・改善前後比較ではない。[Bの具体instrument境界](../../../target/t921-area-other-rust/NEXT-EXPERIMENT.md)でexpected/actual/DB/body/dropの実費は残り、既存cacheを再発明しない。現rootでの採否と局所比較は[索引](README.md)、guestの各1process/生成feature/runner名別statusの残りは[Build/runner](build-runner.md)へ接続し、横断費用を追加caseに数えない。初回A/Bの読取診断と後続4caseの新単独実行を分け、phase比較と採用改善はなお未実施とする。

## RUST-S: Cargoの定義とcase候補を分けた観察

[targets](inventory/rust-targets.tsv)は47 packageの全180 targetについてpackage/name/kind/source/test/doctest/required-features/default-memberを持つ。通常入口は`tools/test.ts:rustBuildCommand → rustTestCommands → discoverRustCommands → execute`、すなわち`cargo test --workspace --exclude yoi-e2e --no-run --message-format=json`で得た**実artifact**を列挙する。root default-members46の単純合計ではない。通常Rustのtest flag true134も実binary数の代替にしない（features・同一executable・Cargo選択の差がある）。

[宣言一覧](inventory/rust-declarations.tsv)は`#[test]`/`#[tokio::test...]`等の地点・次のfn名、[ファイル一覧](inventory/rust-files.tsv)は0宣言のhelper/fixtureも含む。通常領域8,671＋E2E71=8,742 lexical属性。test定義macro内のfn、文字列中の属性、cfg非到達や複数targetからincludeするmoduleがあり、過大・過小双方があり得る。macro定義79地点も[別一覧](inventory/rust-macros.tsv)に残した。例: Serverの`session_registration_binding_tests::registration_case!`、`memory_native_authority_tests::matrix_case!`、`subjektiv_journal_tests::journal_recovery_cases!`は展開名を静的regexで確定できない。これはRUST-L未完の具体的な理由である。

同型の所属はcrate名・Cargo target source・共通module/fixtureの構造から分類する。共通名を持つというだけでassertionや認可が同じとは判断しない。**全caseの守る保証を読み切ったという主張ではない。** 詳細fnへは宣言一覧のpath/lineから辿れる。次表の分類は見渡すための排他的なpackage群であり、接続保証は横断する。

| 同型群 | 所属package（漏れ確認用） | 共通形と、混ぜて削減できない境界 |
|---|---|---|
| R-G01 API/構成 | protocol, runtime-api, server-api, subjektiv-api, error-contract, manifest, config-source, config-source-wasm, config-schema-derive, builtin-source | wire/schema/decodal/組込み資源。typed shapeと実HTTP/storage authorityは別。generated TS/Wasmとnativeの一致はBUILD/WEBと接続 |
| R-G02 macro/LLM | agen, agen-macros, api-macros, api-macros-impl, client, mcp | 変換・transport・公開API・compile-fail。trybuild入力2件等をtest関数1件と混同しない。mcp-stdio-mock-serverはtest=falseの補助binで通常test成功数に足さない |
| R-G03 Worker実行 | worker, worker-runtime, standalone, flow, job | 状態・通知・restore・service/tool・実Host。current grant/owner、取消、Session保持、内部子と外部Runtimeの境界は別。loopbackのモデル代替は実Host/DBをfakeにした証拠ではない |
| R-G04 永続記録 | session-store, content-history, content-history-store, content-history-adapters, session-metrics, session-analytics | bytes/hash/history、transaction/CAS、projection/集計。純粋hash一致と実transactionのrollback/ABA保存は別 |
| R-G05 Workspace状態 | yoi-workspace-server, ticket, merge-request, project-record, workspace-drive, feature-storage, feature-permissions, memory, subjektiv, secrets | 実SQLite/schema/HTTP署名/認可/Job/Memory。struct parsing、保存制約、現在主体/権限、response loss/replay、物理migrationは同型入力表だけに縮約できない |
| R-G06 FS/tool | workdir, fs-operation, tools | path/symlink/remote/command/cleanup。論理scope・実解決path・元認可・provider isolation・子process回収は異なる故障。ignored systemd等は明示実行と別 |
| R-G07 Plugin | plugin-plan, yoi-plugin-pdk, yoi-plugin-runtime | 正規package・WIT/Wasmtime guest・Host実装。template compile、component execute、実HTTP/current grant/receiptは別の保証 |
| R-G08 UI/診断 | yoi, tui, lint-common | CLI/TUI/局所lint。yoi bin/libやServer/Runtime binをlib unitだけで代替しない。製品組立はE2Eへ |
| R-G09 明示製品 | yoi-e2e | 通常から除外。[E2E記録](e2e.md)でlib helper/tests/exampleを分ける |

## 共有fixtureと既知コストの境界

- `crates/workspace-server/src/store_test_support.rs`は検証済み空schemaをOnceLockのtemplateから**各独立DBへBackup**する。既存ファイルは`open_for_test`へ戻り、prepared接続でもnative ownership fence/SQLite設定/DB executorを維持する。template生成/copyのlockとcase実行のlockは同じではない。`server.rs`のPreparedFixtureとStartup、移行テストのuncached constructorを混ぜない。
- `store.rs`のversion別template、`fixtures/*.sql`、`published_journal_test_support.rs`、`server_assignment_test_support.rs`は通常API・旧保存形式の観察境界。T-920の移行世代削減を今回の基点へ取り込まない。現在の物理DDL・receipt・data/reopen拒否を別々に測る必要がある。
- Workerの`runtime/worker_allocation/test_util.rs::RuntimeDirSandbox`はprocess-global pathを触る。通常runnerがworker/worker-runtime/Server全targetを1 test-threadにする根拠で、全testをpure/parallel-safeと断定できない。`tests/support/restore_environment.rs`とrunnerのchild環境隔離は重なるが同じ層ではない。
- Serverのplugin host-only fixture最適化`f01660d1752c226a8afd5092a3834bf0ba448286`、その記録`b58cbf93facae3d9be92b940939c72c56eeb6f45`、Server shard16予算`17f2747a72ca69675aa7c6309028478554455ac5`は基点の祖先（`git merge-base --is-ancestor`各exit0）。既存改善として扱い、未実装候補へ再計上しない。
- 旧[コスト記録](../test-cost-2026-11.md)にはServer/Journals/retained migration/Pluginの重さ、GNU link未完・leaf LLD/opt0の特殊診断がある。source・toolchain・負荷・profileが揃う実比較を今回行っておらず、旧131 binaryや8,045名/秒数を現targetへ付替えない。今回のcostは未測定で、優先仮説としてだけ読む。

## DOC-S: doctestの定義範囲

通常runnerは`cargo test --workspace --exclude yoi-e2e --doc --no-fail-fast`を**1 top-level suite**として実行する。通常46 library系targetのdoctest flagがtrue。fence候補44は全workspaceのRust commentの明示tagとcrate Markdownの開始fenceを拾っただけで、ignore/compile_fail/text・READMEが実rustdocへincludeされるか・tagなしcomment fenceの漏れも含む。fence数=実doctest数ではない。

crate `lib.rs`がREADMEを`include_str!`するため、README側の例もcompile費用を持ち得る。rustdoc内でのcompile/execute、ignored、compile_fail成功、0件targetを分ける必要がある。通常`--no-run`のartifact列挙だけでdoctestは完了しない。E2Eのlibrary doctest flagも通常runnerには含まれない。

## 未把握の箱: 独立委任の問いと返却証拠

全て未完。IDの完了は表の証拠を返し、索引の対応L/M/Jへ照合すること。実装はその後に選ぶ。

| ID/親 | 独立範囲・具体的な問い | 必須の返却証拠/完了条件 | 判断・依存 |
|---|---|---|---|
| RUST-X1 / L | 通常全Cargo artifactは何binary/featureか。macro/cfg込み全caseとignoredは何か | source/toolchain/configとbuild JSON、各binary path/hash・cwd・完全list、失敗list含むinventory。宣言との差分を分類 | 単発完走できる有限build枠が必要。短いtimeout反復を進捗率にしない |
| RUST-X2 / L,J | ServerのAPI/DB/owner/移行/Journal/Job/Pluginで同型群と異なる拒否境界はどこか | 全選択名をmodule/fixture/保証へ対応。current grant/ownerと純粋規則・物理保存・response-lossを区別し代表assertを提示 | RUST-X1後に実所属を確定。fixture重複だけでcase削除しない |
| RUST-X3 / L,J | Worker/Runtime/Standaloneのrestore/service/subworkerとFS/remoteはどの実接続を持つか | list名→production caller→result/保持/取消の対応、process-global資源と隔離・故障負例一覧 | Serverのnative認可・Sessionをfakeへ置換しない。E2Eの利用場面とは別 |
| RUST-X4 / M,J | Server/shared DB、Journal、Plugin、retained migrationの現在の支配コストは何か | 同profile/cache/負荷の代表phase反復、外側/内部build、準備/実行/待機/回収、全体wall。phase包含を明示 | T920の別target/同Runtime負荷を記録。移行世代変更を改善案へ混入しない |
| DOC-X1 / L | 各libraryの実doctest登録/ignore/compile_fail/0件は何か | 全通常46所有targetとrustdoc結果・実名、README include対応、未到達/失敗を保持 | fence snapshotを成功へ読み替えない |
| DOC-X2 / M,J | rustdoc compileと実行、Cargo lock待ち、並列競合の寄与は何か | 標準doc commandのwall、実行時間と分離できないcompile区間、cache/他suite同時条件。改善案は同条件再測定で判断 | 旧221.88秒を現runner180秒内完走の証拠にしない |

## package別の静的大きさ

次表は所属を監査するためのsnapshot。target数はexamples/custom-buildも含み、test属性数はそのpackage directory内のlexical地点（workspace外guest等の到達も未解決）であり実caseではない。

| package | Cargo target定義数 | lexical test属性 |
|---|---:|---:|
| agen | 18 | 387 |
| agen-macros | 1 | 5 |
| api-macros | 9 | 29 |
| api-macros-impl | 1 | 0 |
| builtin-source | 2 | 4 |
| client | 2 | 59 |
| config-schema-derive | 1 | 2 |
| config-source | 2 | 56 |
| config-source-wasm | 1 | 3 |
| content-history | 3 | 14 |
| content-history-adapters | 3 | 12 |
| content-history-store | 2 | 10 |
| error-contract | 3 | 32 |
| feature-permissions | 5 | 28 |
| feature-storage | 1 | 57 |
| flow | 1 | 22 |
| fs-operation | 2 | 65 |
| job | 2 | 11 |
| lint-common | 1 | 8 |
| manifest | 2 | 253 |
| mcp | 3 | 19 |
| memory | 1 | 5 |
| merge-request | 3 | 69 |
| plugin-plan | 1 | 9 |
| project-record | 1 | 5 |
| protocol | 2 | 111 |
| runtime-api | 5 | 54 |
| secrets | 1 | 5 |
| server-api | 25 | 195 |
| session-analytics | 1 | 12 |
| session-metrics | 1 | 5 |
| session-store | 4 | 282 |
| standalone | 4 | 234 |
| subjektiv | 1 | 201 |
| subjektiv-api | 2 | 11 |
| ticket | 4 | 177 |
| tools | 3 | 170 |
| tui | 1 | 358 |
| workdir | 8 | 210 |
| worker | 14 | 1711 |
| worker-runtime | 4 | 925 |
| workspace-drive | 3 | 67 |
| yoi | 2 | 198 |
| yoi-e2e | 11 | 71 |
| yoi-plugin-pdk | 5 | 14 |
| yoi-plugin-runtime | 4 | 62 |
| yoi-workspace-server | 4 | 2504 |

## T921追観測: Rust準備のみ（source 252410ea）

[RUST-X1/BUILD-X1の読取preflight](rust-preflight.md)で既存exportのbuild→list限定driver、effective条件、保存・突合方法と長時間経路の境界を具体化した。driver/全Rust compile/metadata/実artifact/listは未実行。RUST-X1/BUILD-X1、RUST-L/Mは未完維持。通常Web schemaのmanifest example compileは[JS追観測](js-observation.md)内の準備費用であり、通常Rust全build成功へ付け替えない。

## T921有限追読: 全9群の保証・fixture・内部build（基点 bbe8989e）

**今回増えた証拠は代表経路の静的読取であり、全実名列挙・新規Rust実行・性能比較ではない。** 読取基点は`bbe8989e8dd184348fa2a85f51fd4a56b71e9687` / tree `42fd3c4fae5542873b2c5bcec3b2ca7939681095`、開始時clean。初回基点`2b911594`からの変更pathは本report配下だけと`git diff --name-only`で確認したため、既存inventoryの製品/test/lock/features/生成元の静的所属を再利用する。過去の実行成功・所要時間の付替えはしない。

指定の本書・[共有cost図](shared-cost-map.md)・[索引](README.md)・[証拠](evidence.md)、root `AGENTS.md`、`docs/README.md`、`docs/development/{validation,rust-testing-strategy,work-items}.md`を読んだ。以下は実装一覧の新正本でなく、この基点で何を読み、どこが未確認かを残す報告である。主担当は人員でなく**故障保証を所有するテスト層**を指す。全case未列挙なので、代表assert以外はpackage/moduleによる**静的所属**に留まる。特にR-G01/02/04/07/08を「その他」へまとめない。

### 大きさの再照合（実case分母ではない）

上のpackage所属で`inventory/rust-targets.tsv`と`rust-files.tsv`を読取集計した。target定義にはexample/custom-build等を含む。lexical属性にはhelper/macro/guest内の非到達候補を含み、ファイル数もテスト専用ファイル数ではない。test=trueも実executable数ではない。

| 既存群 | package数 | target定義 / test=true | lexical属性 / Rustファイル | 実binary・実登録名・現在時間 |
|---|---:|---:|---:|---|
| R-G01 | 10 | 45 / 21 | 721 / 119 | 全て未取得 |
| R-G02 | 6 | 34 / 31 | 499 / 153 | 全て未取得 |
| R-G03 | 5 | 25 / 21 | 2,903 / 400 | 全て未取得 |
| R-G04 | 6 | 14 / 12 | 335 / 50 | 全て未取得 |
| R-G05 | 10 | 24 / 22 | 3,118 / 471 | 全て未取得 |
| R-G06 | 3 | 13 / 13 | 445 / 72 | 全て未取得 |
| R-G07 | 3 | 10 / 10 | 85 / 23 | 全て未取得 |
| R-G08 | 3 | 4 / 4 | 564 / 44 | 全て未取得 |
| R-G09 | 1 | 11 / 10 | 71 / 25 | 全て未取得（通常外） |

**9群のpackage行の合計**は47 package / 180定義 / test=true 144 / **8,741属性 / 1,357ファイル**。通常8群分は46 / 169 / 134 / **8,670属性**。これとは別に`rust-files.tsv`のpackage欄`-`で`tests/support/restore_environment.rs`が**1属性 / 1ファイル**あり、全snapshotは8,742属性 / 1,358ファイル、通常所属候補は8,671属性となる。共有helperはWorker/Runtime/Serverにincludeされる静的接続で、R-G03/05へ説明を接続するがpackage所有の新群・追加caseとして二重計上しない。実際のmodule到達/展開重複はX1で照合する。この抽出軸の差を読破率・保証網羅率・速度順位に換算しない。

### 主担当保証と代替境界（RUST-X2/X3、RUST-Jへの読取根拠）

表中のcrate名から始まるpathは`crates/`基準。Server行の`server/tests/`とtest basenameは`crates/workspace-server/src/`以下、同じ行の省略basenameは直前と同じtest directory/moduleを指す。「assert」はソースに書かれた期待結果であり、今回そのassertへ実行到達したという意味ではない。

| 既存群 | 主担当・代表production caller → 観測assert | 代替している境界 / 代替できない保証 |
|---|---|---|
| R-G01 API/構成 | `protocol/src/lib.rs::authenticated_submit_replaces_wire_source_with_transport_identity`はSerde後のwire sourceをUntrustedWireとする負例（transportの実主体stampは別）。`config-source/src/lib.rs::candidate_evaluation_rejects_invalid_unreferenced_decodal_source`は本番SnapshotEnvironmentの未参照Decodalにもsyntax拒否、`host_environment_evaluation_uses_only_snapshot_imports`はsnapshot import結果42を検査。`runtime-api/tests/startup_http.rs::generated_client_normalizes_known_problem_and_actual_metadata`は本番`RuntimeApiClient::get_worker`→loopback HTTP→generated error hookで、Runtime403のcause/public facts保持、秘密文言非露出、Browser409をRuntimeに返す不正metadataはUnknownをassert。`error-contract/tests/contracts.rs::shared_domain_fixtures_roundtrip_and_storage_uses_current_visibility`は本番projection/codecでfixture roundtrip・再投影でも元facts不変を確認。schema/組込み資源の所属はmanifest/config-source/builtin-source、生成辺は共有cost図BUILD-X3 | HTTP response/認可factsとin-memory snapshotはfixtureで、Serverの署名・current owner/grant・永続operationは通らない。型/byte一致やWebのsaved Wasm起動だけではnative↔Wasm再生成一致、DB保存、Host認可を証明しない。全feature到達・他DTO/構成入力表は未監査 |
| R-G02 macro/LLM | `agen/tests/transport_retry_test.rs::retryable_status_returns_api_error_without_retrying`は本番`HttpTransport<DummyScheme>::stream`へ503を返し、API errorと1 requestを検査。retry/backoff主担当はtransportでなくEngine lifecycle。`agen/tests/engine_fixtures.rs::test_engine_with_programmatic_events`は本番Engine::runに代替LLM列を供給しFinishedをassert。隣のfixture依存2caseはfile欠落で早期returnし、`test_engine_tool_call`はcall数を表示するだけなので到達/実assertを別照合する。`mcp/tests/stdio_lifecycle.rs::{initializes_mock_stdio_server,shutdown_terminates_or_kills_uncooperative_server}`は`McpStdioClient::connect/shutdown`と実stdio子で初期化/終了分類。compile制約主担当はagen/api-macrosのtrybuildとrename consumer（B-G03） | LLM/providerはloopback/script、transportのscheme/parserはDummyScheme、MCP peerは補助binであり実providerのSSE・外部MCPやServer認可ではない。公開typestate/macro診断はruntime入力表で代替不可。`client/tests/backend_workspace.rs`のoperation key/selector serde保持は実Backendのreplay・接続許可そのものではない |
| R-G03 Worker実行 | `worker/tests/restore_test.rs::restore_from_worker_metadata_rejects_missing_metadata`は実FsStore/metadataからWorker restoreの**prepare前拒否**を検査。`internal_subworker_restore_test.rs::restore_reclaims_and_clears_legacy_process_children`は本番registry load→delegated scope回収、metadata子一覧とruntime projectionが空を確認。`standalone/tests/host.rs::in_process_host_runs_text_and_read_tool_then_shuts_down`はHost→protocol submit→Controller→実Read→modelへの結果供給、UserMessage/ToolResult/RunEndとsocket不存在→shutdown。`worker-runtime/src/worker_backend_restore_registration_tests.rs::bridge_partial_snapshot_registration_retains_original_streams_and_autonomously_recovers`は実factoryの部分公開で同一Controller/stream保持を検査 | Standaloneのmodelのみscriptで、Read/Session/Hostまでfakeにしていない。一方、prepare前拒否をrestore全成功、内部子のscope回収を外部RuntimeのPID回収、in-process socket不存在を製品Server/Runtime起動成功と扱わない。flow/jobの規則・service全面は静的所属のみで全assert対応未完 |
| R-G04 永続記録 | `content-history-store/tests/transactions.rs::{reopen_full_text_restore_aba_and_stale_head_preserve_current,caller_rollback_keeps_source_projection_and_head_atomic}`は本番`ScopedStore::adopt/head/snapshot/read`＋実SQLiteでABAの別history ID、stale拒否、再open後bytes保持、rollback後business projection/headが旧値をassert。`session-store/tests/fs_store_test.rs::create_segment_replacement_keeps_open_old_log_and_commits_complete_new_log`は本番FsStoreと実FSで旧readerのinode保持・再open時の完全な新logを確認。`session-metrics/src/lib.rs::explicit_reader_and_export_preserve_compaction_lineage`はrecord_metric→FsStore→reader/exportでlineage/correlation保持・通常snapshot非混入・JSONL/再open一致をassert。`session-store/tests/capture_contract.rs`は本番capture→DTO codec→pure readersの公開境界。content-historyのgolden/native/raw Wasm辺はB-G08 | history-storeのAuthorityはexact-key Host fixture、business projectionは小tableでServer current認可を代替。metricsのsegmentは手動fixtureで実compaction起動を通さない。capture suiteは冒頭に明記の通り永続化/Worker/providerを起動しない。hash/parity・captureの成功でreal append/reopen/transaction/CASや保持判断を代替不可。analytics全projection対応は静的所属のまま |
| R-G05 Workspace状態 | `server/tests/session_registration_connected_tests.rs:669,750`はBrowser POST→実認証/preflight→Runtime HTTP→署名callback→DB/metadata再読。拒否時attributionなし・cause保存・資源残存を別観測、commit後response lossではattribution1行でもRuntimeはoutcome_unknown、callback1回/model0回。`subjektiv_journal_connected_tests.rs::backend_real_runtime_journal_release_and_next_body_persisted_startup`は本番Runtime factory→Controller→signed Host startup read→実Sessionでstartup1回・初回人間入力より前に保存をassert。`backend_job_tests.rs::backend_job_storage_lock_exhausts_budget_then_same_owner_probes_and_saves_result`は実SQLite lock→結果受付→同owner recovery probe→result保存/attempt1/input1をassert | Journalの当該接続caseは外部modelだけscript、Browser authはそのcaseの外（registration/browser別suite）。Jobのexecution backendやassignment支援のController protocolはdeterministic代替なので、本物Controller停止・releaseはconnected suiteが主担当。ticket/MR/drive/feature-storage/permission/memory/subjektiv/secretsの全input表・migration/owner/receiptはpackage静的所属に留まり、代表3経路で全監査済みとはしない |
| R-G06 FS/tool | `tools/tests/edge_cases.rs::symlink_to_outside_scope_is_rejected_for_write`は本番Read/Write→Workdir→実symlinkで拒否分類、秘密path非露出、外側file不変をassert。`workdir/tests/remote_close.rs::close_http_rejection_or_lost_response_requires_another_delete`は本番RemoteWorkdirSession→gate付きloopbackで失敗後再DELETE/204確認。`workdir/src/local.rs::cancellation_kills_command_process_group_descendants`は実start/cancel/collectでCancelledと子の書込marker非生成を検査 | remote provider/tokenはfixtureでRuntime lease・署名認証の接続ではない。`fs_denial_origins.rs`のsynthetic変換は実symlink escape検査と別。systemd integrationはsession openをpreseedし、実cgroup/HTTP/terminal経路を持つが通常ignored。論理scope・物理解決・provider ceiling・元認可・cancel/cleanupを同じ負例へ畳まない |
| R-G07 Plugin | PDK `tests/template.rs`は本番template→Cargo→core→component encode→WIT imports/exports（B-G04）。runtime `tests/service_component.rs::authored_service_recovers_with_receipt_lookup_before_rebuilding_a_mutation`は本番Executor compile/service_start/event/stop→OwnerHostで2 attemptでもwrite/send各1、lookup2をassert。`cancellation_during_effect_wait_preserves_unknown_observation`はCancel後CancelledかつIndeterminate。Server `server_plugin_host_tests.rs`側がcurrent Subject権限/署名/SQLite receipt/TLS接続の主担当で、子module `authority_storage::scoped_subject_database_rereads_policy_changed_on_independent_connection`は同じretained DB handleでも別接続revoke後に拒否をassert | PDK template検査はguest instantiate/HTTPSを行わない。runtimeのOwner/TestHostはstorage/network代替で実durability/live grantを証明しない。Server Host fixtureは外部peer DNS/socket/trustと無関係Worker実行のみ代替。guest compile成功・component invoke・署名/current authority・receipt保存/取消を別に残す |
| R-G08 UI/診断 | `yoi/src/config_cli/tests.rs::lost_commit_response_retains_exact_payload_and_later_edits_through_retry`は本番config_cli::run→generated client→実checkout保存で応答喪失時exit7/pending保持、Retry同payload、receipt後も後編集不変をassert。`tui/src/invocation_tests.rs::{feature_invocation_discovery_alias_selection_and_confirmation_are_occurrence_scoped,feature_invocation_raw_text_paste_and_unknown_payloads_do_not_dispatch}`は本番composer選択からtyped Methodへの出現箇所限定dispatch/不正raw拒否。`lint-common/src/frontmatter.rs::split_frontmatter`のtestsは正常分割・delimiter欠落・空bodyの局所診断。実argv→Server→DB再openはR-G09のconfiguration_cliが所有 | CLI peer/receiptはscript、clientはNoAuthorizerなので本番認証/採用成功でない。Appのdescriptor/completion eventは合成で、実terminal/送信/Worker実行・製品Runtime起動を通さず画面目視とも異なる。lint分割成功はYAML意味/domain権限/repo全lintでない。CLI/TUIを下位API/Worker libだけで代替せず、yoi bin/lib・Server/Runtime binの実選択はartifact待ち |
| R-G09 明示製品 | `tests/e2e/tests/configuration_cli.rs::source_edit_push_repull_and_no_change_survive_backend_restart`は実featureless yoi argv→実loopback Server→隔離SQLite→restart後pullの場面。`authenticated_nonowner_cannot_read_preview_or_adopt_owner_workspace`が実認証/非owner拒否。shared harness/providerが製品起動・所有process/DB/ports・回収を所有 | 当該CLI場面はRuntime/modelなし。owner suiteのunknown-send recoveryをここで保証したことにしない。9 integration target/lib helper/example、restore fixture取得やbrowser固有認証は別選択。[E2E記録](e2e.md)への所属だけを残し、UI操作シナリオE2Eの採用/新実行や通常Rustへの加算はしない |

### fixture/process/内部buildの帰属（RUST-X4への読取根拠）

**共有単位はprocess・fixture・target-dirごとに異なる。** 外側Cargo `--no-run`の費用とtest実行内の内部Cargoは別phaseである。共有cost図のB-G番号は横断費用の参照で、新たなcase/suiteの加算でない。

| 群 | 実読した資源/共有単位と内部build | 現在費用について分かる限界 |
|---|---|---|
| R-G01 | error-contractのJSON、permission wire、config-sourceのunicode fixturesは不変入力。Runtime HTTP caseは独立listener/task。worker build.rsはprompts rerun、Runtime build.rsは本番ProfileSourceArchive build/verify/resolveをCargo内で実行（B-G02）。Web schema CargoはWeb unit内（B-G06） | native lib/feature生成check・Wasm再build・Web saved Wasm起動の時間は別。全体wallへ生成費を再加算しない。現在の支配phaseは未測定 |
| R-G02 | trybuild（agen2入力/api-macros34入力）はtest内compile。rename consumerはfresh source＋profile配下`compile-tests/api-macros-renamed` targetで外側Cargo lockを避ける。MCPは`CARGO_BIN_EXE_mcp-stdio-mock-server`の実子とinitialize/request/kill deadline。LLM HTTP fixtureはcaseごとpeer（B-G03） | target-dir分離は内部Cargoゼロでも全競合ゼロでもない。trybuild入力数≠test関数数、補助binを成功testへ足さない。Engine retry待ち/transport時間/stdio起動・終了/compileは未分離 |
| R-G03 | 独立TempDir/FsStore/metadata/RuntimeDirとControllerを使用。`runtime/worker_allocation/test_util.rs::RuntimeDirSandbox`はENV_LOCK下でprocess環境pathを変更・Dropで復元。`tests/support/restore_environment.rs`はcheckout所有pathをfail-closed確認するだけで環境を設定しない | runner `shardRustCommand`はworker/worker-runtime全targetを1 thread・36名予算にする。別process/shardのstatic/ENV_LOCKは共有されず、runner child隔離とcase local lockは別層。startup/Session準備/待機/stopの時間は未測定 |
| R-G04 | history transactionはcaseごと実Connection/DB、一部in-memory、一部file/reopen/独立接続。captureはpure codec/readers。FsStore session永続fixtureは別suite。raw Wasm parityは明示build/adapterで通常native成功とは別（B-G08） | SQLite in-memoryでもreal transactionを保持する。DB case間の共有transactionや成功cacheへ置換しない。golden parse/hash、SQL/savepoint、append/reopen、集計、Wasm compile/runの寄与は未測定 |
| R-G05 | `store_test_support.rs:9–75`のprocess-local `OnceLock<Mutex<Option<Connection>>>`は空schema準備とBackupだけlockしcase実行はlock外。各DB/PRAGMA/executor/ownership fenceを保持、既存DBはopen_for_test。`server.rs::WorkspaceDatabasePreparation`のStartupとPreparedFixtureを区別。`store.rs`のversion-keyed templates、frozen SQL、published_journal支援は別。Jobは独立SQLite blockerと回復ownerをstop、connected JournalはRuntime/HTTP/Sessionを実接続 | runnerはServer全targetを1 thread・16名予算とするのでshardごとtemplate初期化し得る。DDL/migration、Backup、authority open、Runtime起動、model待ち、stop/reopenを分けないと費用は不明。published fixtureの空config cutoverはJournal値を保存するための限定fixtureで、T920の世代削減効果ではない |
| R-G06 | 各TempDir/LocalWorkdirSession、remote Provider listener/task（Drop abort）、HTTP gate。local cancel負例はready確認後cancel→terminal読取後に500ms待ちmarker非生成を検査。toolsのRegistry/router/read-before-edit履歴はattachment境界で独立 | 500msは静的な待機設定で実測値でなく、保証を残す代替同期未検証のまま削除しない。TERM/KILL/close・実FS準備/回収・systemd前提は別費用、root runner helper27成功から外挿しない |
| R-G07 | PDK二templateは`target/sdk/guest`を共有しOnceLockなし（B-G04）。runtime executor/service/ticket guestは別target-dir、各binary/processのOnceLock bytes→encode→package→Executor compile/invoke（B-G05）。executor PURE/HTTPSはchecked-in bytesも使う。Server Host Fixtureはfixture内OnceLockでExecutor/CompiledToolを遅延初期化、host-onlyをinstantiate不要にする既存改善あり | Cargo artifact warmでも別shardのCargo起動/lock/encode/Wasmtime compileは残り得る。`with_authority_database`の既存physical-open削減はlive readsを省かない（別接続revoke負例あり）。現before/after未測定で既存改善を再提案・再計上しない |
| R-G08 | CLI checkoutはTempDir/file/lock＋script listener、TUI App/input/composerはin-process。lintは局所入力。製品yoi/server/runtime buildはlib testとは別でR-G09/B-G07へ帰属 | UI state構築/描画、CLI file操作/HTTP、実子起動の比率は不明。TUI lexical358やyoi198を重い証拠にしない。描画変更・撮影は今回なし |
| R-G09 | `worker_environment.rs::worker_binary_provider_info`はprocess-local OnceLock<Result>。3製品overrideのどれか欠ければ1 Cargoでfeatureless yoi/server/runtimeを`target/e2e-products`へbuild。`src/lib.rs::yoi_binary_info`は別providerでTUI用e2e-test feature/別target。setup deadline負例は所有childのkill/reapを検査（B-G07） | helper/lib testの費用と製品利用場面は別。process横断build-onceでない。部分overrideと全override、test-supportと製品feature、hash/cache、起動/readiness/認証/回収を照合しない比較は無効。通常Rust wallには含めない |

### 不明点を閉じる次の有限観察とRUST-Jの判断

**この追読での最適化採用は0、改善不要の確定も0。** 代表assertと共有資源の所在までは読めたが、M（費用）と全選択名の対応がないため、J全体は未完である。次表は新ID/新帳票でなく既存X内の小さい観察候補。全file読破を先行条件にせず、同sourceの既存artifact/listが得られれば再利用し、無ければ「未列挙」を返す。buildを要する実験は別途許可された枠でのみ選び、今回実行していない。

| 群・既存親 | 残る具体的な不明 | 次に返せる有限証拠 / 現在の判断 |
|---|---|---|
| R-G01 / RUST-L,J（X1・X2接続、生成はBUILD-X3） | protocol/typescript等の通常feature到達、全DTO/decodal負例と実API保存の対応、saved Wasmの生成元一致 | metadata/artifact feature→代表startup HTTP名→protocol/構成生成checkの1系統を照合する。native/generator/Wasm/Serverの何を通るかを分離。全生成checkを一括起動せず、型の入力表は所有層、current認可はServerに残す |
| R-G02 / RUST-L,J（X1接続、内部compileはBUILD-X2） | Engine retryの負例とtransport1試行の分担、全provider/stream/error/macro展開の実選択、trybuildとstdio費用 | まずEngineのretry担当1 moduleとtransportの1 request assertionを対応付け、MCP initialize/不応答shutdownとcompile-failを別phaseで選ぶ。compileが必要ならrenameまたはtrybuild1 targetだけを同profileでcold/warm観測。負例削除や成功marker cacheは選ばない |
| R-G03 / RUST-X3（L,J） | 全restore/service/subworker名→current scope/owner/Session保持/取消の対応、process-global初期化の実反復、flow/jobの低層規則との重複 | 既存listからStandalone実Read1経路、Worker prepare前拒否、Runtime部分公開1経路を各1選択し、準備/dispatch/保存/stopを記録。内部子/外部Runtimeを別行で照合。全testをparallel-safeへ変更する根拠はない |
| R-G04 / RUST-L,J（X2/X3の保存境界、WasmはBUILD-X3） | FsStore append/reopen/取消の実名、metrics/analytics集計入力とSession本体の境界、SQL/hash/Wasmの寄与 | transactionのrollback/reopen/stale負例とcapture-onlyを混ぜず選択表にする。Session永続1経路→metrics/analyticsの代表projectionへ読取接続し、SQL準備/commit/reopenと純粋計算を別測定候補にする。hash/captureへ永続保証を移す案は不採用 |
| R-G05 / RUST-X2/X4（L,M,J） | 全Server/API/store/owner/migration/Journal/Jobの実選択対応、DDL/Backup/authority/Runtime/待機の現在寄与 | `open_api_fixture`の新規/既存/Startupを各代表callerで区別し、既存listの1 shardをschema初期化→Backup→case準備→実操作→cleanupの包含付きで観測。registrationの拒否とresponse loss、Journal実保存、Job lock recoveryを異なる保証として保持。T920の移行対応範囲を変更しない |
| R-G06 / RUST-X3（L,J）、共有準備はX4 | 実scope/解決path/provider/元認可の全負例、remote lease接続、cancelのcleanup上限と静的500msの支配度 | symlink不変1件・remote lost-response再DELETE1件・local cancel1件を既存artifactで個別選び、FS/peer準備・待機・terminal/回収を分ける。systemdはread前提診断と明示選択が別に必要。固定待機の単純削除を高速化としない |
| R-G07 / RUST-X2/X4（L,M,J）、BUILD-X2 | guestが実際に必要なcase/shard数、Cargo lock/encode/Wasmtime compile/invoke比率、全current grant/owner/receipt/取消の接続対応 | まずservice guestを使う実名とServer host-only/real-componentを分類しprocess数を照合。次に許可された代表1 guest targetでphaseを計り、同source/cache/profileで反復費を判断。bytes共有範囲変更は仮説で、fresh Store/DB/認可と各case実行を残す |
| R-G08 / RUST-L,J（X3接続、製品組立はE2E-X1/X2） | CLI/TUI/lintの全実登録、引数/環境/配送/目視と製品起動の境界、App初期化とHTTP/実子費用 | composerのraw拒否とtyped dispatch、CLI path/receipt/retry、lintの代表入力をそれぞれ所有caseで読み、製品argv/Server場面への1辺だけを繋ぐ。lib→binの選択差はartifactで確認し、UI操作E2Eの新採用や新撮影基盤は選ばない |
| R-G09 / E2E-X1〜4（RUST-Jへ境界を返す） | 全9 targetの実登録/ignored/features、restore fixture取得費、製品provider hashとprocess回収 | configuration_cliのBackend-only1場面からprovider→argv→auth/DB→restart/cleanupを照合する。共通harness内lib負例と製品場面は別件数。E2E全域の実行/採用を通常Rustの完了条件へ追加しない |

RUST-X2/X3は代表caller/assertの読取が増えたが、要求された**全選択名**との対応はX1未実行のため未完。X4は共有コストの分割候補が分かっただけで支配phase/秒数は不明。RUST-J、RUST-L/M、DOC-X1/X2も完了へ変更しない。**固定IDの追加/削除/統合0、64段階＋24問いの分母増分0**。上の全9群は既存IDの詳細であり、保証単位やtestケースを増やして数えたものではない。

### この追読の証拠と検証範囲

読取コマンドは`git rev-parse/status/log/diff`、path限定`find/rg/sed`、Nodeによる既存TSV集計。build hook/guest/DDL/HTTP/Controllerを**ソースとして**辿り、起動していない。生ログは本文へ転載しない。Session保存参照は基点/clean `/bash-output/01a2246b-914a-7b51-8640-3c4e9b93e00f/stdout`、group集計 `/bash-output/01a2246e-d8ae-7b01-bfc7-51af075481de/stdout`、DB/Job `/bash-output/01a2246d-e900-79b0-94bb-4b0cc430534a/stdout`、Plugin receipt/取消/live revoke `/bash-output/01a2246d-bd5f-7261-a516-e3d95411a327/stdout`、Journal/Runtime/FS `/bash-output/01a2246f-82a8-7eb1-abf4-8f10b32994ec/stdout`、初回基点との差分/build hook `/bash-output/01a2246f-ee4f-7151-9662-6fa8b80cc85e/stdout`。別cloneからのSession参照可用性は保証しないため、判断に必要なpath/symbol/静的件数と未確認は上表に保持した。

編集対象は本書だけ。製品/test/lock/features/生成物、共有cost図/README/evidenceの変更、Git変更操作/commit、Rust compile/list/doctest/guest/trybuild/E2E/製品起動、他Workdir参照・稼働環境操作・新しい実測はない。

文書検証は新規実行した。Node/assertで元106行prefix不変、追記の9群×4表=36行、相対link12件の存在、47package行＋所属外restore helperの8,741＋1属性/1,357＋1ファイル、64段階/checked10/24 unique X不変、13代表symbolのsource存在を照合しexit0（`/bash-output/01a22475-5a35-7b23-9729-f6d99469d792/stdout`）。共有helperの3箇所のinclude先も`rg`で確認した（`/bash-output/01a22475-dd77-7072-bd6a-82dc2a7cd4f4/stdout`）。初回命名CLIは継承LD_LIBRARY_PATHに対するDeno限定spawn権限のNotCapableで検査未到達（`/bash-output/01a22474-a016-7373-b5fd-34eff122cca3/stderr`）。権限を広げず、既存検証規則同様に当該子invocationだけ`env -u LD_LIBRARY_PATH`とし、`timeout 30s ... deno run --cached-only --allow-read --allow-run=git tools/check-state-contract-names.ts`を実行、exit0/634 matching/未承認0/古い例外0。`git diff --check HEAD`もexit0（`/bash-output/01a22474-da66-7d50-abb7-e473c520f197/stdout`）。永続環境設定・cache操作・Rust実行で復旧していない。これらは文書検証であり故障保証の実行成功や性能測定ではない。補助読取R-G01/02/04/08は子Sessionの保存結果`E01a22471-a9b6-7083-91d1-502f7f8975f3`を観測し、採用したprotocol/config/Engine/FS/metrics/CLI/TUI/lint代表は親でもsource再確認した。

最終照合中に共有checkoutのHEADは`56fd92e415021ea0eae1bc0c045cc988fdb1bf83`へ動いた。本追読でGit変更操作はしていない。`git diff --name-status bbe8989e HEAD`はWeb fixture4pathのみで、参照した`crates/`・`tests/e2e`・`tests/support`・`tools/test.ts`・Cargo設定/lockにcommit差分なし、本書の元106行も不変と確認した（`/bash-output/01a22477-2fce-7201-a13c-41bef3dc0adb/stdout`）。同時に別作業のWeb dirty2pathを観測したが変更・回収していない。したがってRust読取基点はbbe8989eのままとし、Webの新差分/計測結果は本報告へ採用していない。追記末尾直前の文書検証再確認はexit0/12link/36行/命名634・未承認0・古い例外0（`/bash-output/01a22476-f69e-7b82-88f4-c392e5775d0e/stdout`）。

## T921 通常rootの有限1試行（source 2402cce1）

[phase・実名・未完・回収・次の容量条件](rust-root-once.md)に、通常build489.460秒/46package134artifact・全list8724名/419Rust shardまでの到達を記録した。rootは期限/disk安全guardで取消、424 suite中4pass/8active取消/412未起動。Serverの途中FAILED1件は未分類で、取消だけとして消さない。以前の全Rust artifact/list未到達はこの新sourceの観測で更新するが、全Rust本文/doc/全体wall・ignored総数・54未完/24未知は未完。局所2改善から全体改善率を作らない。

## T921次有限区間: R-G07の不変compile準備

[Serviceの実測・採用境界・通常並列/逐次/全crate比較](rust-service-fixture.md)に、固定guestの6反復compileをprocess内1回にした結果を記録した。通常並列targetの中央値約0.095秒短縮・user CPU約7.95秒削減を確認したが、crate全体のbuild込み短縮はゼロ。取消後fresh Hostの回復と誤共有の負例、crate61pass/1既存ignored・doc0、root cargo checkの新規成功を、以前の有限区間の未実行記録と分離する。標準全体と54未完/24未知は未完維持。

## T921次有限区間: R-G06の実測とstreaming待機の置換

**Rust全体ではなく、workdirの1 packageで実列挙と通常実行へ到達した。** 基点は反映済み`ed8aab32894986777bcd44c50d17835ff495a027` / tree `c1a54654e588026bc65761f1f23006029c1d0701`。変更codeは`2c814f350d74227a71fd3fb6a5ae6f74bc6f3766` / tree `63da6be1409ab4f49a258530c222c8be7d7c5288`、`crates/workdir/src/local.rs`の既存test 1件だけで、製品実装・型/API/認可、Cargo/lock/feature/profile、runner、共有初期化は不変。前区間のWeb最適化採用0という判断はその区間のまま維持する。

### 実行入口・範囲・cost

開始時の`target/debug/deps`にはproc-macroの`.so`だけで実行可能なRust test binaryはなかった。R-G06の独立targetを選び、`cargo test -p workdir --lib --features http-client --no-run --message-format=json`を1回有限compileしてartifactを取得した。`http-client`は現在のServer/Runtime等が通常有効にする製品featureであり、特殊profileや`--no-default-features`は使わない。artifact featuresは`default,http-client`、profileはopt0/debug_assertions/overflow_checks=true、debuginfo=line-tables-only。これは選択packageの通常targetであり、workspace全体のfeature統合graphと同一だとは主張しない。

[38 invocation/78 processの記録](inventory/rust-workdir-runs.json)はcommand/env・source/tree/dirty hash・exit/秒・156 rawのbytes/SHA-256・一次summaryと除外理由を保持する。[210登録](inventory/rust-workdir-observed.tsv)は最終package実結果から抽出し、lib175名を実`--list --format terse`の175名と全件一致で照合した。lib169pass/6ignored＋integration7target/35pass＝**8 binary・210登録・204pass/0fail/6ignored**。doctestは起動して0登録/0passであり、未起動とは別にする。6ignoredは既存の実systemd manager/cgroup/実OOM/再exec場面で、今回は通常のignoreを維持しただけで新たにskipを追加していない。R-G06全crateの登録数ではない。

| 新規実行（top-level逐次） | 結果・phase | execute / outer秒、user/sys秒 |
|---|---|---|
| base lib no-run | exit0、初回選択closure。Cargo/npm/schema由来の既存artifactはwarm、完全coldではない | 34.940 / 34.996、139.654/19.003 |
| base list | exit0、175名。libを既存`shardRustCommand`で35名×5・2threadsへ分配、欠落/重複0 | 0.011 / 0.057、0.032/0.037 |
| base lib通常5shard | 169pass/6ignored、全exit0 | 0.556/0.194/0.190/0.361/0.271、driver outer1.646 |
| gate初回有効lib再compile | exit0、依存warm。同codeをcommit後確認したno-runはfreshで0.244秒 | 5.619 / 5.831、4.800/1.650 |
| 最終 `cargo test -p workdir --features http-client` | exit0、上記204pass/6ignored、doc0。Cargo build表示9.03秒、lib0.54秒、他target表示0.00/0.00/0.00/0.00/0.02/0.05/0.74秒（丸め） | 11.070 / 11.114、31.312/9.042 |
| `cargo check -p workdir --features http-client` | exit0、選択crate closure。workspace root checkではない | 16.066 / 16.111、69.599/11.182 |
| `cargo fmt --all -- --check` | exit0、Rust全file formatの確認。試験ではない | outer6.247、6.023/0.184 |

build初回と再compileでは依存/cache条件が異なるので、34.940→5.619秒を最適化のbuild短縮としない。packageの11.070秒からCargoの丸めbuild秒やtest表示秒を差し引いて精密な実行phaseを作らない。全Rust/root全体wallは未測定。CPU user/sysは並列compilerを含みwallへ足さない。

### 測定から選んだ1caseの変更と保証

本番`WorkdirSession::start_command`→実shell/pipe→`subscribe_command_events`→consumer→terminal/snapshot/collectを通る既存`provider_streams_bounded_command_lifecycle_and_distinct_output`は、`printf ready; ...; sleep 0.2; printf done`でstdoutを2chunk以上にしていた。単独反復は0.216/0.216/0.215秒で、固定200msがこのcaseの支配待機だった。他方`cancellation_kills_command_process_group_descendants`は0.521/0.519秒で、子のmarker非生成を待つ500msの陰性保証を持つため変更しない。timeout試験の仮想時刻化等の既存改善も再提案しない。

producerを`while [ ! -f output-gate ]; do sleep 0.001; done`で待たせ、consumerがstdout prefix **readyを実観測**し、同handleの`command_status == Running`を確認してから、case専有TempDir内のgateを書いて解放する。1ms sleepは完了を推測する固定待機ではなく条件を再確認するpoll間隔。既存5秒command timeout・2秒event timeout・Drop/runnerのprocess group回収を維持する。gateの事前再利用・成功marker cache・他caseとの共有はない。

これにより単なるassert削除ではなく、**完了前の配信を観測しなければproducerが完了できない**同期へ変えた。stdout2chunk以上、stdout/stderr区別・完全値、Startedのhandle/tool_call_id、Terminalのstatus/exit/offset/time、snapshot内容、collect後のsnapshot回収assertは全て残る。製品にtest用APIや環境変数を追加していない。

### 同条件比較・失敗対照・採否の限界

成功buildから実binary bytesを専用target内へcopyしてhash固定し、旧source/新sourceを同じdriver・同じisolation/feature/profile・同時suite1で交互に実行した。copy/hash費用は`execute.seconds`の外側であり、比較の両側に同じ処理を入れた。元の初期driverと改訂driverのouterを混ぜて改善率にしない。

| 対象 | before3回（秒） | after3回（秒） | 判断 |
|---|---|---|---|
| streaming case execute | 0.220557 / 0.221826 / 0.223826 | 0.021459 / 0.022686 / 0.020707 | 約0.20秒/caseの短縮を反復確認。局所中央値約90%減 |
| 同libの通常5shard・逐次driver outer | 1.718 / 1.695 / 1.659 | 1.625 / 1.599 / 1.720 | 安定したtarget全体短縮とはしない。3回目は他shardの変動で悪化 |

最長shardはbefore/afterとも約0.56秒で取消陰性保証を含み不変。root通常並列時のcritical path短縮、全体wall改善率、buildと実行の正味短縮は**未証明**。今回選ぶ最適化は局所の待機置換1件であり、検証済み効果はこのcaseの約0.20秒だけ。T921の主コスト全体を解消したとは扱わない。

失敗対照として、同じfixtureの`ready`出力をgate待機の後へ一時移動した。実provider/consumer/gateはそのままでprefixが配信されない場面を作ると、2秒event timeoutで**0pass/1fail、Rust exit101、execute2.020秒**になった。wrapperは期待101を照合してexit0だが、失敗を通常suite成功へ混ぜない。これはfixtureでprefix非配送を再現した対照であり、製品のbuffering実装自体をmutationした証拠ではない。元のcodeへ完全復元し、hash固定した候補binaryで0.019秒/passを確認、その後の最終package全体もpassした。

途中の最初の編集に余分なcommaがあり、fmt/compileが構文エラーで停止した。古いdriverがその後の3case＋1suite invocationを旧binaryで続行したため、**`stream-gate-1..3`と`workdir-suite-gate-1`は候補成功/比較から除外**した。旧binaryを基点としてコピーした時点では候補compile成功はなく、そのbytes/hashも保持した。構文を直した後に成功compileした実binaryで比較をやり直した。driverをsource/dirty hash一致＋実binary hash検査でfail-closedにし、mutant後に古いartifactを選ぶ実対照もexecute前exit1で拒否できた。これらの誤試行・build failureをbaselineの製品故障や正常test passへ繰り上げない。

### 条件・証拠の再利用・未完

Linux/24CPU/約62GiB、Rust1.99.1/Cargo1.99.0/Deno2.9.8/Node24.22.2。初期load20.15/14.10/12.69→比較末尾2.90/6.34/9.62、host競合は未分離。既存Cargo/schema/npm/OS cache未clear。通常の`prepareTestIsolation/execute`、空wrappers/SCCACHE_DISABLE=1、CARGO_HOME/RUSTUP_HOME通常場所維持、540秒compile/check/package上限・180秒lib実行上限・TERM1s→KILL/close5s。通常rootのbuildはwrapper継承だが今回は比較両側とも空wrapperで、この差を明記する。追加RUSTFLAGS/jobs/特殊profileなし。無監視background/他Workdir/稼働環境操作はない。

一時driverは`target/t921-rust/observe.ts`、hash `d776f3ae35be1d6ad9a5903db1a09f579fc5ae7f1d9e9ae6c00aa1c5b81e9b12`。root cwdで`env -u LD_LIBRARY_PATH deno run --allow-read --allow-write=target --allow-run --allow-env --allow-sys=uid target/t921-rust/observe.ts <build|list|suite|case|package|check> <label> [case名]`。有限compileは540秒、外側Bash上限570秒。比較だけ`baseline-case/baseline-suite`が固定基点ed8aab32のcopyを選ぶ。lib実行cwdはcrates/workdir/CARGO_MANIFEST_DIR同値、cargoはroot。通常再現には上記Cargo command、binaryの`--list --format terse`、本番runnerの`shardRustCommand`を使える。driver/bytes/rawはtargetだけで別clone可用性を保証せず、Gitの正規化210名・全command/env/result/hash/除外理由を一次判断用に保持した。

主要Session参照: `/bash-output/01a2248e-fe60-7e81-85e0-deb487af6d93/{stdout,stderr}`（初compile）、`01a22494-3de0-7d42-9f88-734e9a81c787/{stdout,stderr}`（同driver交互比較）、`01a22494-e336-77b2-97b2-bfc8f014818f/{stdout,stderr}`（期待負例）、`01a22495-66bb-7660-98ba-71a1f00817ac/{stdout,stderr}`（restore/guard/package/check/fmt）。

最終codeから後続reportだけの更新へ上記実測を再利用する。Web/toolのcode/lock/生成元/共有初期化は不変なので、前MR01a22482-aebeの660414d04実測（940/923/26/27 pass）を適用可能な非影響範囲の証拠として参照し、新規再実行とはしない。標準定義は現tools/test.tsの全Rust build/list/shards＋全doctest＋Web/UX/tool。今回の有限選択compile許可は全Rust build/root mainの許可ではなく、**最終候補でも標準全体・workspace root cargo checkは未実行**、E2E/browser/manual、systemd ignoredの実環境、guest/trybuild/製品build等も未実行。選択crate check成功をroot check成功へ付け替えない。

RUST-X1の一部（workdir 8binary/210名）とX3/X4のstreaming/取消・待機比較は増えたが、46通常package全体の全名/保証/phase/主コスト/全体wallは残る。RUST-L/M/J/I/V/R/Pの領域全体は未完、DOC-Xもworkdirの0登録以外は未確認。固定64段階のchecked10/54未完＋24X未完、新ID/分母増分0を維持する。今回codeにはfresh独立reviewが必要であり、旧Web MRの承認は流用しない。

記録検証は新規実行した。追記直前snapshot tree `2249388bdea8413810dac0c0d69f27bda79d8386`でNodeの121相対link/64固定checked10/24X、旧32run64raw/1916名/45+15+1hash・Rust元106行不変、38 invocation/78process/156raw hash・210名/8binary・4除外/期待101・driver hash照合が全exit0（0.050秒/新記録照合0.033秒）。命名CLI634matching/未承認0/stale0がexit0/0.285秒、diff check成功。初回は末尾空行3fileをdiff checkが拒否したため除去して再確認した。通常testの失敗ではない。ログ: `/bash-output/01a2249a-250b-75c1-8e9a-892501a10fac/{stdout,stderr}`（新記録hash照合含む）、`01a2249a-67f5-7d20-89fc-c583769d801b/{stdout,stderr}`（snapshot/修正後diff/命名）。

## RUST-X4：consumer前後の所有DB照合（2026-12-16）

**Serverの重い2件直列で約10.3%短縮。並列4で明瞭な差はなく、標準全体ではむしろ約1.9%長い。** 以下は同一Workdirでの観測で、並列時の負荷を固定できず全体の変化の原因は未確定。固定IDのM/Jの部分証拠であり、Journal・Plugin・migration等を含む問い全体は未完。[意味レビューと採用履歴](develop-integration-bi.md#br以降の対応2026-12-16)とは別集計。

| RUST-X4の判断 | 対象と根拠 |
|---|---|
| 不採用 | [#234のschema template拡張](../t921-catalog-20261216.md)は6件の直列ABBAで58.48→56.96→55.83→55.91秒。順序の影響と区別できず撤回。 |
| 採用済み | 同報告の1 lookup内のopen統合（`b8fb7529c`）。今回はこれをAとし、前回の短縮は足さない。 |
| 今回の局所採用候補 | `c7b70fc10`。1回の同期consumerを囲むlease内でのみ、2回開いていた所有DBの接続を共用。SQLの結果は共用しない。対象は通常の `FeatureDatabase` 経路で特別なrunner指定は不要。 |

### 比較の範囲

前回の段階診断で編集待ちやイベント処理にも所有DBのopenが反復したため、同じServer libのshard 96・103の各selectedNames[9]（2 Subject編集、公開拒否後の復旧）を比較。Aは保存済み `b8fb7529c` binary、Bは `932db9f07` 相当（Aからのdiff SHA256 `3fe9313e6421321b45f8e6f40885773af09c556c20d99d7b713b3660594c0669`、`c7b70fc10` からは台帳のみ）。通常inventoryのtaskを `tools/test.ts` の隔離とexecuteで実行。1 thread、180秒、同じ25ms stdout観測あり。下表はprocess時間（秒）であり、内部段階の推定値ではない。いずれも全名成功。

| 直列順 | 96.9 | 103.9 | 合計 |
|---|---:|---:|---:|
| A1 | 33.533 | 27.459 | 60.992 |
| B1 | 27.329 | 26.027 | 53.356 |
| A2 | 30.930 | 27.678 | 58.608 |
| B2 | 28.222 | 25.725 | 53.947 |

合計平均59.800→53.652秒。別途57/96/56/103各16件を4並列で実行した最長processはABBAで78.310→74.679→73.717→73.682秒。A2とB2はほぼ同じ。重い2件の短縮を64件や全体の短縮とはしない。ローカル証拠は `target/x4.ts`、`target/measure/x4{a,b,sa,sb}{1,2}/` のcases.json・stdoutと `target/x4*.meta`。

### 保証と途中の失敗

- 所有DBに読取transactionを残さず前後でlegacy fence・削除記録・currentかつcompletedの所有記録と実DBを検証。所有DBのpathのdevice/inodeも両側で確認。`consumer_rechecks_owner_receipt_and_catalog_path_after_success` は操作中の別接続からのcurrent解除と所有DB置換を各々 `OutcomeUnknown` と照合。既存の削除fence、明示guard、別process競合も維持。任意の外部改変に対する原子的なpath固定を主張しない。
- `cargo test -p feature-storage` 初回57成功・1失敗（`explicit_guard_pins_short_decision_without_holding_connection_or_sqlite_transaction` の解放直後にWouldBlock）。`target/x4lock.c` でfork後exec前の子がCLOEXEC付きlockを一時保持できることを実証。当該失敗の直接因果は未確定。別試験の子のspawn区間とこの即時解放試験だけを相互排他にした後58成功。親子の競合自体は直列化しない。
- B通常実行では `expired_external_provider_recovers_same_cleanup_after_durable_release` の再接続がUnknown。自動切断通知で「モデル呼出しなし」を仮定したfixtureがpanic。A単独の `--nocapture` でも内部panicを再現（テスト自体は成功。Unknownまでの再現ではない）。`e92ba4235` で期限切れのときだけ1回応答し、当該aliasの切断文言が1件届くことを再接続前に検証。実Runtime・解放・再接続判定は維持。単独9.818秒成功、通常でも成功。根拠は `target/x4full.err` と `target/measure/diagx4{notify,fixed}/`。

### 通常実行

Linux、rustc 1.99.1、Deno 2.9.8、既定features、通常cache、offline、wrapper/incrementalなし、dev/test debug=0、test strip=symbols、Cargo jobs8。`env -u LD_LIBRARY_PATH deno task test`、12枠。各行は `target/normal-tests/2026-12-16T...` のUTC開始とsummary.json（秒）。Aは#235の再利用、B・修正後は新規。B準備 `cargo test --workspace --exclude yoi-e2e --no-run --message-format=json` 416.681秒、修正時の同 `--lib` 準備335.547秒は別枠。再compileの費用を含めた正味短縮も確認できない。

| source / 開始 | build | 列挙 | doc準備 | 実行 | wall | 成功/失敗 |
|---|---:|---:|---:|---:|---:|---:|
| A 04:56:26 | 0.860 | 0.714 | 0.755 | 760.898 | 763.295 | 434/0 |
| B 06:16:11 | 0.593 | 0.853 | 186.876 | 788.968 | 977.368 | 433/1 |
| `e92ba4235` 06:40:35 | 1.275 | 0.813 | 0.815 | 774.466 | 777.446 | 434/0 |

最後の2行は同一選択。Aの全名に上記所有DB負例1件だけを追加。修正後はRust 140 binary・429 shard（8864成功、0失敗、58 ignored）、doc 13成功・21 ignored、Web unit/component・UX unit・tools unit成功。列挙と選択、実行ログ、inventoryRefを照合、欠落・重複・timeout・取消なし。明示E2Eは対象外。Rust延べ9130.9秒中Server lib 154本が7999.1秒（Aは7830.4秒）。並行分を含みwallではない。中でも57は99.858秒。1回の接続再利用だけではこの並列時の支配コストは残る。
