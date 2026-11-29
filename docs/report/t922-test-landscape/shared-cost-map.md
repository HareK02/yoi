# T-921: 共有build・生成・runnerコストの独立読取

これは90分限定区間のE/Gについて、既知の8 B-Gを実ソースへ接続した分析記録である。現行仕様の別冊、実行成功台帳、依存schedulerではない。**今回の到達は読取・分類と本ファイルの記録だけで、新測定・最適化・性能比較ではない。**

## 証拠の境界

- [初回索引](README.md)、[build/runner](build-runner.md)、[Web/UX](web.md)、[Rust/doctest](rust.md)、[E2E](e2e.md)、[evidence](evidence.md)を実読した。規則はroot `AGENTS.md`、`docs/README.md`、`docs/development/{validation,work-items}.md`を参照した。
- 歴史的基点はevidence記載のcommit `2b911594178df147b228dc158b8e297cdc445605` / tree `52bbaf1d6cb22c692baad71dac3c19f95a8ad04d`。以下のpath・行・symbolは今回の`main` attachmentで読んだソースの位置である。Git commandによる現在HEAD/tree・dirty・基点との差分照合は未実施で、この読取をそのcommitでの新実行とは呼ばない。
- 再利用は[evidence.mdのE-T1](evidence.md)と[tools-observed.tsv](inventory/tools-observed.tsv)のrunner22＋命名tool5＝27成功、command wall 8.483秒、Deno表示7秒。元commandは2ファイルの`deno test`（`--parallel`なし）、90秒外側上限、期待された子timeoutは負例成功でありsuite timeoutではない。本区間はTSVと対応ソースを読んだが、`target/t922/*`はこのattachmentには見つからず、元raw logは再読できていない。保存された集計の再利用と一次logの再確認を区別する。
- command権限はなく、trybuild、guest、Chromium、Cargo/Web build、root runner、命名検査、`git diff --check`は今回**起動していない**。文書以外の製品/test/lock/features/generatedは変更しない。親が別途行う通常JS 3 suite測定の結果・所要時間はここへ先取りしない。
- 固定24問い・64段階IDの変更/削除、新X追加、完了チェックの更新はない。下表は既存IDへの読取根拠の補足で、L/M/J/Vの完了宣言ではない。
- 主Coderの統合時確認: 専用mainはsource `252410eae17bfa165d0710492da0adac6a7d0f24` / tree `6018d16e1f48d5c088bcd1ee8c9e2da07b30be93`。このsourceは初回基点へreport19filesを追加しただけで、下記製品構造は不変。[通常JS追観測](js-observation.md)だけは別途新規実行し、schema/asset hash・component/UXの実名と失敗を保存した。本ファイルの未実行表現はE/Gの内部build/実root/bridge/browserの範囲である。

## caller → 共有コスト → terminal result

```text
root deno task test (deno.json:3 → tools/test.ts::main)
  isolation/output準備 → metadata [execute; 通常隔離]
  → B-G01 Cargo --no-run [compile preparationだけ compilerCache=inherit]
      └ B-G02 build.rs / prompt・profile依存検証
  → artifacts(profile.test && executable)をpathでdistinct → crate cwdで全binary --list
  → inventory.json (complete/selectedCases/discoveredCases/binaryIndex/shardIndex)
      ├ discovery不完全: tasks=[]、通常suite全体を開始しない
      └ complete: top-level mapConcurrent(jobs)
          ├ Rust process/shard → B-G03/B-G04/B-G05 の内部Cargo・encode・invoke
          │                     + process単位DB/guest OnceLock
          ├ rust/doctests → rustdoc内部compile/実行
          ├ web/unit → B-G06 profile schema Cargo example → Deno/Wasm既存生成物
          ├ web/component → Vitest (DOM。Chromiumとは別)
          ├ web-ux/unit → UX tool tests
          └ tools/unit → runner helper実子試験22 + 命名helper5
  → per-command stdout/stderr/result.json → main finallyのsummary.json

通常rootの外:
  B-G06 明示generator --check / native↔Wasm比較
  B-G07 明示E2E → 製品provider内部build → 実Server/Runtime/API/DB
  B-G08 raw Wasm adapter / WIP解決検査 / Nix・Docker包装
  UX明示browser → build-once assets → 各独立HTTP/WS/browser (原則synthetic)
  Web backend-contract → Rust実router/Runtime/store応答log → TS production caller/decoder
```

根拠は`tools/test.ts:63–189, 622–664, 698–923`。package数/target定義数を実binary数に変換しない。実artifactと完全listは本区間で取得していない。ignored名は保持されるが、listにignored属性がないため、selected namesを実行body数にしない。

## 8既知B-Gの具体化（BUILD-X2 / BUILD-X3 / RUNNER-X3 / TOOL-X1・X2へ接続）

