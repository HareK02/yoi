# yoi E2E

実際の製品プロセスを隔離したfixtureで検証する。PTY操作とBackend／Runtimeプロセスの検証を担当し、通常のunit testとは分離する。

## 実装の入口

- [`PanelHarness`]: PTY経由の入力、観測イベントによる同期、失敗時のartifact保存。
- [`FixtureWorkspace`]: TUI用WorkspaceとHOME／XDG領域の隔離。
- [`WorkerE2eEnvironment`]: Backend／Runtime用プロセスとfixtureの管理。
- [`ProcessFixture`]: 同じtest binaryの明示選択helperを、共有の隔離領域・process監督・timeout・回収で実行する。公開Host APIを使うprocess試験で製品CLI三種のbuildを要求しない。
- [`FixtureSource`]: 提供資産の全ファイルSHA-256記録、独立copy、原本不変の検証。
- [`WorkerSessionSubscription`]: 公開Worker WebSocketの初期full Snapshot照合と停止確認。モデル呼出しは行わない。
- `tests/auth_passkeys/native_discoverable.rs`・`browser/native_discoverable.ts`: 実Backend／本番shell／Chromium native CTAP2によるID不要ログインと選択した所有者sessionの確認。fixture境界・未確認範囲・明示選択コマンドはmoduleに置く。通常suiteやsoftware authenticatorの成功で代替しない。

## Backend単独の設定CLI製品E2E

```sh
cargo test -p yoi-e2e --features e2e --test configuration_cli -- --nocapture
```

通常featureの`yoi` argvから実loopback `yoi-server`と隔離した永続DBまでを、
`WorkerE2eEnvironment`で接続する。保存credential、source編集、検証・差分・preview・
push、新規ディレクトリへの再pull、無変更採用、Backend再起動、nonowner拒否と
help/入力の終了値を確認する。認証済みnonownerは公開host CLIで作成し、hosting管理権が
Workspace所有権を付与しないことも確認する。

Runtimeやmodelは起動しない。scripted transportやoffline fixtureの試験ではなく、
実TCP・製品processの試験である。binary hash、上限付きcommand結果、回収証拠は
harnessの環境別artifactへ保存する。送信結果不明・結果照合の故障注入はこのtargetでは扱わない。

## Workdir command隔離の製品経路

`command_isolation` targetは、実Runtimeへの署名付きmaterialization/session admissionと、実`yoi workdir share`によるgrant作成・WebSocket登録・Backend command brokerを接続する。driverは隔離環境が新規発行した鍵で要求を署名し、Workerには初期入力を送らない。モデルによるTool選択は対象外である。両ホストのcommand OOM、他方の実行継続、後続command、typed結果、出力とcgroup回収を確認する。HTTP sessionをpre-seedするcomponent試験とは別の証拠とする。

Linux/cgroup v2/user systemdと共通祖先の`OOMPolicy=continue`が必要である。環境不足では失敗し、親policyを変更しない。OOMは子commandの32 MiB unitに限り、制御用の製品processやhostを圧迫させない。tmux pane再生成と運用drop-in適用は別途確認する。このtargetに対応するCI jobは未配線である。

製品binaryは通常featureで別invocationから用意し、buildと実行をそれぞれ有限のmemory/time scopeへ閉じる。次は明示binary選択の例であり、外側の予算設定を代替しない。全体のbuild上限と、command専用の小さなsibling unitの予算は別である。

```sh
cargo build --locked -p yoi --bin yoi -p yoi-workspace-server --bin yoi-server \
  -p worker-runtime --bin yoi-runtime --target-dir target/e2e-products
YOI_E2E_BIN="$PWD/target/e2e-products/debug/yoi" \
YOI_E2E_SERVER_BIN="$PWD/target/e2e-products/debug/yoi-server" \
YOI_E2E_RUNTIME_BIN="$PWD/target/e2e-products/debug/yoi-runtime" \
  cargo test --locked -p yoi-e2e --features e2e --test command_isolation \
    -- --ignored --test-threads=1
```

子commandは15秒、出力回収は25秒、HTTPは5秒（管理要求20秒）、CLI grantは120秒で制限する。起動とprocess回収は共有harnessの上限を使い、外側runnerにもkill猶予込みの有限timeoutを指定する。例外時のRAII回収と、成功時の明示session close・detach・revoke・process/root cleanupを分けて観測する。未実行や型検査成功を製品E2E成功と呼ばない。

## 固定Workerの段階起動

1. 提供fixtureを所有crateの型で検証し、`FixtureSource`で原本hashを記録する。各環境の一時領域へcopyする。fixtureが未提供・不適合なら失敗とし、代替Workerを生成しない。
2. `initialize_runtime_identity`で固定Runtime IDに新しい鍵を発行する。Backendの型付きstore APIで新しいAccount認証・Workspace署名identity・Runtime binding・固定Worker登録を準備する。
3. `start_seeded_backend`へ固定Workspace/Runtime IDとその環境の新しいbearerを渡す。Server起動後の公開APIからWorkspaceの公開identityを取得する。
4. `start_runtime_with_seed`はtrust設定後、Runtime processの起動前にseed closureを呼ぶ。ここで実Server URLを使いRuntime所有crateの型付きinstallを呼ぶ。Runtime store rootは`runtime_data_dir.join("runtime")`。
5. Worker一覧とdetailから停止状態・観測tokenを確認し、一つの固定request IDで`restore_worker`を一度だけ呼ぶ。結果不明・拒否は成功扱いせず、tokenを自動更新しない。
6. `WorkerSessionSubscription::connect`で期待`protocol::SessionSnapshot`全体（entry ID、timestamp、順序、本文を含む）を照合する。二環境を同時に保持し、一方のstop/cleanup後も他方の購読・一覧・内容を再確認する。
7. `stop_worker`、購読の`expect_stopped`、環境cleanup、原本`assert_unchanged`を確認する。

