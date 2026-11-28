# 明示Server/Runtime・製品E2E

## E2E-S: 通常から外れる選択と実接続

`tests/e2e/Cargo.toml`は`autotests=false`、default features空、`e2e`が各integration targetの必須条件。root通常runnerは**package全体を除外**し、default-membersにも含めない。今回の全Cargo metadataにあるtarget一覧とrequired-featuresは[targets.tsv](inventory/rust-targets.tsv)の`yoi-e2e`行が証拠。

実入口は`cargo test -p yoi-e2e --features e2e --test <target> <filter>`。restoreには`fixture-support`、checkpointにはさらに`restore-checkpoints`が必要。test-supportはfeature統合されるため、**製品binaryは同じCargo invocationでbuildしない**。実`WorkerE2eEnvironment`は署名付きHTTP/WS、Server/Runtime/CLI子、独立DB/鍵/HOME/portsを持ち、`tests/e2e/src/{lib,worker_environment,fixture_source,worker_session}.rs`等が隔離・readiness・bounded output・回収を所有する。通常の子process結合テストを全部ここへ数え替えない。

| target/同型群 | sourceのlexical属性（実登録件数ではない） | 主接続・代替境界・独立した故障 |
|---|---:|---|
| auth_passkeys | 10 | 実Server CLI/HTTP/DB、resident software authenticator（物理機器/OSは対象外）。登録policy、actor所有、activation purpose、origin、challenge/replayを別の拒否境界として維持。browser_sessions/native_migrationの2件は明示ignored、production assets/Deno/Chromium等が必要 |
| panel | 2 | TUI panel→Backend-owned Ticket、reload/navigation/shell enter。UI入力であってAPI E2E一般成功へ拡大しない |
| rewind | 1 | picker apply/重複Enter/exit。Server/Runtimeを使うcaseと同じ起動費用とは限らない |
| configuration_cli | 3 | source edit/push/repull/restartとauthenticated non-owner拒否、CLI help/input errors。純粋parser成功では実adopt/ownerを代替できない |
| command_isolation | 1 | runtime署名入口＋外部CLI/grant/WS登録/command broker。Linux cgroup v2/systemd user/OOMPolicy条件、子32MiB commandのOOM隔離。親/稼働環境をOOM/restartする許可ではない |
| subject_restart | 4 | 本物Subjectとembedded/remote children、実Server process restart、public APIs/tools、loopback model transport。successor ownership、grant失効、子loggingの実設定は別の故障 |
| worker_environment | 2 | 空storage起動、同時独立環境/認証/cleanupの局所性。fresh setup成功と保存済みrestore成功は別 |
| sub_worker_host_restart | 3（うちprocess helper2はignored） | StandaloneHost公開起動/復元・通常Tool・実子、loopback model。effects再送防止/child history保持。helperはharnessがargvで明示選択、通常ignoredを削除対象にしない |
| worker_restore | 12（checkpoint/seed内を含む） | 外部供給固定fixtureのrestore、同時分離、response loss、owned Runtime kill/restart、checkpoint rollback/commit/observer disconnect/release/orphan repair。snapshot accounting単体も含むため12を製品E2E成功数としない |

表はtarget名と同名ディレクトリのlexical属性を集計した38地点。`src/`内32地点はharnessのunit/別targetからのpath include等、example内1地点はfixture acquisition支援であり、全部で71地点。`#[path]`やmacro/cfgの実所属は実binaryで未確認なので、38/32/1の和を実libtest case数へ置換しない。各候補fnとpathは[宣言一覧](inventory/rust-declarations.tsv)にあり、全target列挙との接続はE2E-X1に残す。

## 共有binary/fixture・既知の費用

- `worker_environment.rs::worker_binary_provider_info`は`YOI_E2E_BIN`/`YOI_E2E_SERVER_BIN`/`YOI_E2E_RUNTIME_BIN`が未指定なら通常製品3種を内部Cargo buildする。`lib.rs::yoi_binary_info`はTUI用`e2e-test`付きyoiを別targetでbuildする。profile/target-dirはharnessの現物を確認する。全override供給と部分供給のstartup時間を同条件扱いしない。
- OnceLockはprovider情報/初回buildのprocess単位の共有。全integration binaryを跨ぐtest結果cacheではない。source/hash/featureに対応しない既存binaryをborrowして高速化としない。
- `worker_restore/fixture.rs`の`YOI_E2E_RESTORE_FIXTURE`は外部供給source。`FixtureSource`のallowlist/byte budget/hash/copy/unchanged確認とfresh鍵/owner seedを区別する。fixtureが未供給なのに生成・live Sessionを代用しない。example`acquire_restore_fixture`はlive model入力を伴い得る別の明示操作で、今回未実行。
- `test-support`側はBackend ownershipとfresh execution authorityを通常validatorでseedし、Runtimeの停止済みfixtureとは別に照合する。保存済みcredentialや過去接続成功を認証代用しない。checkpoint featureと未featureの保証を合算しない。
- auth browserのproduction shellはproxyで**実Backend**へ接続する。UX synthetic shellと異なりDB/署名/認証が本番で、Web側scriptの名前が似ても同じ保証・同じcase数にしない。14日実時間/物理認証器は未検証としてmoduleに残る。
- 現在のbuild/起動/DB/実行/待機/回収時間は全て未測定。旧[29 distinct casesの時間表](../test-cost-2026-11-e2e-cases.json)は古いtarget構成・features・sourceの証拠。現9 targets/71地点へ成功を外挿しない。

## 未把握の箱（全て未完）

| ID/親 | 独立委任の問い | 返却証拠・完了条件 | 判断・依存 |
|---|---|---|---|
| E2E-X1 / L | e2e/fixture-support/restore-checkpointsで実際に何binary/case/helper/ignoredが選択されるか | 各featureのCargo artifact＋完全list、path include所属、同名/再実行の重複照合、lib helperと製品caseの分離 | buildが必要。RUST-L通常の成功で代替しない |
| E2E-X2 / M,J | featureless3製品/TUIとharnessの内部build/認証/DB/startup/回収のどこが支配するか | binary source/hash/features/provider、外側buildとprovider内build、suite/phase/wall、actual caller→実署名結果を保持 | T920等と重い同時実験を避ける。synthetic/model代替境界を明示 |
| E2E-X3 / L,V | 外部fixture/restore/checkpointの利用条件、取消・response-loss・orphanの保証はどこまで確認可能か | 供給fixtureの非秘密識別、unchanged hash、seed/current grant、exact request/receipt/rollback/cleanupの結果または具体的未供給診断 | fixture acquisition/liveモデルを黙って開始しない。これは将来最適化Vの前提 |
| E2E-X4 / L,J | Linux systemd/OOMとSubject/Host restartの前提・実境界は何か | user manager/cgroup/外側budget前提、owned子のみのPID/reap、成功/拒否/timeout別結果、異なるowner/remote/embeddedの保証対応 | 稼働更新/restartやhost policy変更なし。前提未確認をskip成功にしない |