| 既知ID・主な保証の所属 | 読み取った入力 → 出力 → 検査/結果 | 共有単位・費用の帰属と未確認 |
|---|---|---|
| B-G01 外側通常Rust / R-G全域 | `tools/test.ts::rustBuildCommand:622`は`cargo test --workspace --exclude yoi-e2e --no-run --message-format=json`。成功後`rustTestCommands`が`compiler-artifact/profile.test/executable`だけ採用、executableでdistinctしmanifestの親をcwdにする。空artifact/不明packageは拒否 | `buildSeconds`は外側Cargoだけ。compile/link、lock待ち、wrapper/hit率は未分離。B-G03～05を実行した時間ではない。binary sizeは順序hintで選択条件ではない |
| B-G02 build.rs / R-G01・実行資源 | `crates/worker/build.rs:1–3`は`resources/prompts`のrerun宣言。`crates/worker-runtime/build.rs:5–30`は本番`src/profile_archive.rs`を共有し、`manifest::builtin_profile_catalog_snapshot → ProfileSourceArchive::build → verify → resolve_profile`で全entrypointを検査 | 別test suiteでなくB-G01等を呼ぶCargo内の費用。runtime側rerun対象はprofiles/builtin-source/lib.rs/profile_archive.rs。ここで新しい生成ファイルを出すとは読めない。build成功とruntimeでの使用・認可成功は別 |
| B-G03 compile-fail/rename / R-G02 | `crates/agen/tests/compile_fail.rs:1–6`の`compile_fail_state_constraints`は`locked_register_tool.rs`と`tool_server_handle_register_tool.rs`を`.stderr`と照合。`crates/api-macros/tests/compile_fail.rs:1–5`の`invalid_api_declarations_have_stable_diagnostics`は`tests/ui/*.rs`（読取時34入力/34 stderr）。`renamed_dependency.rs:31–99`はfresh consumerに`yoi-api = { package="api-macros", path=... }`を書き、公開macro展開を`cargo check --quiet --offline`で検査 | renameはcurrent_exeのprofile dir配下`compile-tests/api-macros-renamed`を`CARGO_TARGET_DIR`へ指定し、外側target lockを避ける。fresh sourceは毎回checkし、成功markerはない。trybuildの有効target-dir/argv/compile回数/時間は未観測。test関数2件を入力36件の実成功へ読み替えない |
| B-G04 PDK template / R-G07 | `crates/plugin-pdk/tests/template.rs:12–175`。resourcesの`rust-component-tool`/`rust-component-https`を`target/sdk/build-*`へcopy（target/Cargo.lock除外、PDK pathだけ置換）。`cargo build --release --offline --target wasm32-unknown-unknown --target-dir target/sdk/guest --manifest-path <copy>/Cargo.toml` → core Wasm → ComponentEncoder(validate) → wasmparser validate/decode → imports/exports/invoke一致。別caseでWIT copy/manifest versionsも照合 | 両templateは同じ`target/sdk/guest`を使いCargo lock/再利用候補、fixtureは別。`target/sdk/logs/<template>.*.log`と`fixtures/<template>/plugin.component.wasm`を書き出す。OnceLockなし。**guest instantiate/HTTPS Hostは実行しないsuite**。std/cached deps/LLD、lock待ち、実wallは未確認 |
| B-G05 Wasmtime guest / R-G07 | `crates/plugin-runtime/tests/executor.rs::guest:59–93`は`tests/guest/Cargo.toml` → `target/plugin-executor-guest/.../executor_test_guest.wasm`。`service_component.rs::component:22–68`は`tests/service-guest/Cargo.toml` → `target/plugin-service-fixture/guest/.../service_test_guest.wasm`。`ticket_component.rs::component:22–63`は`tests/ticket-guest/Cargo.toml` → `target/t795-contracts/guest/.../ticket_test_guest.wasm`。3つとも`cargo build --locked --offline --release --target wasm32-unknown-unknown --manifest-path ... --target-dir ...`、component encode/validate → package → 本番Executor compile/invoke | 3種類別target-dir、各process内`OnceLock<Vec<u8>>`。serviceはbuild stderr/componentを親dirへ、ticketは`ticket-tool.component.wasm`を保存。executorのPURE/HTTPSは別のchecked-in bytesをincludeするため、全caseがguest buildを呼ぶとは限らない。OwnerHost/TestHostのstorage/networkは決定的代替で、本番現在認可/DB durabilityはServer側。guest build、Wasmtime compile、invoke/取消/receiptは別phaseで未測定 |
| B-G06 Web/契約生成 / R-G01 | 次節の生成元→出力→check表。通常Web unit先頭だけは`manifest/examples/profile_authoring_schema.rs`をCargo runし、`target/profile-authoring-schema.dcdl`へstdout redirectしてからDeno testへ進む。他の全generatorを通常rootが一括再生成する実装ではない | schema生成Cargo時間は`web/unit`とroot executionの**内数**。読み込めたchecked-in Wasm/TSが現Rustから再生成済みとは限らない。生成前後dirty/byte一致は未確認。API/Protocol/permission/errorの保証と実Backend authorityを混ぜない |
| B-G07 E2E内部製品 / R-G08ほか | `tests/e2e/src/worker_environment.rs:58–164`は`YOI_E2E_{BIN,SERVER_BIN,RUNTIME_BIN}`のうち1つでも未供給なら、1 Cargo invocationでyoi/yoi-server/yoi-runtimeの3製品をbuild、`target/e2e-products/<debugまたはrelease>`へ出力。`tests/e2e/src/lib.rs:1591–1705`はTUI用yoiを`--features e2e-test`付きで`target/e2e-tui-products`へ別build | provider情報は各processの`OnceLock<Result<...>>`（失敗情報も保持）。全overrideと部分overrideは同条件でない。test-support targetと製品targetを分離しfeature統合を避ける。通常rootはpackageごと除外し、E2E build/認証/DB/startup/回収時間を通常Rustへ足さない。fresh鍵/DB/ports/fixture供給の実接続は[e2e.md](e2e.md)の未完へ残る |
| B-G08 cross-target/包装 / R-G04・R-G08 | `crates/content-history/examples/wasm_parity.rs`のraw exports → `tests/wasm_parity.ts:7–33`がno host imports、`fixtures/v1.tsv`のdigest wordsと範囲外sentinelを検査。nativeは`tests/contracts.rs::version_one_vectors_freeze_bytes_hashes_and_parity_words:38`。`scripts/verify-wip-dependencies.mjs`はrustc host→`cargo metadata --locked --offline --format-version=1 --filter-platform <host>`→4 WIP package/version/source/単一解決assert | raw WasmのbuildとDeno実行は別。native純粋モデルは実transaction/CAS/認可を保証しない。`flake.nix:48 checks.default=yoi`、`package.nix:95–139`は製品build、`doCheck=false`、install smoke。`docker.nix`のWeb assetsもbuildで通常suiteではない。包装/CI成功は未確認 |