所有crateの`test-support`依存はテスト側の非default `fixture-support` featureだけで有効にする。製品binary providerは別Cargo invocationと専用`target/e2e-products`へ`yoi`・`yoi-server`・`yoi-runtime`を追加featureなしでビルドする。support test自身をこのtargetへビルドしてはならない。`YOI_E2E_BIN`等の明示binary overrideを使用する場合も、呼出し側が同じ分離を保証する。既存TUI用`e2e-test` featureは別の`target/e2e-tui-products`へビルドし、restore製品binaryへ混入しない。

固定資産の正常restore・並行隔離・応答喪失回復E2E:

```sh
cargo test -p yoi-e2e --features e2e,fixture-support --test worker_restore
# 親から提供された候補の検証（読取専用、原本の自動採用や生成はしない）
YOI_E2E_RESTORE_FIXTURE=target/fixture-candidate-v1 \
  cargo test -p yoi-e2e --features e2e,fixture-support --test worker_restore
```

標準資産は`tests/e2e/fixtures/worker-codex-v2`の`manifest.json`・`worker-template.json`・`expected.json`・`workspace-config.dcdl`。manifestの各asset hash/size、schemaと固定ID、生成元commit、modelを検証する。Workspace configのimport参照を黙って最新へ置換せず、Gitで生成元commitに対する`resources`と`crates/builtin-source`の一致を確認する（Git履歴がない場合も失敗）。移植したSessionの正規公開projectionを供給された会話行と照合し、その全snapshotを実executionのWebSocketと比較する。欠落fixture・hash不一致・未実行は成功扱いしない。

応答喪失ケースは同じ`WorkerE2eEnvironment`内の単発loopback relayで公開restore要求をそのまま転送し、完全なupstream応答を受け取った後に呼出元へ0byteで切断する。呼出元のtransport失敗とrelay側のAccepted観測は別の事実として記録する。回収は元のrequest ID・観測tokenをそのまま使い、fresh intentへの古いtokenはHTTP409を要求する。

process終了ケースはそのAccepted receipt確認後に環境が所有するRuntime childだけをkill/reapし、同じroot・Runtime identity・trustから再起動する。seedの再実行・tokenの差替えはしない。再起動前後のcanonical owner全体のhash・operation ID・owner数が一致し、公開APIの保存結果とfull Session snapshotを回収できることを確認する。公開Worker投影の観測tokenは再起動で変わるため、そのfieldだけはcurrent detailとの一致を別に確認する。canonical診断はboundedな読取りのみで、要求・receiptの内容や認証情報はartifactへ保存しない。

これは**commit済みかつterminal receipt保存後**のprocess終了であり、未commit候補やcommit直後・receipt前の終了証明ではない。固定Codex資産へSubmit/Notifyを送らないため、通常入力・Paused admissionの製品E2Eの証明でもない。検証jobはこの明示targetを選択する必要があり、通常suiteだけでは代替しない。

## 固定fixtureの明示的な再取得

`acquire_restore_fixture` exampleは通常テストから呼ばれない、実Codex OAuthの取得入口。明示した認証ディレクトリをRuntime子processだけへ渡し、隔離Server/Runtimeの公開create/input/stopを使って人工会話を2往復取得する。認証providerによるtoken refreshを含め、その認証利用を許可した場合にだけ実行する。認証情報はfixtureや診断へcopyせず、通常restoreテストはこの設定を使わない。

```sh
# 製品と抽出supportを別invocation/targetに分離する。
cargo build --locked -p yoi -p yoi-workspace-server -p worker-runtime \
  --bin yoi --bin yoi-server --bin yoi-runtime --target-dir target/e2e-products
cargo build -p yoi-e2e --features e2e,fixture-support --example acquire_restore_fixture
# 取得元を固定するため、tracked sourceはcommitしてcleanにしておく。
YOI_E2E_BIN="$PWD/target/e2e-products/debug/yoi" \
YOI_E2E_SERVER_BIN="$PWD/target/e2e-products/debug/yoi-server" \
YOI_E2E_RUNTIME_BIN="$PWD/target/e2e-products/debug/yoi-runtime" \
  target/debug/examples/acquire_restore_fixture \
    --codex-home "$HOME/.codex" \
    --output tests/e2e/fixtures/worker-codex-v2 \
    --model codex-oauth/gpt-6.1-sol
```

