# T-921 #245｜Server・Runtime・Worker の通常 lib 3対象

**n1・2・3 は P → R（いずれも改善候補あり）。** [#243 時点](README.md)からこの3行だけなら **R +3、P −3、U ±0 → 126/4/15**。残 P は7・26・29・53。番号は [#239 の145行](inventory/review-coverage-fc9a1488a.json)の `rows[].n`。旧表に直接足さない。n3 は旧 U から [#241](review-runtime-241.md)で P になり、#243 の停止応答の再確認後も3行とも P だった。

[判定基準](review-coverage-fc9a1488a.md)の R は、**対象全体を故障の種類と共通の準備に分け、どの接続・入力・待機が必要か、どの反復を短縮候補とするか判断できた**という意味。今回の第一候補は、Server の同じ認可表で要求ごとに作る Router、Runtime の遅着応答を作るために待つ通常期限、Worker のツール公開判定に使わない応答を作る DB。短縮量は未測定、いずれも未採用。

## 対象と測定の境界

判定基点 `b4615b0a7cd839766ceac3f0c8c5534585595e62`。再利用したのは [#243 の通常 A3](cost243.md) `5712419c8cbce0f4f62d9826c50f9bc3d9fef485`（基点との差はこの報告群の4文書だけ）。Linux、通常 features、準備済み、`env -u LD_LIBRARY_PATH deno task test --jobs 16`。`target/normal-tests/2026-12-16T14-01-44.365Z-02f9d492-c049-46e4-a684-ea56830d8b26/` の `inventory.json` の binary 0–2 を `summary.json` の `inventoryRef`、実行名、各 stdout の選択名と結果に照合。Git 等の出力が名前と `ok` の間に入るため同一行末だけでは数えない。旧表 `membership.run` の06:40:35との集合差は脱落なし、追加は n1 の pending 書込失敗と n2 の混雑時 Shutdown 各1。n3 は同一。各 binary 内の選択名重複なし。

|対象（各 `[lib]`）|選択名 / 成功 / ignored|モジュール数|shard 数|延べ秒|最長の本と秒|
|---|---:|---:|---:|---:|---:|
|n1 `yoi-workspace-server/yoi_workspace_server`|2450 / 2403 / 47|252|154|8378.099|104：101.655|
|n2 `worker-runtime/worker_runtime`|978 / 976 / 2|93|28|447.426|1：29.200|
|n3 `worker/worker`|1640 / 1640 / 0|184|46|173.211|31：10.146|

3対象の228本で失敗・取消・timeout・未到達なし。ここでの秒は **shard プロセスの経過**。以下 `s` は対象内の1始まりの番号。各本は libtest 1スレッドでも内部の task・子は重なり、複数の本が並行する。3対象の延べ8998.737秒は CPU 秒でも、通常434本の実行614.204秒・総経過616.579秒から引ける値でもない。開始終了の個別 case 時計や準備だけの時計はこの集計にない。#17・18 の旧約1200秒、群を外した際の全体差、別回の詳細診断とは区別する。新規実行なし。

**照合単位。** 選択名の末尾の関数名を除いたパスをモジュールとした。各 `crates/<対象>/src/` のテスト関数本文を抽出し、呼出し・入力反復・待ち・検査を群ごとに照合。通常の関数名で一意に引けたのは順に2368・977・1640。残りは次の通り。表は子を含む排他的なまとまりで、数字は ignored 込みの選択名数。`tests`、`_tests` は適宜省略。モジュール名と物理ファイル名は必ずしも同じでない。

- n1 の81名はマクロ。`server/tests/` の `memory_native_authority_tests`・`session_registration_binding_tests`・`chat_binding_tests` 各16（親と子）、`session_embedded_binding_tests` 4、`subjektiv_journal_tests` 12、`worker_lifecycle_connected_tests` 9、直下の `server_session_binding_tests` 8。別モジュールの同名の子は親の指定と組にして扱った。
- n1・2 各1名は `tests/support/restore_environment.rs:103`。パス欠落、外部への差替え、親遡及を資源アクセス前に拒否する小表。両方に組み込まれるが、各入口の隔離を残す。
- n1 の ignored は子用40と、明示の Web 接続5・実モデル1・計時用1。n2 は冷起動の子用1と外部の承認済み資料用1。親が `--exact`・`--ignored` で起動する子は親の費用に入り得るが、通常の直接成功に加算しない。明示経路の実行・速度は未確認。別 bin・結合 target は含めない。

## n1　`crates/workspace-server/src/`

**全ケースに共通の高価な起動があるわけではない。** `server.rs:64767–64816` の `test_api` は記録用実行 backend を使うが、`test_api_with_attachment_execution` は実行所有者による接続観測と取消が必要で、モデルだけを代替する。前者の直接呼出しは通常関数の247本文、`test_api_with_recording_backend` は85本文に現れる。間接呼出し・ループを含む起動回数ではない。別モジュールの `Fixture::new` を同じ処理とみなさない。

`test_server_config`（56116）は一時領域に DB・データ・組込み Runtime を分け、ローカルの Git ソースを登録する。`new_api_fixture`（5263）→ `store_test_support.rs:9–75` は新規だけ検証済み空 schema をコピー。接続ごとの設定・executor、`connect_prepared_fixture` の物理 DB 所有確認、4883 の所有者・Workspace 登録を通る。既存ファイルは `store.rs:3202` の通常 open と Startup。`server.rs:64726–64765` は trigger 欠落を再起動で検出する。別の Feature DB も空とは限らない。[#241 のコピー変更](cost241.md)と [#243 の所有確認共有](cost243.md)は不採用。復旧の一括省略や再試行のたびの初期化では故障を隠す。

|モジュール群|名|本文・補助処理から見た主担当と重複判断|
|---|---:|---|
|auth、authority（ticket_browse 含む）、launch_policy、policy_config、subject_policy、skills、content_history、ticket_item_checker、ticket_browse_performance、restore_test_environment|64|Cookie と token の競合・使用記録、別 Workspace の閲覧拒否、起動・権限の縮小、履歴と検査入力。ヘッダや型の小表と `seeded_store` の実 membership・割当再読を分ける。閲覧計時を通常の根拠にしない。|
|config・config_source・config_adoption・configuration_failure、profile/prompt/runtime_settings|98|仮想パス・設定源の読込、schema 合成、保存 head と採用済み権限、toolchain 更新・失敗時の不変性。`config_adoption_tests.rs:67` 等の DB は同じ入力でも採用前後が違う。純粋な読込失敗表に HTTP は不要。|
|repositories、repository_access/failure/source、resource_broker、workdir_create_operations/removal|60|鍵・信頼先、lease と一回限りの取得、改変した handle、作成・除去の再送と失敗分類。`test_service` の鍵素材生成と保存済み紐付けは別。署名・期限・消費済み状態の共有不可。|
|hosts、runtime_subscription、worker_projection/source、workspace_subscription、observation|124|埋込みと `serve_mock_http` の遠隔を区別。拒否・応答喪失・切断、復帰時 cursor と投影、同一 Worker の本人性を検査。HTTP 応答表と実購読の失効・再接続は統合しない。|
|plugin_binding/catalog/data/delivery/https/plan/receipt/service/settings|142|manifest・権限・送信先の事前拒否、設定と pin、実トランザクションでの配信・重複防止・失敗保存。`plugin_data/tests.rs:946` の大入力や `plugin_https/tests.rs` の接続前拒否を Controller ごとには反復しない。|
|workspace_catalog/deletion/drive_host/signing_identity、backend_job・host_effects、retention、db_executor|116|一覧・削除前検査、署名帰属とファイル、Job 原因・効果、除去計画→実行→再取得、DB 入場・排出。`workspace_deletion.rs:1578` の確定と rollback は他案件の保存・不変制約復活を実 DB で比較するため分ける。|
|store 全域|323|`store::tests` の assignment/delivery/notification、membership、予約初期化、結果適用、旧 Objective・外部 Session・schema 収束に加え、Job 入力/復旧、managed workdir、enrollment、所有者、削除・引渡し、Ticket/Worker 分離、作成失敗、test_support。`tracking_store_fixture` と `delivery_tracking_fixture` は各38本文。ルーティングの読取専用性と配送後の ACK は別。下記の投入だけ分離可能。|
|server の `tests` 以外|117|`db_execution_tests` の入場・ロック中断・署名済み返信、Job 復旧原因、drive、failure_boundary、managed_workdirs、notification_delivery、plugin 診断、service 権限、Session 登録、Subject/Job/Journal の入力制限、Workdir 認可、Worker 起動・管理・操作、Workspace 入場/設定。`server_residual_execution_tests.rs` の保留中検査は SQL の開始前・開始後で取消効果が違う。単に時間を詰めない。|

次は **`server::tests`**。直下300名には `server.rs` 内だけでなく同じ名前空間に取り込まれた試験も含む。

|直下・子モジュール群|名|接続を残す理由と見直す準備|
|---|---:|---|
|直下のみ|300|`server.rs:57869` の scoped REST の本人性、Ticket・queue・MR・Orchestrator、設定・実行元、Subject/Memory、Runtime・Workdir・cleanup を横断。`44858` の外部 WS ポンプ、`44736,44771` の操作/取消配送は実接続、2秒は受信上限。各ルートで Git 履歴が要るわけではない（下記）。|
|api/auth_logging、attachment_failure、startup_result、passkey_security、runtime_enrollment、hosting_authorization、workspace_admission/membership_api/config_integration、configuration_adoption_http_integration、value_profiles|168|認証器・追加コード、管理者失効、署名と追加権限、設定編集の ABA・失われた確定応答、原因を秘匿した失敗表示。`705579834` の `api_logging_tests`（s140）は削除前 pending 書込拒否→原因伝達・修復後再試行。[読取拒否や削除後の復旧](f01-241.md)では代用できない。|
|assignment_delivery/start/tracking、ticket_browse/case_signed/evidence/related_workers/tags/worker_claim/worker_launch、notification_source_authorization|134|明示の担当・起動と関係履歴を混同しない。Browser・署名・Tools から同じ正本を読むが、再割当後の旧 receipt 拒否、通知の受付と処理、証拠と判断の分離、タグ・閉鎖の競合をそれぞれ検出。再送前後で別 DB にしない。|
|subject_authorization、subject_deletion/notification_recovery/permission_policy/spawn、shared_subject_permissions|296|本体・core・委譲先、Chat、Memory/Journal、staging、登録、Worker 操作・通知・Ticket/MR と親関係。保持中の鍵交代・同鍵再有効化・ABA と現行の正例、domain lock 順、権限変更後の非開示を実際の入口で確認。`worker_lifecycle_connected_tests.rs:668` の9障害は自動配送での親の観測。`chat_tests.rs:1891` は通常でも Deno の Console 受付判定を通す。子の隔離・期限は残す。|
|backend_job、subjektiv_jobs/journal/memory_journal、feature_initialization_connected|176|Job の予約・試行・通知・回収、Journal の適用・消去・immutable 入力・再開、Browser の頁と権限、復元時の供給拒否。`job_application_tests.rs:611,724` の複数頁と checkpoint 以降の再開は別。`d5e028623` 後の所有者返却と通知失敗の保存を待つ。|
|plugin、plugin_controller/delivery/host/remote_controller|112|Owner の永続効果と実 Controller、署名 remote・embedded、データ・送信・再開を接続。`server_plugin_service_runtime_tests.rs:1758–1829,2137–2141` は acquire 中の確定/失効と実 pump を分離済み（`931019f6c`・`6210459d4`）。全条件×両 transport を再導入せず、失効後に ACK や情報が出ない検査は残す。|
|command_transport、external_checkout/grant_failure、logical_provider_factory、managed_workdirs_connected、restore_workdir、repository_http_contract、workdir_capacity/delegation/session_close|97|実接続・権限変更・処理中 close と応答喪失後の照合。`server/logical_provider_factory_tests.rs:234` と `mr_source` は実 Git・接続世代・alias・権限と実際のソースを照合。`e92ba4235` の切断通知後に再接続する順序、`external_grant_failure_tests.rs:3585,3960` の未確定時非再送と再利用先の保護が必要。|
|core_worker_creation、drive/api/web_roundtrip、embedded_connection/owned_execution、protocol_backpressure、restored_parent_control、selected_session_subscription、worker_cancel_operation/drive/identity_lookup/launch_policy_api/list/operations/protocol/registry_access、workspace_protocol_backpressure|123|一覧/操作の対象・世代、取消の再照合、Controller 所有、購読切替・遅延、ファイルの実バイト/CAS と最新権限。`drive_web_roundtrip_tests.rs:372` の通常 HTTP と410の明示 Web は別。キュー飽和や要求の再送を readiness 待ちと取り違えない。|

### n1 の短縮判断

1. **先に同じ fixture 内で Router を一度だけ組む比較。** `server/tests/subject_authorization_tests.rs:101,578` は `check` のたびに署名を作り `build_router(api.clone()).oneshot`。s39（64.952秒）の1997–2066だけで付与3表記 ×（同一3＋不存在1＋別 Ticket 6＋他 Workspace 1＋別種2）＝39要求。272–405 の本体作成・登録と設定変更が済んでからこの表内だけ `clone().oneshot` とする案。割当の切替、要求ごとの新しい署名・拒否識別子、応答全体の非漏洩比較は維持。設定差替え・再起動をまたがない。Journal の7576付近には同一 Router 利用例がある。
2. **Git を比較から外せる範囲は狭い。** `server.rs:60981` は init・config 2回・add・commit。`70565,70596,70673`（s18/139/102）は署名付き欠落応答、ETag 再検証、実 loopback での digest と改変拒否。ここだけ一時ディレクトリと登録は残して履歴生成を外す比較候補。起動時の repository 観測や profile 内容が変わるなら不採用。MR・checkout・複数 branch による同時委譲では使わない。
3. **大きい入力は件数と作り方を分離。** s57/58（95.324/101.159秒）の `chat_messaging_tests.rs:383,831` は200通知の遅延、210件の圧迫、203件から最新100件→旧頁→同時追記（`305ba5865`）。通知の合流は既に `0a683769d`。確定済み履歴の投入だけを測り、保存 sequence・ページ境界・ライブ追随が一致する場合に限り一括準備を比較。`notification_routing_tests.rs:51` の260件は既に一括。`runtime_enrollment_store.rs:553,603` は100/1000上限まで本物の申請・判断を反復する試験と、既存999件を直接入れて期限回収する試験。後者に前者を置換すると上限直前までの受付と再送を失う。`store/schema_convergence_tests.rs:198–488` の旧形状・失敗時 DDL rollback と再 open もテンプレートに寄せない。
4. **復旧経路は維持。** `subjektiv_journal_tests.rs:568,1097` の合成 capture と実 Session＋pin を分け、`5269` の除去段階×再送/再起動は同じ正本で途中失敗→消去→再計画を検査。`f3fe03b31` で入力は調整済み。`subject_lifecycle_notification_tests.rs:365–411` の確定後応答破損と `backend_job_tests.rs:1731–1774` の配送失敗後の同一 ID・ACK は別。最大 s104 にも Job、外部 grant、登録、公開、除去、通知等が混在し、最長というだけで復旧処理を原因としない。

## n2　`crates/worker-runtime/src/`

**復旧を試すには「再起動したように見せる」のではなく、何が既に保存・公開されたかを固定する。** `runtime.rs:12866` の `runtime_and_backend` は84本文。操作を数える `TestExecutionBackend` と bundle を用い、実 Controller の証拠ではない。`worker_backend` では実 backend・専用 FS・モデル代替、`restore_candidate` では `Fixture::no_model` を使う準備もある。入力保存や起動済み Controller が不要な拒否条件だけを軽い側に置く。

|モジュール群|名|検出責務・準備と重複判断|
|---|---:|---|
|auth、identity、workspace_issuer/request、worker_source、config_bundle、catalog、profile_archive、resource、execution、interaction、session_public、ssh_host_key_probe、startup_observation、restore_test_environment|90|署名・経路・失効と本文束縛、構成と archive の同一性、資源応答・公開範囲・起動原因。`worker_source` の loopback と署名前の局所規則は別。`workspace_request.rs:763` は初期期限20msより遅く応答させ、実 blocking client の期限解除を検査。固定40msを単純に除けない。|
|attached_workdir、working_directory|123|opener の遅延取得・補償、監査、容量、管理ソース、操作 replay、Git 実体・占有・公開・cleanup。`working_directory.rs:3555,3634–3807,4066` の clean repo から remote と手元の ref をずらし、包含・SSH agent の寿命を検査。`publication.rs:1091` は途中出力を完了扱いしない50msの負例。純粋な出力上限表と分離済み。|
|fs_store、retention|126|将来版拒否・移行・壊れた backup、Memory 廃止と初期化、凍結 archive、旧除去・pending 発見。`e4464b2b0` 後の `fs_store.rs:2672–2712` は大量の escape で小書込の集約、短い drain と途中エラーで Drop 再試行なし、元ファイル不変を別に検査。実削除・再読は下記の通り。|
|runtime|251|生成失敗・rollback と再照合、scope と source、入力/通知、観測 snapshot と後続、durable Cancel、停止・復旧・削除の排他、外部 Session と trusted removal、容量。`runtime.rs:15001,15904` は先行処理を gate で止め、後発を別 thread で動かす。100msだけでは後発の入場を証明できない。待機列到達を確認できる場合だけ置換し、削除拒否・古い復旧観測の拒否・新観測で1回成功を残す。|
|http_server|108|管理 API、添付同期、create 再入、Cancel、実 command の受付と出力、容量、Workdir 診断・close 中の操作、WS 再接続。`session_material_tests` の署名・scope・Session 開示と Job 除去は実ファイルと HTTP の接続が必要。欠落/他者 receipt、部分消去後の再開、旧成功の照合は同一の正常削除で代替しない。|
|worker_backend|280|受付・入力確定、起動原因、遅延 Workdir、routing、初期化・Memory 廃止、spawn、private log、通知、除去・接続解除、再接続と候補公開。`worker_backend.rs` に含まれる別ファイルも対象。下記の各段階で再実行の可否が違う。|

### n2 の待機と再準備

- **先に実時間の観測期限を切り分ける。** s15（25.536秒）の `worker_backend/tests/command_admission_tests.rs:436–546`（`7b8326d03`）は `BlockedPoll` 到達と Running を確認し、Cancel を `Unconfirmed` と記録してから解放する。`worker_backend.rs:194,5614` → `worker_backend/command_admission.rs:22` は通常10秒。s22（13.440秒）の `worker_backend_reconnect_tests.rs:586–708`（`03aee1fcf`・`4e051c4c6`）は同期を塞いで実 open を失敗させる。`worker_backend.rs:7235` の Condvar は5秒。いずれも数字は設定値。開始や後処理の予算でなく、遮断確認後の観測だけ短い試験用期限とする比較候補。前者は遅着 ACK・同じ要求履歴・次 run 非取消、後者は旧宛先失効・同じ Controller と task・途中新規入力の再投影、双方で失敗時の gate 解放と join を条件にする。
- **起動と cleanup の時計を混ぜない。** `worker_backend_restore_failure_tests.rs:1570,2333,2439,2526` の遅延中の権限取消・停止競合・失敗確定の書込位置を残す。2047 の5秒設定と、cleanup 入場後の250ms実待ち（`fdd3a0b19`）、保留中の再要求は別。再要求ごとに5秒消費とは推定しない。s24（26.750秒）の未受理 ACK の9秒は仮想。`bba738983` の一致後だけの短縮と、`5712419c8` で追加された [512通知下の専用 Shutdown 返信](stop243.md)は別。受付、終了報告、全 join、Feature 後処理のいずれも省かない。D1 の409との同因性は不明。
- **Git だけを外す対照。** 同 failure の `with_seed:256–312` は常に `g` に5コマンドで履歴を作るが、`pending_head` は初期添付なし。966（s1）は未作成の head を本物の修復で一度だけ作り、再準備拒否後も同じ Session を保つ。ここだけ生成を省く候補。1113 は後から割り当てるため残す。`worker_backend_restore_publication_tests.rs:222,453,576,1547,1731` では未確定候補の破棄と確定済み候補の同一性、activation 前の receipt 不在と自律完了後の accepted（`eb44e2c0d`）を区別。再要求で完了を促す簡略化は不可。`worker_backend_restore_offline_process_tests.rs:352` は別プロセスの初回利用、接続復帰、二重使用拒否を担う。子の終了・出力回収を残す。
- **大入力と二世代は維持。** s1 `retention.rs:5385` は `c4d51b1f9` で一括投入済み。1 MiB ×257の個別に読める記録、256 MiB 超、元の消滅、公開読取と同じ receipt を保つ。5798 の旧入力変換後の二度の起動は移行の再適用を検出。`403bd1b40` 後も親消去と外部子の残存を別に見る。s27（28.042秒）の `worker_backend/sub_worker_runtime_recovery_tests.rs:578` は metadata・manifest・log の欠落/破損6通り×2世代。親・健全な兄弟と壊れた bytes の不変を確かめ、983 は未公開の実 registry 一時ファイルの扱い。健全な共通データを変異後に再利用しない。

## n3　`crates/worker/src/`

**同じモデル代替でも、入力の投影とコミット後の再開は別の故障を検出する。** `Worker::new`・`minimal_manifest`・注釈付き Engine と `FsStore` を組む群、`FeatureRegistryBuilder` に module を設置する群、`ToolExecutionContext::direct` と記録 client だけの群を分けた。後者の署名や保存を上位の実接続成功とは扱わない。

|モジュール群|名|検出責務・必要な準備と重複判断|
|---|---:|---|
|authorized_workdir、checkout、file_operation、fs_view、paste_artifact_tool、skill|63|実パスの解決・権限上限・入力由来、添付とファイル読取、行・UTF-8・出力制限。`file_operation.rs:568` は入力超過と escape 後超過を区別。`6080eb9f9` 後の古い checkout は provider 観測前に拒否。|
|worker、bootstrap、compact、hook、in_flight、interrupt_prep、job、backend_job、model_client、profile_manifest、prompt、segment_log_sink、session_capture/history、shared_state、shutdown_after_idle、startup_failure、subject_release、subjektiv/metadata|385|`worker::build_summary_prompt_tests` 配下は要約だけでなく復元候補・起動失敗時回収・構成・保護入力・Job 供給も含む。`worker.rs:19078,19884` の rewind 後の再起動と失敗点×供給元交代、`startup_failure.rs:617–716` の保存結果不明と主因保持には実保存が必要。圧縮の token 見積り・prompt 変換の小表には不要。`65edd214e` の投影失敗後の停止を正常完了にしない。|
|controller、ipc、peer|126|`controller_commands_tests.rs:788,829,1056` の大量の別 ACK、同じ受付の再生、失効後の遅着、protocol snapshot/後続の重複、通知保持と解放拒否。`c9056120a` の FIFO と n2 の実停止を分ける。`controller.rs:5290–5438` の50msは Running を保つための模擬完了。処理済みを確認できる正例から gate 化し、未通知・二重受付なしの負例は待ちを抜くだけにしない。|
|internal_worker、runtime、spawn|170|割当 lock・衝突・失敗確定、子の権限継承、公開と未公開、保存 registry・pending の再開、名前再利用と停止済み子孫の区別。`spawn/tool` の環境・保存試験は再 open と `wait_until_idle` を区別。`8897a3690`・`7906e298e` の観測保持、`6c09e1978` の親の通信権限を捨てない。|
|plugin、wip|168|`plugin/service/tests.rs` は実 Component と driver、Owner は台本。n1 の永続効果とは別。WIP の mount・binding・祖先、互換 schema、Bash 出力・checkout の実 HTTP、`wip.rs:6768` の MR 役割別認可。`checkout_wip_tests.rs:1627,1641` と `checkout_http_tests.rs:1077` は同じ2種の過大文字列×write/edit。共通 helper がローカルの変更不可を、後者が正常 Read 後だけ provider に変更1回を検査。904 の終端再送・4 MiB 境界も残す。|
|feature の builtin 以外|115|登録・contracts・permissions・invocation の停止/再開、background の世代交代・取消と回収、MCP stdio。`feature/background.rs:1253–1338` の競合各100試行は登録の前後を固定する probe 比較候補。301秒は仮想。`feature/mcp.rs:1990` は shutdown future を落としても子を再回収できる検査。CPU を回す shell を待機型に替えるなら子孫を残さず同じ Pending と再試行を確認する。|

次は **`feature::builtin` 613名**。場所は `feature/builtin/` 以下。

|モジュール群|名|検出責務・必要な準備と重複判断|
|---|---:|---|
|drive、manage_workdir、workspace_config、resource_projection|183|lease・remount・実 bytes、生成 API/Tool/WIP の失敗伝達、保存時の再認可、要約と全文。`manage_workdir/tests/http_failure_tests.rs:510,640,1079` の壊れた付加情報の組合せは decode 層と重なる。入口ごとの主因・欠落・未知結果と `workspace_config/attach_failure_tests.rs:188` の非再送は残す。s31 の `drive/backend_tests.rs:518` は仮想期限。|
|ticket、merge_request、native_contract|188|割当公開/追跡・通知診断・親・タグ・結果、権限と CAS、MR の所有/公開/照合。`bb5634923` 後の別 Ticket 拒否は下流呼出し前。`ticket/tags/tests.rs:455,604` の実 HTTP と再読、`merge_request/native/publication_tests.rs:68` の異なる入口からの再送一致は単なる入力表と別。|
|manage_worker、sub_worker、worker_observation、workspace_worker_discovery、session_explore、task|109|自己/他者の履歴範囲、観測 token、再利用した名前の旧参照拒否（`manage_worker.rs:4755`）、タスクの記録、子 registry の確定・再読。`sub_worker/persistence.rs:1190` 付近の入力検査と実 rename 障害・排他を分け、後者のディスク同期を残す。|
|journal、memory・lifecycle・staging_output・surface_lifecycle/output、subjektiv_chat/initialization/memory/session|122|提供元の世代、Job 入力と記録、実行/stream 失敗時の秘匿・上限、発行と停止。記録 client、ScriptClient、実行 task の結果・取消状態を共有しない。`journal.rs:1138` の中断後の join と surface の仮想時刻を区別。|
|backend_diagnostic、backend_job_input/result、bash、flow_transition|11|原因の投影・Job 入出力・Tool 登録と検証 Worker の遷移。`flow_transition.rs:958` 以降の即時と複数 turn は終点が同じでも途中の継続を検出。ここは準備削減の優先度が低い。|

### n3 の短縮判断

1. **不要な DB を先に分離。** s16（3.196秒）`ticket.rs:3073` の5権限は公開名を調べるだけだが、`decision_client:2927` が毎回 tempdir→SQLite→create→show→JSON と進む。要求が来たら失敗する client で十分。3484 の判断表は実レコード由来の不変部分だけ再利用し、状態・記録先は個別。schema、2回の実行、4要求の照合を残す。
2. **入力の複製を減らす。** s38（1.709秒）`resource_projection.rs:1636` は10バイト語×10万を履歴20＋報告20などに複製。1000イベントと全文 post の保持・切詰め拒否、大本文でも summary 不変を残して、反復配列の代表以外は短い固有の漏洩検出文字列にする比較候補。`ca8aac031` の移行由来・null/空区別は別。s24（3.540秒）`memory_surface_lifecycle.rs:1145,1277` は失敗6種×stream 有無。`prompt/catalog.rs:395–419` の digest 検証・全テンプレート構築は同一組込み入力なら試験内で共有候補。差替え可能な holder や失敗状態は共有しない。
3. **履歴の大きさではなく継続の反復を比較。** s5（9.669秒）`worker_flow_capture_tests.rs:217` は `c4d631e4c` の採用済み証拠と `d9132c110`・`e8819c9a6` 後の capture/圧縮を接続。40回の継続だけを減らし、36×512 KiB の本文、16 MiB 超の encode 拒否、圧縮前後の証拠、未採用末尾・他 Session・未確定と検証中追記の除外、再取得と復元は維持。s30（10.090秒）`worker.rs:15223` の75msは停止失敗中の進捗と回収権限を観測する負例で、この案の対象外。

## 比較の限界

未割当の選択名・判断を保留したモジュール群はない。これはモジュールと共通 helper 単位の判断であり、全関数の全履歴の逐行監査でも、依存先全テストとの一対一の同値証明でもない。特に s57/58 の投入、s15/22 の待ち、s5 の保存が各本の何秒を占めるか、競合・末尾への影響は未分離。候補ごとに同じ選択名・順序・隔離で準備と本処理、待機と回収を分け、単独の対照と同じ16枠の通常全体で反復比較する必要がある。保証を担う入力・接続を外した診断と、準備だけを替えた採否比較は別に扱う。