B-G03の34入力は`crates/api-macros/tests/ui/`の次のstem（各`.rs`/`.stderr`が存在）で固定して読んだ。glob一致を実trybuild成功数とは呼ばない。

```text
anonymous_body, client_hook_requires_reqwest, duplicate_operation_id,
duplicate_response_header, duplicate_route, duplicate_websocket_path_parameter,
duplicate_websocket_route, invalid_binary_method, invalid_binary_type,
invalid_error_media, invalid_error_status, invalid_method_body,
invalid_response_header, invalid_success_status, invalid_websocket_alternate_status,
invalid_websocket_binary_body, invalid_websocket_body, invalid_websocket_frame,
invalid_websocket_method, invalid_websocket_response, invalid_websocket_response_body,
marker_collision, missing_websocket_frame, mixed_request_bodies,
multiple_binary_bodies, multiple_bodies, not_modified_body,
operation_hook_invalid_combinations, path_mismatch, private_body,
undeclared_response_status, unsupported_wire_kind, websocket_path_mismatch,
websocket_unused_path_parameter
```

入力名は`*.rs`のGlob結果と読み合わせ、同名`.stderr`の存在も照合した。これはファイル集合の確認で、各入力の本番診断・実compile結果を読み切った意味ではない。

## BUILD-X3: 生成元 → 出力 → checkの配線

以下は今回辿った契約生成の辺である。**checkの定義/検査caseの存在と、今回の実行成功は別**。`web/workspace/src/lib/generated/README.md`と各header、Rust example本体を起点にした。`generated/`と書く箇所は`web/workspace/src/lib/generated/`。