出力先は未存在の新versionを指定する。稼働Workspaceを借りず、modelをscripted応答へ置換しない。入力の受付と実行完了を区別し、実WSのIdle観測後に公開snapshotを取得する。Worker停止とRuntime終了後に型付き抽出し、元Session bytes、実WSの会話とoffline projection、asset hash/size、生成元commitを照合する。失敗時は自動再送・既存fixture上書きをせず、harnessが所有processを回収する。候補の公開restore/checkpoint検証と内容確認を終えてから標準fixtureを更新する。

## Opt-in Runtime checkpoint process試験

上のfeatureless製品4case（target内の既存seed projection試験1件とは別）に加え、`restore-checkpoints`を明示した実Runtimeでdecision前後とactivation後・terminal前のlive windowを試験する。このfeatureはoffline fixture-supportと独立しており、通常RuntimeではCLI入口も環境変数による入口も無い。

```sh
# 同期を有効にしたRuntimeだけを専用targetへ。通常製品binaryを上書きしない。
cargo build --locked -p worker-runtime --bin yoi-runtime \
  --features restore-checkpoints --target-dir target/e2e-checkpoint-products
cargo test --locked -p yoi-e2e --features e2e,restore-checkpoints \
  --test worker_restore checkpoint:: -- --test-threads=1
```

`WorkerE2eEnvironment::use_checkpoint_runtime`はその環境のRuntime binary/hashと、隔離root内の明示configだけを選択する。global provider・環境変数・通常起動への暗黙設定は変更しない。configは一度だけCLIへ渡し、再起動時は渡さない。test側のlink featureをfeatureless製品binaryへ混入させない。

共有harnessはloopback ackのstage/Worker/operation/PID/nonceを確認し、直ちに所有childをkill/reapする。**offline正本を確認してから**同roots/identity/trustを再起動するため、ack後のdeadlineとの競合を成功扱いしない。NotCommittedの実私有候補は同operationのcleanup-only→RolledBack/Stopped、Committed/preterminalは同じdecision→実protocol/full Session snapshot→Acceptedへ回収する。元のrequest/token、owner数1、同operation、stale fresh intent拒否、保存source hash、restore run path数、最終cleanupを検証する。JSONでpending状態を作らず、seedは初回のみ。

orphan upload pinの代表repairは、隔離copyへ正規Session storeのupload/pin APIで作った未結付けpinを、実Profileのcommit後activationが解放する経路を使う。Prepared窓は未修復のsource保持、Activated窓は実修復bytes/hashの保持を区別し、kill/reap後に正本を読んでから再起動する。materialized headの固定資産を巻き戻さないため、この試験は先行repair済みNotCommittedのprocess証明ではない。Activated後のstale allocationは通常登録と同じallocation authorityで回収し、live ownerが残る場合はrun artifactsを回収しない。

明示解除・peer EOF・observer scopeの意図的panicも試験する。gateの8秒deadlineとscoped HTTP callの15秒deadlineが待機を制限し、通常operationの継続後に環境のRAIIがprocess/rootを回収する。これはtest scope失敗の回収証明であり、OSによるharness強制終了や電源断の一般的な保証ではない。原fixtureへのSubmit/Notifyや実モデル呼出しは行わない。checkpoint ack/at-death/recovery、kill/reap、binary/hashとcleanup artifactはfeaturelessログと分けて報告する。

通常のharness回帰試験（製品processは起動しない）:

```sh
cargo test -p yoi-e2e --lib --no-default-features
```

既存の製品process E2Eは別結果として実行・報告する:

```sh
cargo test -p yoi-e2e --features e2e --test worker_environment
cargo test -p yoi-e2e --features e2e --test panel --test rewind
```

## 通常ビルドの明示 PostgreSQL 選択 (T-1093 #76・#78)

通常の `yoi-server serve --postgres-catalog <CATALOG.toml> --listen <LOOPBACK>` と
`yoi-server hosting-admin --postgres-catalog <CATALOG.toml> --handle <HANDLE>` は、同じ専用 PG カタログを選ぶ。
設定の必須キーは `socket_dir`（絶対パスの私有 Unix ソケットディレクトリ）、`port`（ソケットのポート番号）、
`database`、`user`、`catalog_id`（nil 以外の UUID）。`signing_material_dir` を指定する場合は設定ディレクトリ配下の絶対パスとする。
空の専用 DB を別途用意した場合に限り、初回の `serve` で `--initialize-empty-catalog` を明示する。
再開と `hosting-admin` は既設カタログのみ。SQLite の隔離 fixture は subcommand 直後の `--legacy-sqlite` を明示する。無指定および選択の競合は起動せず、PG エラー時にも SQLite で補完しない。

