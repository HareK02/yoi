# Rust / doctest: 所属・保証・未把握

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