| 生成元・入口 | 出力/消費側 | 一致検査・通常/明示の境界 |
|---|---|---|
| `server-api::canonical_openapi_document` / `crates/server-api/examples/export_openapi.rs:5–49` | `openapi/server-api.json` → bounded TS generator入力 | `cargo run -p server-api --example export_openapi -- --check`。通常libの`openapi_artifact_tests::canonical_openapi_artifact_is_current`もbyte比較（`src/lib.rs:15664–15679`）。OpenAPI文書比較と実HTTP認証は別 |
| `server-api/src/repository_openapi_typescript.rs` / `generate_repository_openapi_types`, `generate_workdir_api_types`, `generate_runtime_api_types`, `generate_worker_launch_api_types`, `generate_companion_api_types`, `generate_ticket_api_types` examples | OpenAPI → `generated/{repository-api,workdir-api,runtime-api,worker-launch-api,companion-api,ticket-api}.ts`、domain限定schema closure/operation検査 | 各exampleは`--check`でsaved bytesを比較、write側はtmp→rename。Web taskにはrepository/ticketのgenerate/checkを明示。lib内`checked_in_{ticket_browser,runtime,repository}_typescript_is_current`は確認、残る全出力のnormal test配線はここで網羅確認していない |
| `server-api --features typescript`のDTO emitter examples（auth/drive/memory/plugin/repository-access/skill/subject-body/legacy）、`subjektiv-api --features typescript --example generate_chat_api_types` | headersに従い`generated/{auth-api,drive-api,memory-api,plugin-api,repository-access-api,skill-api,subject-body-api,legacy-server-api,chat-api}.ts` | これらはstdout生成（legacy headerは`deno fmt -`も指定）、bounded generatorの`--check`と同一視しない。全てのbyte-drift test/通常feature到達は未監査。chatのheaderはsubjektiv-apiを指し、同名server-api exampleを自動で代用しない |
| `server-api::configuration_adoption::configuration_typescript` / `generate_configuration_adoption_types`（typescript feature）、`generate_configuration_adoption_openapi` | `generated/configuration-adoption.generated.ts`、OpenAPI exampleは`configuration_contract_openapi()?.to_json()`をstdoutへ出す（保存先はcaller次第） | TS/OpenAPI exampleともstdoutで、TS featureなしはexit2。TS/別OpenAPI双方の保存先・normal drift検査・配線は未確認。型生成だけで保存時のwhole-tree CASを保証しない |
| `protocol::typescript` / `cargo run -p protocol --features typescript --example generate_typescript -- --check` | `generated/protocol.ts`, `protocol-validator.ts`, `error-contract.ts`、`openapi/{failure,problem-details}.schema.json` | exampleは全出力をread/compareする。`typescript::tests::{shared_failure_artifacts_are_current,generated_protocol_types_are_current,generated_protocol_validator_is_current_and_strict}`（`src/typescript.rs:682–717`）も比較。ただしmoduleはtypescript feature gate、protocol defaultはstreamだけ。root通常commandに明示featureはなく、実artifactのfeature到達を未確認。Webのvalidator testはchecked-in validatorと埋込Rust fixturesを使い、生成元の最新性checkを代替しない |
| `feature-permissions::typescript()` / `examples/generate_typescript.rs`。別の`server-api/examples/generate_feature_permissions_openapi.rs`は`permission_contract_openapi()?.to_json()`をstdout生成 | `generated/feature-permissions.generated.ts`、shared fixtures `tests/fixtures/{assignment,catalog}.{json,toml}`。OpenAPI stdoutの保存先/consumerは未確認 | `tests/generated_contract.rs::checked_in_web_contract_matches_the_payload_free_rust_types`がbyte比較。`wire_contract.rs`は本番SerdeでJSON/TOML/unknown payload・owner拒否を検査。Web `feature-permissions.test.ts`は同じJSONのtag/full keys/children保持だけ。fixturesをこのexampleが生成するわけではない。current認可/Host接続は別 |
| `crates/workspace-server/examples/generate_domain_failure_types.rs::generate`（domain cause schemas / FailureCause identity） | `generated/domain-failures.ts` | 同example `-- --check`（239–253行）が比較。型/decoderの受信拒否と本番domain operationの失敗処理は別。normal rootがこのexampleを呼ぶ配線は確認できない |
| `manifest::profile_authoring_schema_source` / `examples/profile_authoring_schema.rs` | `target/profile-authoring-schema.dcdl` → Web `wasm-parity.test.ts:617–668`でschema compose/evaluate | `web/workspace/deno.json:generate:profile-schema`は毎回Cargo runしredirect（事前truncateを含む）、`test`が成功時だけDenoへ進む。`generated WASM authors value-based Profiles using the Backend schema without materializing authoring fields`はschemaと生成済みWasmを検査するが、Wasm再build/checkではない |
| `config-source`共通実装 / `config-source-wasm` release wasm32 build → wasm-bindgen CLI 0.2.117（`crates/config-source/README.md:17–33`） | `web/workspace/src/lib/workspace/config-source/generated/config_source_wasm{.js,.d.ts,_bg.wasm,_bg.wasm.d.ts}` | 通常Webのwasm-parityはsaved Wasmを起動。native `unicode_parity` stdout → `test/config-source/unicode-native-parity.ts`は別明示runでevaluation/diagnostics/analysis/formatterを比較。shared `resources/config-schema/unicode-values.json`。再生成byte比較・CLI/std/lld前提・current source一致は本区間未確認 |
| canonical WIT `resources/plugin/wit` → templateのWIT copies / guest Component | B-G04のtemplate二種とB-G05。core → encoded component → WIT imports/exports | `template_wit_copies_match_the_versioned_contract`と実build/encode検査は別case。checked-in executor PURE/HTTPS bytesと今回生成物のbyte同一性を確認したとはしない |
| content-history純粋objects / `examples/wasm_parity.rs` | nativeとraw Wasmが同じ`tests/common`、golden `tests/fixtures/v1.tsv`を消費 | B-G08のnative testとDeno adapterを両方区別。native成功だけをWasm成功、両方成功だけを永続化成功にしない |
| `error-contract/src/test_support.rs`のshared `subject-denied.json` / `workdir-in-use.json` | Rust fixture consumerとWeb `src/lib/workspace/failure/receive.test.ts:24–60`（同じ2 JSONをread） | executable examplesは本番認可の代替ではないとmodule冒頭に明記。golden全件の生成責任/差分検査、domain-failuresとの全対応は未監査。fixture存在を自動再生成・全域一致の証拠にしない |