通常 PG 構成は loopback 限定。Workspace owner が正規ルートで登録した鍵による署名付き要求と、明示した `runtime_endpoint` による Runtime 接続を検証する。endpoint の設定だけでは登録を作らない。Worker/Workdir の継続・除去復旧では、不明な操作を再送しないことを確認する。
同じ通常 Server プロセスで、JTI の消費待ちの間に独立した Ticket 書き込みが確定することと、認可 DB の障害時に設定を返さないことを確認する。
Ticket 分類の署名付き HTTP と既存 Worker クライアントは、通常選択で別の私有 Runtime を登録・接続して検証する。合成 Worker の grant だけを直接用意し、許可と拒否を対照する。署名付き GET は関連操作とは別に読み取りを照合し、再起動後のタグ・親子・関連と次の Ticket 番号も確認する。
Drive は `drive_data_root` による既存配置を照合し、再起動後の読み取りと失効を確認する。配置済みなのに設定がない、または物理配置が異なる場合は起動を拒否する。共有 DB と Drive 専用ストアは区別する。
検証専用の Runtime 設定・ルート、外部公開、未対応の復旧処理、既存データ変換は有効にしない。
起動成功は TCP 接続ではなく `/health` で確認する。これは共有 DB 移行全体や運用切替の検証ではない。
起動試験では、対応外の旧版を変更せず拒否し、対応する最古の版と直前の採用版からの更新で Drive 履歴・採番、Ticket 履歴と操作受領票を維持する。実装結果テーブルと通知元の確定処理を追加し、後段の DDL が失敗すれば中間の schema 更新も巻き戻す。
旧版の `executing` Worker 除去は更新後も未送信とみなさず、復旧できない構成での起動を拒否する。検証選択（`postgres-catalog-validation`）では、空の Drive 高水位テーブルに値を補わないことも確認する。

PG 17 (`nix shell .#postgresql-test`) と Git を PATH に置き、専用 checkout と出力で実行する。
Worker/Workdir 復旧ケースは指定した通常 `yoi-server` と、テスト実行ファイルにリンクした Runtime・Worker を使う。別の `yoi-runtime` や Worker 実行ファイルは不要。テストプロセスにも私有 HOME/XDG を与え、呼出元の `YOI_RUNTIME_DIR` やプロキシ設定を継承しない。
共有 SQLite のデータ位置にはファイルを置き、DB を作成・参照できないようにする。
任意の稼働 DB は使わず、suite が合成クラスタと子プロセスを作成・回収する。

```sh
export CARGO_TARGET_DIR="$PWD/target/t1093-pg-product"
export CARGO_BUILD_JOBS=2 CARGO_PROFILE_DEV_DEBUG=0 CARGO_PROFILE_TEST_DEBUG=0 CARGO_INCREMENTAL=0
timeout -k 15s 25m cargo build --offline --locked -p yoi-workspace-server --bin yoi-server
YOI_E2E_SERVER_BIN="$CARGO_TARGET_DIR/debug/yoi-server" \
  timeout -k 15s 25m cargo test --offline --locked -p yoi-e2e --features e2e \
  --test postgres_catalog_startup -- postgres_selection_ ticket_classification_signed:: --test-threads=1
```

### Signed Merge Request parity (T-1093 #88/#89/#93)

Run the same HTTP scenario against ordinary PostgreSQL startup and the legacy
SQLite selector, each with its own temporary state, loopback Server and Runtime,
and a real local bare Git repository. The fixture registers a newly generated
Runtime identity and creates the Worker and Repository Workdir through product
HTTP. MR requests use the Runtime's signed Worker proof; Ticket projection uses
the ordinary account read path. There are no preseeded MR rows or external Git
operations. PostgreSQL runs with the shared SQLite path blocked. The ordinary
catalog initialization installs the MR schema and notification SQL.

Use an already-built ordinary `yoi-server` with the MR routes, Git and the pinned
PostgreSQL 17 tools on `PATH`. Select these cases with `e2e` only:

```sh
(
  run="$(mktemp -d)"
  trap 'rm -rf -- "$run"' EXIT
  mkdir -m 700 "$run/home" "$run/config" "$run/data" "$run/cache" "$run/run" "$run/yoi"
  # Compile first using the existing Cargo/Rustup installation and cache.
  cargo test --offline --locked -p yoi-e2e --features e2e \
    --test postgres_catalog_startup --no-run
  # Use the executable path printed by Cargo, not a stale test binary.
  HOME="$run/home" XDG_CONFIG_HOME="$run/config" XDG_DATA_HOME="$run/data" \
    XDG_CACHE_HOME="$run/cache" XDG_RUNTIME_DIR="$run/run" YOI_RUNTIME_DIR="$run/yoi" \
    YOI_E2E_SERVER_BIN=/absolute/path/to/yoi-server \
    timeout -k 10s 180s /path/from/cargo/postgres_catalog_startup-HASH \
    signed_merge_request_parity --test-threads=1
)
```

The scenarios verify OPEN, initial assignment, discussion and replay, duplicate
and stale-owner rejection, assignment competition, provider source movement and
per-owner notification capture. They exercise formal review, stale verdict
cancellation, manual completion, automatic publication, limited Subject authority
and revocation. Account and signed Worker Ticket detail distinguish live,
unavailable and completed source evidence; account rich query also captures
source movement independently of a later MR read. Run the same binary with
`postgres_selection_publication` to cover the PostgreSQL-only response fence
and source movement between saved approval and dispatch. The fixtures verify
durable MR results and notification sources, not delivery, legacy-data import,
or live model execution.

### 実装結果と関連 MR の移行後の通常 HTTP 経路