未配線は「入口がない」と「本区間で見つけ切れない」を分ける。通常mainの明示tasksには上記全generatorのcheck、unicode native比較、raw Wasm adapter、backend-contract task、WIP検査は含まれない。一方、通常Rustの一部lib/integration testがbyte比較を持つため、全生成物を一律に未検査とも呼べない。未確認のfeature統合・残りgolden・全generatorの出力/consumer閉包はBUILD-X3に残す。

## process単位共有、shard、target-lockとwrapper境界

**共有できるのは資産/初期化であり成功結果ではない。** `tools/test.ts::shardRustCommand:63–108`はServer16、worker/worker-runtime36予算・1 thread、その他72名以下は無分割、それより大きければ36予算のround-robin exact名・2 threads。実listを取らない本区間では、guest/DBを何processが初期化するかは確定できない。

| 資源 | 実際の共有境界 | 測定上の注意 |
|---|---|---|
| B-G05 guest OnceLock | 成功した初期化でbytesを保持するのは当該test binaryの当該process内だけ。別integration binary/runner shardでは別static。panic前の初期化を成功cacheと数えない | Cargo artifactsがwarmでも各processのCargo起動・lock待ち・component encodeは起こり得る。初期化呼出しprocess数/時間を実名に結び付けて測る必要がある |
| B-G04/05 target-dir | B-G04二種は同一sdk/guest、B-G05三種は別dir。同一dirを使う複数processはCargoのlock対象となり得る（実wait未測定） | 外側targetからの分離はdeadlock回避/成果物分離で、競合が全て消えた証拠でない。target cleanupや共有cache操作なし |
| Server空schema | `crates/workspace-server/src/store_test_support.rs:47–75`の`OnceLock<Mutex<Option<Connection>>>`はprocessごと。`prepare_connection`したschemaをlock下で各DBへ`Backup`、lock解放後case実行 | schema準備とDB copyを分離する。独立DB/PRAGMA/executorを保持し、既存DBは`open_for_test`へ戻す。shard数増加は初期化反復を増やし得るが現在費用は未測定。T920の世代削減へ帰属させない |
| B-G07 binary provider | 2系統のOnceLockは別でprocessローカル。provider JSONも固定pathに保存 | process横断一度限りのbuildと主張しない。製品hash/source/features/overrideを確認し、他Workdirのbinaryを借りない |
| UX assets | `browser-tests/run.ts:3–31`は一invocationでproduction build一度→子Denoへ`WEB_UX_BUILD_ROOT`。`production_build.ts:5–34`はmodule内MapのPromiseをworkspaceRootごとに保持し、overrideなしならbuild、ありならindex.html確認 | case HTTP/WS/browser状態は独立。Mapは別processへ共有されない。`deferred_navigation_test.ts:7–43`はfixed staticRootを直接使いbuildもoverride helperも使わない。全scriptがhelper経由とはしない |

wrapperの根拠は`.cargo/config.toml:1–9`、`tools/kache.toml`、`tools/test.ts::prepareTestIsolation:527–619`、`rustBuildCommand:622–636`。Cargo設定上はkache/local-only/自動GC・共有・seed・scheduler off。ただしE-T1時点の環境はsccache（[evidence](evidence.md):9）で、configの存在から実cache hitを推論しない。

- 通常`wrapCommand`は毎回fresh namespaceを作りHOME/YOI/Git/proxyを隔離、`RUSTC_WRAPPER=""`, `RUSTC_WORKSPACE_WRAPPER=""`, `SCCACHE_DISABLE=1`を設定する。`CARGO_HOME`/`RUSTUP_HOME`は発見用に保持する。TMPは`target/t`共用rootの下でtempfileがunique resourceを所有し、全namespace完全別TMP rootとはいわない。
- **外側Rust buildだけ**`compilerCache:"inherit"`でHOME/2 wrappers/SCCACHE_DISABLEをcaller値（未設定も含む）へ戻す。YOI/Git隔離は保持。metadata、--list、doctest、Rust shardからの内部Cargo、Web unitのschema生成はこのmarkerを持たない。同じdeno invocation内でもcompile preparationと内部compileは同cache条件ではない。
- E-T1の`compile preparation inherits explicit or absent compiler caches without changing test isolation`（`tools/test.test.ts:55–137`）はDeno evalでfake wrapper環境を照合し、kache/SCCache実compileを行わない。`CARGO_BUILD_RUSTC_WRAPPER`保持もassertするが、その値をCargoが実際に選ぶ優先順位/hit率はこの試験では未実証。`execute`はprocess.envにtask.envを重ねてspawnする。

## root報告のphase包含と二重計上

**root wallにdiscoveryやsuite wallを加算しない。** `tools/test.ts:724–919`から読める集計は次の通り。記号はこの式の説明用で、固定段階IDや新測定欄ではない。

```text
invocation wall = 起動/隔離/output準備 + metadata + 外側build
                + build後全区間 + 最終summary保存等の残余
build後全区間 = artifact parse/stat/sort + discovery + suite並列実行 + 報告等
summary.executionSeconds = executionStart(外側build成功直後) → finally時点
summary.discoverySeconds ⊂ executionSeconds
web/unit秒 ⊃ profile schema Cargo + Deno起動/typecheck + test/Wasm
Rust shard秒 ⊃ 内部Cargo/guest + DB準備 + test + wait + cleanup
並列suite秒の総和 ≠ executionSeconds ≠ invocation wall
```

- `buildSeconds`は`execute`のbuild区間、metadataは`preparation`の別result。isolation準備/最終summary書込みは全invocation stopwatchが必要。`executionSeconds`にlistが入るので、`build + discovery + execution`を「全体」とするとdiscoveryを二重に足す。
- B-G02はCargo内、B-G03～05はshard内、B-G06 schemaはWeb unit内。横断BUILD分類へ再掲しても、通常suiteのwallへ追加しない。backend-contractで通常Rustにも属するcaseを再実行した時は別invocationとして記録し、distinct case数へ二度加算しない。
- 各`execute.seconds`はlog open前の開始からcleanup/log closeまで。namespace wrapはその外、per-command result JSONの書込みも`seconds`算出後（264–442行）。root discovery/suite wallにはそれらが含まれ得る。子Deno表示7秒と外側8.483秒の差を全てtypecheck費用と断定できない。
- `summary.results`はsuite/processのterminal resultであり、全test caseのpass/ignored数ではない。execution中の通常非zero/timeoutはroot全体exit1、取消は130/143。子resultのtimeout124をrootの常時exit124と説明しない。metadata/buildの非zeroはそのcodeを保持する経路がある。

## RUNNER-X3 / TOOL-X1・X2: 到達済と未把握

**27成功が接続するのはproduction helperと有限な実子fixtureまでであり、root main全工程の回収/partial/transportではない。**

| 対象 | 読取と再利用できる到達 | 未把握・成功へ変換しないこと |
|---|---|---|
| execute成功/非zero/spawn failure | E-T1実名と`tools/test.test.ts:665–827`。`tools/test.ts:233–443`はdetached Linux group、live stdout/stderr、per-command JSONにcode/signal/timedOut/cancelled/error | log file open前後の例外・disk full等で全recordが必ず残る実証はない。node closeによる直接child reapと子孫の親/OS reapは別 |
| group timeout/KILL | E-T1の4秒grandchild timeout、2秒TERM非応答→KILL/直接child reap。通常executeはTERM→1秒後KILL→close/drain最大5秒、cleanup deadline超過はerror | fixtureのgraceは500ms/100msで通常defaultと異なる。setsid逃走は契約外。SIGKILLでroot自身が消える、transportが先に切れる、outer timeoutがgroupをどう扱うかは未確認 |
| 親取消とqueue | E-T1のSIGINT/SIGTERMは`tools/test.test.ts:948–1021`の実親fixture→helper handler/execute/mapConcurrent、active group/PID消滅、queued nonspawn、130/143、cancel結果3件を確認 | 親fixtureは`runner-parent`分岐（1094行～）で**`cancel-summary.json`**を保存する。`tools/test.ts::main`の`summary.json`/preparation/discoveryを通る試験ではない。rootのmetadata/build/discovery/execution各phaseの取消を実証したとはしない |
| discovery fail/partial | E-T1は実fixture listingとunknown/nonzero拒否。`discoverRustCommands`はbinariesごとerror、complete=falseならselectedCases=null、discoveredCasesは部分値、tasks=[]、inventory保存 | 全artifactとの突合、ignored、real compile/list失敗、取消時全queueの未到達照合はRUNNER-X1/X3に残る。callback例外時mapConcurrentはactiveをdrainするが全queued結果の保存は別問題 |
| root partial保存 | main catchはfailed/error、finallyでsummaryを書く。executeは完了ごとJSON、discoveryは終了時inventory、main summaryはfinallyで一度（`tools/test.ts:698–919`） | crash/SIGKILL/OOM/outer kill/summary write failure時、途中stdout/stderrと完了済resultだけが残り得る。途中summaryが常時checkpoint保存されるとは読めない。JSON不存在/穴を成功扱いしない |
| TOOL-X1の費用 | E-T1はwall8.483秒/表示7秒、22＋5成功。重い表示は意図した4秒/2秒の負例。helper testsのenv/list/spawn/PID検証は保証を持つ | typecheck/起動/各file/helper/子待ち/検査/回収の専用phase stopwatchなし。表示時間を足して全体wallにしない。timeout/KILL負例の短縮・削除を高速化とはしない。親のJS 3 suiteとは別 |
| TOOL-X2の命名検査 | `tools/check-state-contract-names.ts:85–132`は`git ls-files --cached --others --exclude-standard -z`のdistinct/sorted pathsを読み、binaryもdecodeして検査、path/hash/count付き分類済例外と突合しunexpected/staleでexit1。E-T1の5件はhelper試験。全repo CLIの旧成功はE-V1/E-V2の別証拠 | `tools/unit`はCLI全repo走査自体を呼ばない。今回追加文書の全repo命名検査は未実行。新例外追加で通したわけではない |
| TOOL-X2のWIP/systemd/CI | WIPはB-G08、systemdはroot task `test:workdir:systemd`がworkdir(http-client)の`systemd_scope -- --ignored`→tools integration `systemd:: -- --ignored`を選ぶ。実認可/cgroup等は前提診断が必要 | root通常taskの一部ではない。`.github/**`は見つからず、`**/*.{yml,yaml}`はcompose.yamlだけ。検索した設定/scriptにWIP/命名CLIを実CIへ繋ぐ定義は見つからない。ただし外部CI設定の不在/不実行までは断定せず、未配線または未取得として残す。Nix checks.defaultで代替しない |