`product_signed_implementation_result_and_linked_mr_survive_sqlite_cutover` は、停止した合成 SQLite に確定済み結果と MR の参照を用意し、退避の取込みと独立照合後に両 SQLite ファイルを外す。移行 fixture 用の E2E features は下節と同じだが、`YOI_E2E_SERVER_BIN` には追加 feature なしの通常 Server を指定する。私有 Runtime を登録して署名付きの許可／拒否と新規結果の保存を確認し、Server 再起動後に旧・新の結果と関連 MR を通常 HTTP で照合する。旧操作の再送や配送は行わない。

## SQLite から PG カタログへの切替・復旧予行 (T-1094 #10–11)

これは Workspace 作成前の**合成管理者**を対象とする停止手順の検証であり、運用用の移行・自動切替ではない。製品 Server を opt-in の既存 PG カタログ構成で起動する。専用 checkout で CPU・利用可能メモリ・ディスク空き・並行ビルドを確認し、余力がなければ開始しない。パッケージ取得や既設 DB は使わず、固定の PostgreSQL 17 (`nix shell .#postgresql-test`) を PATH に用意する。出力はこの予行専用（`target/t1094-recovery`）、Cargo は 2 job、テストは直列に制限する。

```sh
export CARGO_TARGET_DIR="$PWD/target/t1094-recovery"
export CARGO_BUILD_JOBS=2 CARGO_PROFILE_DEV_DEBUG=0
export CARGO_INCREMENTAL=0
# fixture-support で link されたテストと、製品側の build を分ける。
timeout -k 15s 20m cargo build --offline --locked -p yoi-workspace-server \
  --bin yoi-server --features postgres-catalog-validation
timeout -k 15s 20m cargo test --offline --locked -p yoi-e2e \
  --features e2e,postgres-catalog-validation,fixture-support \
  --test postgres_catalog_startup --no-run
YOI_E2E_SERVER_BIN="$CARGO_TARGET_DIR/debug/yoi-server" \
  timeout -k 15s 7m cargo test --offline --locked -p yoi-e2e \
  --features e2e,postgres-catalog-validation,fixture-support \
  --test postgres_catalog_startup recovery:: -- --test-threads=1 --nocapture
```

- **停止と退避:** テストだけが資格情報と loopback の接続先を使い、要求の完了を待ってから旧 Server を正常終了・回収する。旧 listener が接続拒否になったことを確認し、現行 SQLite の read-only transaction を preflight して Backup API で standalone 退避を作る。退避を再読取りし、停止済みの旧データディレクトリ（DB・sidecar・Feature Storage の所有記録を含む）を同じファイルシステム内の退避位置へ移す。空の私有 Unix ソケット DB に既存の合成管理者限定 importer を適用する。別接続で版・ID・付与時刻・期限・認可最終使用値と Workspace/Ticket 未作成を確認する。PG Server に SQLite のデータ位置は与えず、共有 SQLite を開けない設定にする。
- **旧側へ戻せる対照:** PG Server を一度も起動せず、私有 DB への書き手が完了した import だけだったことに加え、別接続で値が不変であることを確認する。PG クラスタを停止し、退避した旧データディレクトリを配置し直して照合する。所有者・inode・元の設定パスを維持し、ファイルは上書きしない。standalone のコピーだけを置いた試行では Feature Storage の identity 不一致で起動が拒否された。旧側の起動後も、別接続で最終使用値を照合してから元の管理者 bearer で受付を再開する。
- **PG で再開する対照:** `GET /api/hosting/access` による認可**だけ**でも、`last_used_at` が NULL から確定値になる。別ケースではさらに新規 Workspace と Ticket を作成して、ID・所有者・作成操作・初回投稿・採番・通知元を独立に読む。受付を止め、所有する PG 版 Server 子プロセスのみを異常終了・回収する。PG DB は保持し、既知の確定値を別接続で照合するまで復旧処理を進めない。同じ PG 構成で再起動した後も認証なしの health check だけで待ち、さらに別接続で確定値と一致してから、管理者認可と該当する Workspace/Ticket の HTTP 取得を確認する。旧側は起動しない。
- **止める条件:** 受付または更新がなかったことを積極的に立証できなければ旧側に戻さない。認可だけの更新も含む。health 成功、値のサンプルや全行の一致、業務応答がないことは、受付なしの証拠ではない。不明対照は、PG を一度起動し、停止後に値が一致しても受付証拠を与えない条件で、両方を閉じたままとする。停止/回収不能、残る書き手や進行中要求、退避/版/照合の不一致、応答・コミット成否の不明、再起動後の照合失敗、時間超過も再開しない。同じ要求を送って成否を調べない。試験では失敗時に所有プロセスを回収する。

`--nocapture` はフェンス・退避・import と独立照合・復元または再起動の工程別時間と、停止から最初の認可応答までの時間を記録する。不明対照は停止判断への到達時間のみで、停止は解除していない。合成データの計測を実運用の停止許容時間とみなさない。既存 Workspace の変換、消失した JTI／発行・信頼・時計の条件、全共有データ、他の永続化所有者、進行中・応答喪失時の成否確定、複数の受付元、旧データディレクトリの喪失からの復元、PG 障害・媒体損失・PITR、本番の遮断・切替は対象外。実際にこれらを扱うには [旧側の退避・再開条件](../../crates/workspace-server/examples/sqlite_source_rehearsal/README.md) も別途満たす必要がある。