T898が所有する600秒超の実行・観測・取消経路は、配置/利用可能性とsource統合を別証拠にする。本区間はその動作・outer timeout・partial result transportを試していない。依存Ticketを新たなschedulerや全ての短い実験のgateにしない。

## WEB-X3 / UX-X2・X3: 代表callerとBackendの境界

**受信ロジック、実Backend接続、synthetic shell、目視を別分類にした。既存scriptの存在はUI操作E2E採用ではない。**

| 境界・代表ソース | 実際に検査するもの（本区間は読取のみ） | 代替できない接続/未確認 |
|---|---|---|
| Web unit: `src/lib/workspace/protocol-validator.test.ts`、`feature-permissions.test.ts` | generated validatorへのcurrent exact frame/unknown形状拒否、shared permission wireのtag/children保持。入力表は低層に置ける | 実WS admission/署名/current owner/storeを起動しない。401認証、403現在認可、stale/CAS、response loss、unknown拒否を同じ保証に畳まない |
| Worker startup: `web/workspace/test/worker-startup-backend-contract.ts:13–110` → production `submitWorkerLaunch` / decoder / notice / reconciliation gating | captured HTTPをResponseへ通しdenial409/response_loss502の両方、保存観測を要求。通常unit内の`.test.ts`2件はsynthetic markerでbridge自身の負例を検査 | 実接続taskは別の`test:worker:backend-contract`。Rust `session_registration_connected_tests.rs::{browser_http_session_record_denial_retains_subject_cause_and_saved_resources:669,browser_http_committed_registration_response_loss_stays_unknown_without_reexecution:750}`はBrowser認証/preflight→実Runtime→署名callback→DB/metadata再読まで接続し、callback1回/model0回をassert。合成marker成功でその接続を代替しない |
| Journal: `test/journal-backend-contract.ts:1–64` → production `loadJournal` | 実router/store由来markerの7 actionをTS production endpoint/POST body/parserへ通す（case数7という意味でない） | `test:journal:backend-contract`がRust `subjektiv_journal_browser_tests::journal_browser_web_contract_serializes_saved_router_responses:710`のlogを供給。隣の`journal_browser_cookie_read_post_retains_origin_check_for_non_owner_reader:761`は実Cookie/Origin/403→200を別に検査。bridge単体から全認可/全Journal保証を主張しない |
| UX synthetic browser: `browser-tests/run.ts`, `production_build.ts`, 代表`deferred_navigation_test.ts:7–43,63–120` | build-once資産＋synthetic loopback API、実shell/ブラウザnavigation/response gate、各owned fixture/browserをfinallyで回収 | 本番Backend認証/Worker実行は代替。run.tsのbuild秒表示はsuite内数で、caseごとのfixture/readiness/Chromium/teardown実時間は未取得。`src/processes.ts::stopOwnedProcesses:220–259`はPID tree TERM/KILL方式でroot runnerのdetached group方式とは別。全回収wallの有限性を今回実証していない |
| 実Backend auth browser: `tests/e2e/tests/auth_passkeys/{browser_sessions,native_migration}.rs` | 実Server/DB/production shell/Chromium cookie jar、WebAuthn/CTAP2 migration。ignoredでassets/Deno/Chromiumを明示要求し、WorkerE2eEnvironmentが所有 | synthetic HTTPでは認証/Origin/Cookie/保存は代替不可。ただしこれは既存のUI/browserを含む明示E2Eの分類であり、本件の採用/実行ではない。今後残すServer/Runtime API/protocol保証とbrowser固有保証の分離判断が必要（E2E-X2とも接続） |
| 目視支援: 代表`tools/web-ux/browser-tests/chat_ui_review.ts:1–64` | production Web＋synthetic HTTP/WS、assert/captureを持ち、`visualVerdict:"UNREVIEWED"`を初期値にする | `review`という名前でも全てassertなしとはしない。画像生成/HTTP成功と人が代表状態を見た判断は別。今回は描画変更/撮影/画像閲覧なし。全review scriptの目視保証監査は未完 |

実Backendの代表2経路を読めたが、Web全APIの認証/認可/CAS/unknown/response-loss全対照やUI上位重複削減の判断は未完。Backend contractのRust caseは通常Rustにも属し得るので、新しいsuite/caseを重複加算しない。T921ではUI操作シナリオE2Eを採用せず、必要接続はAPI/protocol等で検証する。既存browserの棚卸し/分類と廃止・代替の実装/速度効果は別である。