## 既存 Workspace を含む SQLite 退避の PG カタログ変換 (T-1094 #13–14、#17)

合成データ限定のオフライン予行。SQLite Server **157** から PG カタログ **v5** への変換であり、製品 CLI/HTTP や本番切替の入口ではない。専用 `main` の出力と PG 17 の準備は前節と同じ。全書込み元を止め、進行中処理を回収し、旧 listener が閉じたのを確認してから、現行 SQLite preflight → Backup API による standalone 退避 → 所有者専用の空 PG へ進む。旧側は再開せず、PG 製品を開始する前に別の read-only 接続で退避と全対象行、カタログ ID/版、採番を照合する。署名素材の実運用移送・他ストアの復元はこの変換の対象外。

```sh
# 上記の環境変数・専用出力と、別にビルドした製品バイナリを使用
YOI_E2E_SERVER_BIN="$CARGO_TARGET_DIR/debug/yoi-server" \
  timeout -k 20s 25m cargo test --offline --locked -p yoi-e2e \
  --features e2e,postgres-catalog-validation,fixture-support \
  --test postgres_catalog_startup -- --test-threads=1 --nocapture

CARGO_BUILD_JOBS=1 timeout -k 20s 30m cargo test --offline --locked \
  -p yoi-workspace-server --features postgres-catalog-validation,test-support \
  --lib sqlite_workspace_import:: -- --include-ignored --test-threads=1 --nocapture
```

- **対応データ:** Workspace、ユーザー/トークン、メンバー/CAS と操作受領票、Workspace 作成・署名メタデータと監査、リポジトリ・初期設定、通常 Ticket の内容・履歴・ケース情報、リソースキーと通知元 outbox。Worker 保持の全固定版と現行ポインタを同じ Workspace 内の参照・ID・digest・時刻・期間のまま移し、既定値で置き換えない。Worker リソースキーと採番行は、対応外の Worker ライフサイクル記録がない場合に限り、欠番を含む保存値をそのまま保持する。他の非 Ticket 採番は停止する。SQLite の `sqlite_sequence` 高水位から PG の次値をトランザクション内で設定する。埋込み Runtime 登録の方式・世代・失効・監査を不変のまま転記し、現存する消費済み JTI は期限切れや binding 不在を含め全件保持する。登録の書込みを認可・実行の有効化とみなさない。既存起動は埋込み登録をリモートの起動候補にせず、署名付き Runtime Config は `workspace_identity` 経路のまま。外部 Runtime 登録・旧検証アーカイブ、未対応の非空テーブルや採番、保留中の Workspace 署名素材、未知スキーマでは停止する。
- **未加工退避の予行:** 通常 SQLite 製品で合成 Workspace・メンバー・リポジトリ・open/closed Ticket を作り、旧 listener を停止する。公開 HTTP のない保持設定は、退避前に合成元の SQLite ストアで有限期間の版を追加する。全書込みの終了後に Backup を採り、行の削除・補完をせず変換する。原本の digest 不変と独立照合を確認し、旧側データを退避したまま共有 SQLite を開けない PG 製品で、再起動を挟む所有者/メンバーの単件・検索、非メンバー/未認証の拒否、メンバー権限での管理操作拒否と所有者の受領票再取得、Ticket と outbox の次値を確認する。固定版は PG ストアで現行版とは別に確認する。`worker=1` の維持は Worker の起動や採番の試験ではない。別途、意図的に欠番を持つ対照で T-5 と通知元 11 を確認する。
- **失敗時:** NUL・不正 UTF-8・型の不一致、PG で表せない保持期間は退避の加工なしに停止する。DDL、データ、outbox の次値と照合は同じトランザクションで、途中 SQL 失敗・照合不一致ではカタログごと巻き戻り、既設先は上書きしない。変換後の独立照合が不一致なら受付を開始しない。COMMIT 応答喪失時も両側を停止したまま別接続で調査し、盲目的に再試行しない。認可を含む新側書込みなしを証明できない場合は旧側に戻さない。消失 JTI、全データ、署名素材、実停止時間、本番の再開判断はこの予行では証明しない。後続 PG 版では列・在庫対応、失敗時保護と起動を再確認する。

従来の v3 計測（未加工退避は当時非対応。Rust 1.99.1、PG 17.12、2 job・テスト直列）: 対照の変換 182 ms、独立照合 139 ms、起動から権限別読取まで 62 ms、停止・再起動から再読取まで 82 ms。通常 SQLite 製品ケースは旧停止 40 ms、退避 153 ms、非対応停止と独立 PG 確認 133 ms（新側受付なし）。全 `postgres_catalog_startup` 14 件 80.45 秒、専用出力の増分ビルド込み 90.23 秒。変換対照の Server lib テストは 1 job でビルド 24 分 14 秒、2 件 6.52 秒。合成ケースの計測であり、実運用の停止時間を推定しない。

## Worker 登録済み SQLite 退避からの再開 (T-1094 #20–22)