## 残る問いと次の有限実験（全て未実行）

次表は既存Xへの具体的な実験案であって、新X/管理状態/依存順を作らない。親のJS測定と同じhostで重いbuildを混在させた性能比較はしない。

| 既存ID | 次に一度で返せる有限枠と証拠 | 未完の判断 |
|---|---|---|
| BUILD-X2 | 前提診断を先に固定（wasm std/lld/offline deps、Cargo/version、wrappers、profile、専用target）。1回の最大1800秒build枠内で代表B-G03 renameとB-G05 guest 1 targetを選び、Cargo起動/lock待ち/encode/Wasmtime compile/invokeを別記。既存listが得られれば同じguestを呼ぶprocess/shard数とcold/warmを照合。上限時は打ち切り・未到達を返し短い反復buildをしない | 実入力34＋2のcompile結果、全guest/templateの費用/実反復数は未取得。代表1 targetで全体を埋めない |
| BUILD-X3 | まず既存生成物を更新しないgenerator `--check`を1系統ずつ最大300秒（Cargoのbuild出力は発生し得る）、source/feature/artifactとexit/dirtyを記録。OpenAPI→bounded TSを同じ基点で繋ぐ。Wasmは別の最大1800秒枠で専用生成先→checked-in bytes比較→native JSON/既存adapter比較、失敗時に元出力へ上書きしない | 現在byte一致/生成差分、全feature/全goldenの配線は未確認。stdout emitterは一時出力と所有format条件で比較が必要 |
| RUNNER-X3 | 標準rootでmetadata/build/discovery/executionの到達phaseを観測できる所有プロセスだけへ一度SIGTERMする枠（各最大90秒＋明示cleanup余裕）。既buildの正確なsourceがある場合に限り再利用し、phaseまで届かなければ未到達と返す。stdout/stderr、per-command JSON、inventory、summary、queued未実行、owned PID/group消滅、exit130/143を照合。outer timeoutも別の最大90秒枠でTERM→KILL余裕とtransportの保存結果を照合 | helperのcancel-summaryとroot summaryの差を埋める必要がある。SIGKILL/親異常でJSONが残らない場合もpartial/unknownを保存し成功にしない。T898の実経路が必要な長時間分は配置を確認して別枠 |
| TOOL-X1 | 27成功は元E-T1の条件付きで再利用し、記録目的の再実行はしない。phase分離が改善判断に必要ならsource/test/lock/環境を固定し、2ファイル別commandを各90秒内で一度ずつ測り、Deno起動/typecheckとhelper実子待ち/回収を区別。元の一command wallとは選択条件が異なることを明記 | 8.483−7秒を起動/typecheck全額とは扱えない。4秒/2秒負例を保持したまま寄与を測る |
| TOOL-X2 | CI設定の所在をreadで確認し、取得不能ならそのまま返す。WIP解決検査/命名CLIは各最大30秒の独立枠、systemdはuser manager/cgroup等のread診断後に選択suiteを最大180秒で個別実行、失敗/ignored/0 selectedを分ける | ローカルhelper27でCLI全repo・WIP・CI・systemdの成功を代替しない。新CI/gate設置なし |
| WEB-X3 / UX-X2・X3 | 親の通常JS 3 suite測定を受け取り、Web schema生成が内数か、actual registered names/steps、wrapper/source/dirty条件を照合。必要なら既存backend-contract 1 taskを最大300秒、Rust実接続log→TS bridgeまで繋ぎ、未完の認証/認可/CAS/response-lossを絞る。browserの新計測は本区間では提案採用せず、まず既存build/fixture/teardown証拠を読む | 全UI操作E2E採用/新実行なし。synthetic→本番保証の外挿なし。build-once費用とcase/process費用の実測は残る |

**保証/costの空白は残っている。** R-G01はgenerated/feature到達・実API保存境界、R-G02は全macro/LLM/transportと実trybuild費用、R-G04はtransaction/CAS/保持と実Wasm比較、R-G07は全owner/current grant/receipt/取消と内部compile、R-G08はTUI/CLI/組立・回収の全case対応が未完である。24問いの箱があることや8 B-Gの辺を描いたことを、これら全群の保証/costが埋まった証拠にはしない。

## この記録の検証範囲

書込みは本ファイルだけ。Read/Glob/Grepで既存文書・実ソース・27件の保存TSVを読み合わせ、本ファイルを再読した。B-G01～08の8行、api-macrosの34入力と同名stderr、相対リンク先の既読文書、固定IDを変更しないことを確認した。限定Grepでは追加完了checkbox・禁止語・行末空白の一致はない。これは全repoの命名検査や完全なID/リンク検査の代替ではない。文書のみの追加で製品/生成物/lock/描画への変更はない。commandによる文書照合、命名CLIと`git diff --check HEAD`は権限がなく未実施であり、親側の文書検証時に必要。独立review・commit・公開/target反映済みという主張はしない。