SQLite 157 → PG **v7** の隔離予行。前節と同じ合成 Workspace の fixture を使う。ループバック上の使い捨て模擬 Runtime にアクセスするのは旧製品だけで、背後に実 Worker、セッション、作業領域はない。旧側を停止してから Backup API で standalone 退避を新規作成し、私有 PG にコピーする。既存の手渡し原本は入力にも出力にも使わない。`YOI_E2E_LEGACY_WORKER_ARCHIVE_DIR` は任意の**空の専用ディレクトリ**への退避出力用で、既存ファイルへの上書きは拒否する。

```sh
# 別途用意した候補製品バイナリと PostgreSQL 17 を使用
YOI_E2E_SERVER_BIN="$CARGO_TARGET_DIR/debug/yoi-server" \
  timeout -k 20s 25m cargo test --offline --locked -p yoi-e2e \
  --features e2e,postgres-catalog-validation,fixture-support \
  --test postgres_catalog_startup workspace_import::legacy_worker_fixture::raw_sqlite_worker_authority_source \
  -- --exact --test-threads=1 --nocapture
```

- **受付前の照合:** 退避原本の digest を保ち、全対象行と高水位を別の読取り専用接続で照合する。追加の SQL 観測では、確定 2 件、補償で消えた `W-3` の欠番と投影削除、登録・`W-4`・失敗情報が残る `reserved` を区別する。Worker の次値は 5。起動結合の旧 6 列と grant/失効、制御 grant の有効・失効、NULL の Plugin plan、Runtime binding/監査および既消費 JTI を保存する。過去の binding 世代を起動結合に補記したり、ネイティブの完了票を捏造したりしない。 非終端の singleton 予約とowner、Core grantと失効票、確定作成と登録・キー・旧初期化証拠が矛盾する場合は受付前に停止する。
- **起動・再起動:** 共有 SQLite を開けない製品を Runtime 未設定で起動する。確定済み・有効 grant の元のメンバーだけが、完全一致の作成 POST で登録由来の応答を取得する（稼働観測・完了票ではない）。入力違い、失効済み、補償済み、未認証、非メンバー、別アカウント、および同じ元の呼出者がメンバー資格を失った後は拒否する。別アカウントには未使用操作と区別できる応答を返さない。旧 binding は保存するが現行の信頼には使わず、その旧鍵で発行した新しい Runtime Config 証明も拒否する。新旧の listener を同時に開かず、起動・照会・再起動で模擬 Runtime への通信が増えないことも確認する。
- **新規 Worker による再開:** 旧 Runtime を接続せず、合成 Workspace の署名素材だけを別途引き継ぐ。隔離カタログに公開登録入口がないため、新しいループバック Runtime の鍵と binding は既存 fixture で用意する。製品が通常の署名付き接続を確認してから、現行アカウントで一度だけ通常作成を行う。`W-5` の応答・Runtime 側の登録・PG の完了票を照合し、付与した `ticket.relation.read` で移入済み `T-1` にアクセスでき、旧鍵からは拒否されることを確かめる。別接続で Worker 次値が 6、旧行・欠番・未確定記録が不変であることを照合する。`T-3` と outbox の継続も確認する。
- **範囲:** 受付成否が不明だった POST は再送せず、退避・PG 行と通信記録から観測する。cleanup 計画の読取りまでで、旧制御 grant を使った操作、JTI 再受理防止の理由の切り分け、退役済み旧データの移入、退役の実行は対象外。通信エラー・応答不明時は要求を再試行しない。

## 既存 Workspace 移行後の PostgreSQL 障害とバックアップ復旧 (T-1094 #16)

前節と同じ合成 SQLite 製品から採った**未加工の退避**を使う。非空の保持設定・複数の固定版、未使用の Worker 採番と保持されている消費済み記録も移行・復旧の照合対象にする。前節と同じ製品・E2E feature と、同じ PostgreSQL 17 配布の `pg_dump` / `pg_restore` が必要。両 CLI はカンマのない私有 Unix ソケットだけを指定し、私有 HOME と空の 0600 の `PGPASSFILE` で実ユーザーの設定・資格情報から隔離する。`postgres_catalog_startup` の全件に含まれ、診断時の単独 filter は `database_recovery::`。`--test-threads=1 --nocapture` で工程別の時間を記録する。

1. 合成退避を新規の私有 Unix ソケット PG へ移行し、別接続で照合する。`pg_dump` で受付前のバックアップを取る。共有 SQLite を開けない製品で、旧 Workspace の既存 Ticket を権限別に読み、メンバー削除・再追加とクローズ済み Ticket 作成の成功応答を受ける。加えて PG v5 の製品経路で別の合成 Workspace を作り、PG 側で新規確定した保持設定と固定スナップショットも復旧照合に含める。
2. 唯一の逐次クライアントを止め、認可更新を含む全応答を回収済みの境界で、読み取り専用の別接続から `yoi_catalog` 内の全通常表の行（重複含む）と全 sequence の `last_value` / `is_called` を観測し、現在の論理バックアップを作る。表の観測は repeatable read、sequence の同時進行がないことは隔離・停止条件で担保する。
3. Server は生かしたまま、所有する PG 子プロセスを `pg_ctl -m immediate` で終了・回収する。PG の接続拒否と、生きている製品での認可・Ticket 取得の 503 を確認してから Server も止める。以後、障害元 PG と旧 SQLite は起動しない。
4. 各バックアップを別の空の私有 PG へ `pg_restore --single-transaction --exit-on-error` で復元する。元と同じ ID・版でも、受付前の退避は認可の最終利用、処理済み受領票、ケース履歴、通知元、採番、PG 側で確定した保持設定と固定スナップショットを欠くため **停止維持**。復元側では Server を起動しない。現在の退避は、既知の確定状態と照合してから製品を起動し、資格情報を送る前に再照合する。製品経路で元の権限・データ・履歴、移行済み GRANT と新規 REMOVE の受領票を、再送フラグ以外は元の応答全体と比較する。次の Ticket 番号と outbox 採番、および旧 SQLite 由来の現行・固定保持版も確認する。初回認可応答までの時間には古い退避を却下した時間も含む。

これは同じ配布・版の**論理バックアップから新規 PG への復旧予行**で、WAL/PITR・媒体損失・失われた JTI・署名素材の移送や、成否不明の要求を解決する手順ではない。受理・コミットの確定境界を証明できない場合、書き手が残る場合、復元や照合が不一致・失敗・時間超過の場合は受付を再開しない。健康応答・版一致だけで再開しない。古い SQLite を再開する経路や実運用の切替は対象外。合成環境の所要時間は実運用の停止許容時間ではない。

## Repository Workdir の SQLite 退避からの変換 (T-1094 #27/#29/#30)

PG v10 の既存スキーマに、旧 SQLite 157 の Repository Workdir 登録・作成/削除操作・
Worker 接続・占有予約・管理接続操作を転記する。全6表の列と行を照合し、削除後に残る操作、
解除済み接続、未確定の試行と所有者、作成時と現在の checkout を区別する。移行は外部操作の
再実行でも認可でもない。外部/Workspace config grant、非空の作成用 credential candidate や
その他の対応外共有データを含む退避は加工せず停止する。Runtime 側の checkout・
Session は共有表の変換対象ではない。

上記の隔離 `postgres_catalog_startup` の `workdir_import::`（`e2e,postgres-catalog-validation,fixture-support`）を
使う。`YOI_RUNTIME_DIR` は新規の私有ディレクトリ、`YOI_E2E_SERVER_BIN` は候補製品を指定する。
`YOI_E2E_LEGACY_WORKDIR_SERVER_BIN` に旧製品 binary を指定でき、省略時は候補製品の SQLite 経路を使う。
実 Runtime とローカル Git は試験専用。旧製品停止と確認後に新しく Backup を作成し、隔離 PostgreSQL に
転記・別接続で照合する。再起動後も Workspace の既存一覧は保存済みの情報を読み、信頼未確立の
Runtime を使った詳細へのアクセスは許可しない。処理済み削除の登録を復活させず、結果の確定に
失敗した削除を再送せず、試験中に旧 Runtime への通信が増えないことを確認する。

通常の Worker 接続・解除と別 Worker の退役を行った同じ未加工退避では、Workdir と失効の記録に
加え、退役の計画・完了・監査・アーカイブ受領票も別接続で照合する。観測は採用済み v10 の
`legacy_worker_registry_observations` に一度だけ取り込み、移行時に現行の状態や権限にはしない。
現行の選択済み Runtime からの観測だけが鮮度を更新し、観測不能でも最後の JSON を保持する。
`sqlite_workspace_import::workdir_six_tables_preserve_saved_authority_boundaries` は別の合成試料で
6表すべてを非空にし、接続 ID・取消済み grant・解放履歴・占有・未確定の管理操作を照合する。
これらは実 Runtime の復元、実データの変換、または本番切替の証明ではない。

## 旧 Drive grant を含む退避の切替・論理復旧 (T-1094 #23/#34)

`legacy_drive_import::` は旧製品 `6d5912b5e` の通常 API で合成 Workspace・Worker・ファイルを作り、旧式 Drive grant を発行・取消する。この旧製品は SQLite 154。旧 listener を止め、合成ライブ DB のみを採用版の通常の SQLite `migrate` で 157 へ更新する。更新後の読み取り専用 preflight を通った DB を Backup API で退避し、その退避の行・ledger は更新・加工しない。旧 grant の `revoked=false` も監査上の元の値であり、現在の Worker や Subject に操作を許可しない。採番は現存最大 ID から推定せず、旧 `sqlite_sequence` の有無と値をそのまま保存する。PG での grant 発行には使用しない。

前節と同じ隔離環境・feature・低並列設定で、`YOI_E2E_SERVER_BIN` に新製品、`YOI_E2E_LEGACY_DRIVE_SERVER_BIN` に上記旧版の別ビルドを指定する。`pg_dump` / `pg_restore` を含む固定 PG 配布を PATH に用意し、`--test postgres_catalog_startup legacy_drive_import:: -- --ignored --test-threads=1 --nocapture` を有限時間で実行する。別接続照合・物理配置の検証後に共有 SQLite だけを別の位置に保全し、旧専用ストアと blob を同じ位置に残す。PG の再起動と空クラスタへの論理復元では、旧 API の監査結果、Drive の node・受領票・ファイル内容を正規の読取経路で確認する。これは合成環境の論理復旧であり、専用ストア自体の障害復旧や実稼働の切替を立証しない。
