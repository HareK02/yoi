# T-921 #245：通常の Rust 8対象の効率判断

**n7・26・29・53 は P → R、n15・31・41・61 は U → R。** [#239 の旧145行](inventory/review-coverage-fc9a1488a.json)に [#241・243 の追補](README.md)とこの8行だけを適用すると R/P/U は 123/7/15 → **131/3/11**。他の判断は更新しない。[Rの基準](review-coverage-fc9a1488a.md)は対象全体について、どの故障をどの接続で検出し、準備・入力・待ち・重複をどう扱うか判断できたこと。保証の十分性、実行成功、改善の採用とは別。

**比較を優先するのは n26 の同一分割内の OpenAPI 再構築、n7 のページング前の個別登録。** 前者は全5分割に複数の生成箇所があり、後者は同時刻の境界を残して減らせる入力が特定できる。n7 の延べ秒が最大だが、復旧の再起動や失敗後の再読まで共通化できる根拠はない。n53 は時間による並列判定の改善が先。

## 判定版と再利用範囲

判定版は `b4615b0a7cd839766ceac3f0c8c5534585595e62`。旧表の `rows[].n`、対象名、`binaryIndex`（表の i、0始まり）から、旧06:40:35と今回の `inventory.json` の選択名集合を照合した。8対象とも増減・重複なし。`fc9a1488a` からこの7 crate で変わったのは n29 の `local/command_transport/tests.rs`。依存先の変更有無をその比較だけから推定せず、成否・秒数には [#243 通常 A3](cost243.md) だけを使った。

| n | 対象 | i | 選択名 | 分割数 | 延べ秒 | 最長の分割（1始まり）・秒 |
|---:|---|---:|---:|---:|---:|---:|
| 7 | `standalone/standalone[lib]` | 6 | 202 | 6 | 177.343 | 1・33.814 |
| 15 | `tui/tui[lib]` | 17 | 365 | 11 | 0.258 | 7・0.114 |
| 26 | `server-api/server_api[lib]` | 25 | 177 | 5 | 22.303 | 2・4.630 |
| 29 | `workdir/workdir[lib]` | 26 | 225 | 7 | 1.720 | 2・0.536 |
| 31 | `manifest/manifest[lib]` | 24 | 253 | 8 | 0.727 | 8・0.153 |
| 41 | `agen/agen[lib]` | 33 | 228 | 7 | 0.906 | 6・0.483 |
| 53 | `agen/parallel_execution_test[test]` | 53 | 48 | 1 | 2.537 | 1・2.537 |
| 61 | `protocol/protocol[lib]` | 50 | 110 | 4 | 0.036 | 4・0.011 |

- `target/normal-tests/2026-12-16T14-01-44.365Z-02f9d492-c049-46e4-a684-ea56830d8b26/`、Linux、通常16並列、warm、`5712419c8`。判定版との差は報告4文書のみ。`summary.json` の `inventoryRef`・実行名と各 `*.stdout` を照合し、49分割で **1,608名＝1,602成功、失敗0、ignored 6（n29）、timeout・取消0**。`should panic` は結果行の注記で名前に含めない。
- `seconds` は起動込みの分割経過秒。丸め前の合計205.829は並行する実行枠の延べ時間で、全体の経過616.579秒から引けない。どの準備に何秒、候補を外せば何秒減るかはこのログでは分離不能。以下は静的候補で、新規実行・効果測定なし。
- 全選択名を定義に対応付け、モジュールごとに本文の入力・観測点と共通の補助処理を調べた。n41 の同名13件は `scheme` 別の `request.rs` に区別した。以下は `crates/<crate>/src/` 基準（n53 は `tests/`）。判断単位は同じ準備と故障を持つ群で、全assertの逐語監査、依存実装の全分岐、全製品callerの列挙、別feature・別targetの網羅ではない。件数はこの実行の選択名で、ループ内の条件数を加算しない。

## n7 standalone｜再openで維持する状態と、再開を許す証明を分ける

**[前回の残り](review-cli-243.md)のうち、同一の dispatch 保存確認には重複がある。一方、移行、停止の証明、Journal の引継ぎは初期状態が異なる。**

- `job_store` 46（本体30、移行8、復旧7、開始拒否1）。`job_store.rs:1307,1668–1697` の要求・一時SQLite・予約→dispatch で、同一再送と変更衝突、サイズ境界・JSON null、結果・失敗添付・消費確認、取消と遅着、再試行・直列化、入力回収後の非復活を検査。SQL失敗で予約・結果・再試行が部分確定しないこと、別接続＋Barrierで上限と単一予約を守ること、旧WAL読者が残る物理消去失敗（:1901）は単一接続の正常終了で代替できない。開始拒否は実行情報の欠落から推定せず、拒否記録の原子性を見る。
- `463bfd1d0` 以後の `job_store/migration_tests.rs:41–` は8/9から廃止対象だけを除き、存続行・制約・拡張参照・triggerを再読。外部参照、未知列・競合trigger、不正な存続要求、版なし非空DBは破壊的更新を拒否。旧bindingと不透明な入力中の同名キーは扱いが逆。`bdf1864d3` の未来stepは失敗後のrollback・再試行・二重適用防止であり、完成DBの複製では証明できない。
- `job_store/recovery.rs:231–` は書込競合の解消、予算枯渇時の義務保持、解消後の自律再開を分け、再起動時に結果・実行・所有者のどれが欠けたか、古いrun・digest・試行の拒否を確認。**統合候補**は :573 の現行schema単独再open。:227 の要求は本体と同じで、`job_store.rs:2340–2378` も同じ上限8でdispatchし、再open後の全体等値、未解放、遅着・再試行・再dispatch拒否、再々読まで確認する。後者の名前に反して期待値は `Pending` / `Dispatched` のまま。openと明示的な再起動照合を混ぜない。
- `jobs` 22。`jobs/tests.rs:13–151` の台本モデル・Notifyと実Internal Workerで、grantの欠落・別試行・期限、取消後の書込停止、結果保存・ACK喪失後の非再実行、停止待ちを捨てた後の所有を確認。:224–317 の停止hookを塞いだ3秒の `wait` 不成立は容量未解放の負例。結果受理後もFeature停止失敗なら解放不可、通常Worker失敗なら独立の回収確認が可能（:447,508）。`jobs/recovery_tests.rs:35,118,188` は枠1での同一試行再開、設定・保存拒否後の続行、wait失敗後の続行を区別。Storeで回収記録を直接作る試験に寄せない。
- `subjektiv` のJournal以外43（本体22、admission 11、authority 10）。`subjektiv/tests.rs:28–114` の候補・grant・失敗済み試行から照合。`d754ee550` の時計分離後も実SQLiteのBusyと再試行枯渇を残す。:614–649 のtrigger解除後250msは恒久制約違反が `Blocked`・1回のままという負例。仮想化なら再試行期限を越え、所有者とDB双方を確認する。`admission_tests.rs:85–174,226–332` は枠占有と新規／復元の解除を5ms間隔等で観測。`authority_tests.rs:517–605` は認可後・変更直前の失効で処分・Memoryを残さない。受付時の拒否で代替しない。
- `subjektiv/journal` 50。`tests.rs:28–178` の `Fixture` はSubject・Worker・実FsStore・非公開prompt・Jobを結び、`adapter` は受付後の保存grantから開始。本体24では入力固定、原本・cursor・逐次receipt、応答喪失、再接続拒否、消去後の遅着を確認。:834–1050 の二世代の停止・解放は共通化できても公開対話からの自動記録と明示起動を残す。:1848 の115追加＋長いUTF-8は原本を退避して保存本文の連続offset・複数Job・回収を検査。:1930 の105追加＋元1件は100件ページを越えた全消去・再読・実行不能と物理残存の検査で別。
- 同 `tests/` の `compaction` 1（`ee6a55ad2`）は公開経路で取消・rollback後の原本と要約の混入を検査。`connected_compaction` 1（`fb4bd19cd`）は :49 の実bootstrapで帰属とWorker側receiptを得て、更新中の要求と保存seedに更新前だけが残ることを見る。通常 `Fixture` の履歴直置きへ統合不可。`handoff` 3 は記録前の解放拒否・停止だけでは占有継続・明示引継ぎ後の一度の投入、`memory_links` 4 は原本削除後の参照、後からの確定、別主体の拒否。起点の作成手順は共有できても旧所有者・原本を一律に残せない。
- `native_admission` 8 は :163,249 の6変更×許可維持／操作失効／機能除去で効果とreceiptを照合し、供給・完了・読取・試行失効も各境界で再確認。`migration` 2 は旧入力と保存権限の拡大拒否、`recovery` 2 は完全／部分checkpointと未確認実行を分離。`reference_retirement` 5 は :103 の `saved_fixture` を既に共有。完了有無・対象Subject、Feature側失敗時のqueueとpin保持、確定後ACK失敗の再適用、汎用Hostの処理範囲、lease・対象差替え拒否で再接続前の状態が違う。可変DB・pinの使い回しは不可。
- `store` 21 は旧Memory移行16を含み、探索だけで実行権限を作らないこと（`4c7162f22`）、同時刻の差替え、二ファイル更新中断からの復旧を実FSで確認。`host` 3・`launch` 2・`unix` 3 はController終了報告の欠落・失敗、入力主体、消去防壁、既定profile、bind失敗前の未作成と別所有者のinode保持を分担（`host.rs:1119–`, `unix.rs:216–`）。実socketは残す。
- `subjektiv_sessions` 12 は `fixture_reader`（:1021）で公開indexの認可・検索・継続、:1475以降でUTF-8とJSON上限・実FSでの非公開情報除外。**準備削減候補**は :1602 の同時刻の個別帰属登録137→101（36回減）。既存1件に加えて同時刻群自体が100件を跨ぐ。後発追加の除外、各応答の上限、総数・集合・終端cursor、Worker配下不変は維持。Journalの本文分割や消去の件数には適用しない。

## n15 tui｜直接の状態更新と操作経路を区別する

**表示の再検査より、実際の操作を通らない弱い検査を先に直す。** `backend_workspace_picker.rs:284` はenumの別variant同士を比較するだけで、キーと作用の入替えを検出しない。選択・更新・作成・取消の入力→返るactionを主担当にする。

- `app` 105 は `App::new` に文字・Eventを直接入れ、送信と下書き、補完の世代、巻戻し、使用量・圧縮、Taskと親子状態を復元。`app.rs:3828` の `submit_and_accept` は同一要求IDで受理を合成。:4029–4158 の履歴は一時ファイルの再読まで、:6724 は同一prefixに戻った後の旧応答排除まで必要。`console` 71 のうち64はキー・マウス、添付の削除権、切断・同一要求再送（`console/mod.rs:2029,2261–`）。:3494 は例外的にAppへ `RewindApplied` を直接入れ、`app.rs:3677` と復元が重なる。旧末尾・使用量消去と副作用警告を保持してApp側にまとめ、実打鍵を残す。
- 残る `console/internal_worker/tests.rs` 7（`c152f880a`）は :97–147 のプロセス内socket対・購読で、子の表示と親への送信、再選択後の旧配信拒否、親を切らない子の復旧を検出。2秒は通信上限。ready/pendingとchannel、Appへの時刻注入を固定待ち扱いしない。
- `input` 44・`composer_keys` 4・`invocation_tests` 19 は編集・表示窓・和文移動、貼付境界の共有JSON、修飾キー、descriptorと補完応答（`invocation_tests.rs:5–123`）で生文字列と選択済みSegment、引数再編集を分離。`command` 15 はregistryと状態別の可否。不正引数（:484,503,541）は表にできるがconsole経由のdispatchは別。`composer_history` 4 の正規化・上限は `app.rs:4088` と端点が重なる。重複抑止は押し出し前、保存形式・再読は実ファイルで確認する。
- `ui` 25・`markdown` 17・`text_selection` 4・`task` 10・`inline_terminal` 2 は固定幅でのBlock投影、spanの文字列化、範囲抽出、Task JSON、改行・構築箇所を分担。選択可能属性と抽出結果は別。`inline_terminal.rs:87` のソース走査は構造検査で画面確認ではない。
- `backend_worker_picker` 15・`backend_workspace_picker` 7・`backend_spawn` 3・`backend_dashboard` 1 は一覧移動、Cursorによる作成対話、起動要求、復旧を担当。Worker側 :990–1111 は実Runtimeと代替backendで応答喪失後の明示確認と同一操作を確認。`standalone_spawn` 11・`standalone_picker` 2・`setup_model` 3・`keys` 3 はTestBackend、実一時保存先でフォーム、旧記録の非破壊選択、設定保存、秘密非表示を確認。`4c7162f22` の探索と実行の分離は n7 の保存側に加えて選択した復元IDの保持が必要。時間目的の一括統合はしない。

## n26 server-api｜正規文書の構築、生成先、拒否理由を分ける

**BP-OC1 の対象を具体化できる。** `lib.rs:4649–4685` は正規化した全graphをJSONにし、各operationのfingerprintを含めてdigestを求め、改めて全graphを構築する。通常選択されたテスト本体からの `canonical_openapi_document()` 直接呼出しは16箇所（分割順に3/3/3/3/4。`lib.rs:13317` は選択外）。全てを1回にできるという意味ではない。

- `lib.rs` の `tests` 72、activation・addition code各1、worker launch TS 2、OpenAPI artifact 7、Workdir診断1の計84。`round_trip<T>`（:15352）は同型のbytes往復。Ticket・MRのCASとauthor拒否、Worker復元の観測と要求ID、Runtime、Skillの由来、Memory・Companion、WebSocketの方向、起動・認証の各DTOを検査。往復だけでは双方の同時改名を逃す。:15484,15503 等は外部JSONの代表値へ寄せ、省略と明示null、202と200、旧経路不在、診断非露出を独立に残す。
- :16061 の生成物全文一致、:16074 のbinary、:16107 の全HTTP認証選択肢、:16314 のCookie・304、:16421 のrepository経路・statusは別。:16445–77 では同じPOSTの認証配列をループ内外で再assertしている。構造だけを見る箇所は同一分割内の不変文書を参照し、不要な `to_json` →再parseを避ける候補。freshな生成・決定性、生成先のbytes、拒否用の個別改変を残す。別processの n30・37・38・40 とのメモリ共有は前提にしない。
- `repository_openapi_typescript` 19。`examples/generate_ticket_api_types.rs:34–` の実入力は保存OpenAPI。:2360,2399 の現行graphからのTicket対象集合・終結投影、:2447–2555 のTicket・Runtime・Repository保存TS一致、operation所有者や参照先を変えた拒否は相互代替不可。`e4bdee358` のFlow観測も `lib.rs:12865` で必要型まで到達することを確認。整数範囲・文字列・配列・閉じたunion・未対応制約の拒否は小さいschemaでよい。:2677,2686 は表にしてもschema内とoperation直下の両方に不正な参照の兄弟要素を置く。
- **負例補強**。`6218c27fb` の追加経路分離と `f17b5212c` の本人確認を併せて読む。`lib.rs:16282` の `handle` 等だけの入力は必須3項目も欠けるため、未知項目の拒否を外しても失敗し得る。:16296 の正常値に1項目ずつ追加し、必須項目を抜く表とは分ける。`web/workspace/src/lib/workspace/auth/hosting-enrollment.ts:58–65` はwhoamiの観測を送り、`crates/workspace-server/src/server.rs:10022–29` は認証した主体と照合する。DTOだけでは後者の欠落を検出できない。
- `authorization` 22（catalog、参照、Worker付与を含む）・`launch_policy` 7・`feature_permissions` 2・`subject_body/policy` 6。固定資源とactorで包含、操作名の非継承、旧値の保存と現在の委譲上限、改名時の識別子、既定と明示空、開始停止時の観測・自己申告拒否を確認。`feature_permissions.rs:76–121` は実PermissionHostで指定した子だけを解決し、専用文書生成とは別。
- `drive` 10 はID・CAS・容量・権限・binary、`plugin_data/host/service/types` 13 は未作成と削除、lease・入れ子操作、偽装拒否・配布・秘密非露出。`worker_workdirs/workdir_error/workdir_management_error` 9 は明示null、結果不明、HTTPへの原因・段階・参照の保持（`d2f2ed6cc`）。`workspace_config/members` 5 は同一snapshot、確定と拒否時の副作用、加入CAS。固定JSON・型・metadata中心で実DBや応答待ちを必要としない。別featureのDeno起動をこの時間に帰属させない。

## n29 workdir｜同じ障害をどこまで実通信で反復するか

**下位の障害行列を残し、HTTPへの写し方を代表例に絞れるかが候補。** ただしstream・失敗段階ごとの対応が同じと確認できるまでは削らない。

- `local` 84のうち53は `local.rs:2901–2924` の通常／logical用一時root、実FS、実子、資源・診断を使用。相対・欠落・directory・範囲外（:3297–3548）は操作別の表にできる。実provider、範囲外不変、動的失効、`local/operation_resources_tests.rs:79–87` の取得・解放数とactive=0、拒否前未取得、完了後再送、busy・poison・closedの区別を残す。:4245 の子は400ms後に印を書き、readyを5ms間隔で確認し取消後500ms不在を見る。単に待機者が起きる :4287 では代替できない。短縮には子孫終了の独立の証明が要る。
- 残る `local/command_transport` 31。`tests.rs:47–131` の `Harness` は実session、ページ毎上限、総量とstream別offsetを検査。3MiB＋64KiBの遅延購読、1byte再送・不正UTF-8、予算と背圧には文字列へ集める `command_test_support.rs` だけでは足りない。`ea4c4ead5` 後の :295,349 は短いpipe読取を許し、1byteずつqueueを満たして未受信でも破棄・終了することと、全buffer相当の予算を分離。`tests/lifetime.rs:145,199` は仮想601秒と900秒の期限。systemdの6件は本文上、OOMとkill、離脱孫回収、launcher不在、実scope後の起動拒否、manager失敗時の予約保持、通信・session喪失を担当。**A3では全6件ignored、実環境の保証は未検証**。
- `tests.rs:658,760` と `tests/http.rs:34–243` は `FaultReader`・`FaultProcess` とgateでstdout/stderr × 終了前読取／終了後drain、wait失敗を再構成。前者で全てのprefix・exit・原因を確認し、後者には実HTTPでの1byte同一cursor再送、両stream、段階、秘匿、終端の再読を残す。まず注入準備を共通化する。
- `scope` 35・`router` 15 は複数alias、実sessionと阻塞点で委譲減衰、書込排他、失効、所有commandを検査。`scope.rs:3062–` の16本と17本目の拒否、確定拒否と開始不明でlease解放可否が違う。`router.rs:1684,1740` は子handle準備だけ共有し、予約置換と強制削除後のalias再利用を残す。
- `checkout` 11・検索10・`external_local_tests` 23 はinode・hash競合、部分作成後の不明、許可rootの差替え前後、検索の権限交差とignore優先順を実FSで検査。`checkout_search_tests.rs:37–123` の禁止域65MiBは疎ファイルで、List/Glob/Grepからの漏洩・不要読取を検出。サイズだけで縮めない。
- `external` 15・`operation` 6・`http` 7・環境2・`command_host` 3・capability 1・`workspace` 2 はwire上限・権限bit・容量・予約枠・cwd。`operation.rs:553` と `external.rs:1071` の秒数表は共有候補だがschemaと外部変換は別。`failure` 7・`audit` 2・`diagnostic` 2 は認可失敗の分類と相関、並行する証跡の混線を検出。`d2f2ed6cc` の保存・再開示、実拒否後のファイル不変は n26 のHTTP投影だけでは守れない。

## n31 manifest｜部分設定・完成形・保存版の入口を残す

**同じ保存版の拒否は集約可能。** `fd7b35874` で存続版を3–5に絞った。`lib.rs:1877` は `MINIMAL_REQUIRED` から作った値を0/1/2/6/最大値と版なしで拒否し診断まで見る。:1899 は同じ読取入口・版6のエラー有無だけ。前者を主担当とする。

- `tests` 44・`config` 60 は完成形の必須項目・上限と、`config.rs:1363–` の絶対パス・`minimal_valid` による部分合成、未指定と明示、MCP秘密非露出、権限混入拒否を分ける。旧readiness移行と現行拒否、保存済みnullの救済と非null拒否は反対の期待。TOML・JSON往復を共通化しても実MCPは起動しない。
- `profile` 36・`builtin_profile` 5・`config_schema` 2 は `write_profile`、一時探索先、実DCDLと編集用schemaの評価。役割別能力、Standalone拒否、import逸脱、未確定値を確認。`161621170` の会話圧縮を許してもFS権限は与えない。全組込みの再評価（`profile.rs:1301,1343,1919` 等）は不変入力だけ共有し、生資源と解決済み権限を区別。
- `paths` 18・`model_catalog` 17 は環境優先順、参照解決・補正、組込みと一時TOML。`model_catalog.rs:637–692` の2件は `#[serial]` と環境変更を使い、`profile.rs:1776` も既定パスを参照する。待ち短縮より明示snapshotによる隔離が先。`scope` 29 は `rule/allow_rule` と実symlinkでallow・deny降格、委譲包含、重複denyの段階解除を検査。逐次更新は同時競合の証明ではない。
- `plugin` 36（本体等10、component 15、schema 11）・`plugin_profile` 6 はWITからのdummy Wasm、ZIP改変、JSON/DCDLで輸送と論理digest、実ABIと宣言、所有権、閉じたschema、選択の置換・解除を検査。`plugin.rs:1874` と `plugin/component.rs:219` の生成準備は同じWIT条件だけ共有候補。改変用bytesを分離し、外部実行や固定待ちは加えない。

## n41 agen lib｜同名の要求変換は異なる外部契約

- `llm_client` 138のうち `scheme` 115（Responses 54、Anthropic 35、Gemini 14、Chat 11、共通1）。能力設定とRequestから送信JSON、SSEからイベントを検査。`0f82d6fa8` のGemini同名並列のID・index、部分引数拒否、結果の関数名復元は一組。`f9b6e3373` の過負荷と未知codeの再試行可否、Responses最終引数の補完・二重化・不一致、画像を後続userにするChatと結果内に置くResponsesは別。`openai_responses/request.rs:386–417,705–723` のstore・暗号化内容の既定は送信JSONへ寄せられるがツール有無は残す。
- 共通23は引数正規化、Serde、backoff・HTTP圧縮・秘匿。`types.rs:847–884` の空・null・非object・不正JSONは表にできる。`transport.rs:884–901` のpendingに対する5msのopen期限は最初のイベント待ちとは別。`providers` 24 はCodexの純粋なJWT・失効分類と実一時ファイル・loopbackを分離。`9e1de93a0` の `refresh_tests.rs:40–297` はStub、再読、Notify後の仮想11秒、固定長／chunked超過・途中切断等の後に非保存と再更新を確認。正常・401と準備が重なっても取消、単一更新、アカウント切替を同一可変状態に載せない。
- `engine` 12 は `engine.rs:4414–` の重複結果拒否、モデル順・画像保持と `tests/tool_call_identity.rs` のNoLlm・記録Tool・append代替による保存拒否前の未実行、未開始と開始済み不明の復元。実DBではなく、n53 の並行中の割込みとも異なる。`timeline` 14 はイベント集約、引数復元、usage通知。`tool` 5・`tool_server` 13 は出力制限・登録・実行中の解除／置換。`tool_server.rs:288` は空flushを2回呼ぶだけで非panic以上は弱い。登録集合不変を確認し、:382以降のNotify待ちには停止時の上限を持たせる方が先。
- `prune` 14・`token_counter` 8 は履歴の保護範囲・画像除外・再投影と推定そのものを分ける。**小入力化候補**は `prune.rs:317,339`。`make_history` に16/32 KiBの文字列を入れるが、推定値は前者が `uniform_estimates`、後者が `estimates_from_item_tokens` で注入する。候補位置と内容有無を保った短文で比較できる。実際のtoken推定や出力上限の入力には流用しない。

## n53 agen/parallel_execution_test｜受付から確定・復元まで

**43件＋ `execution_failures` 5件。** `parallel_execution_test.rs` の行番号。`common/mod.rs:18–86` の `MockLlmClient` は応答列を順送りし次要求を保存、既定は応答完了時。:267–474 のControlled系は開いたstream、複数応答、容量制限を操作し、BarrierToolで開始と解放を分ける。実Engine・History・interceptorを通すが外部LLMや永続DBではない。

- :475–978。`44d6d740b` の既定block単位と明示的な応答後、非対応policyでの警告付き延期を比較。preが塞がってもpingを受け、pause/cancelで未実行、復元後1回。兄弟は先行結果前に開始し、終端はstream中に確定できる。postの停止は結果確定後なのでpreに代えない。:586,676 の準備は :884 のpost側のように共通化可能。
- :979–1703。逆順stopでもcall index・hookのturn・次要求のモデル順を維持。後続履歴失敗で先発だけを終端化し、保存済み開始・合成結果の保存拒否・受付中abort・不正引数を、実行回数と再開可否で区別。途中の通信エラーと完了通知なしの正常EOF（`36295edc0`, `8ff7df7ed`）、非対応providerの延期は異なる。早期pause後の再開は二重実行不可。
- :1704–2211。3本各100msで250ms未満という判定は2本ずつの実行でも通り得て、負荷でも揺れる。**3本の開始をすべて観測してから解放**し、直列化は有限上限で失敗させる候補。各1回・完了を確認し、:772 のstream中の兄弟開始とは分ける。:1768 の確定順と投影順、:2173 の保存失敗時非公開は維持。:1850,1969 の30msは速い2件の確定＋残りの開始、または協調取消対象の開始通知に置換候補。結果不明と取消済み出力、安全境界までの自然完了と期限超過時の明示取消、:2130 の24回の競合で終端1件を区別する。
- :2212–2886。記録Toolで同一batchと次batchのindex、skip・合成時のpre/実行/postの対象差、ID改変拒否、確定結果を見た後のabort、停止時に既発の兄弟を残さないことを確認。単独skipと混在batchは未実行と位置保持が別。:2887–3186（`2b1f68a3e`）は `PolicyBarrier` で応答後／provider延期／interceptor延期 × pre／turn末 × pause／cancel。遅い許可で開始せず、JSON復元で未開始だけ1回。最終pollでの信号優先も残す。
- :3187–3617 は既に所有した実行をoneshotで制御し、終端確認と遅着拒否、同一Engineと再生成後の履歴・次要求、自然完了とツールなし終了を区別。`e19742d50` のpost待ち中も元のpause期限で兄弟を回収する反例は、policy解放を先にしては検出できない。:3618以降（`1d6d7c401`）は `FailureTool`・`result_item`・`assert_failure` で失敗詳細の履歴→次要求→再開、UTF-8符号化後の上限、観測不明とdispatch済み、未実行時の詳細捏造拒否、保存拒否時のcallback・次要求抑止を分担。成功時の順序検査に吸収しない。

## n61 protocol｜wireの変換と拒否を主担当にする

**速度より識別子の判定補強。** `lib.rs:2539` はPause 11とCompact 12を往復するが、どちらかのvariantでIDが11以上なら通る。入力ごとにvariantとIDの組を照合する。直前のcommand欠落・未知の入れ子前提の拒否は残す。

- `lib.rs` 62 は固定JSON・型値で巻戻しID、scope既定、状態連番、Submit・添付参照・Flow・通知の主体とreceipt範囲、制御、イベントを検査。:2490 の未知Segment単体と :2501 の混在Submitは後者に未知値と前のText保持を集約候補。LLM再試行と継続、補完世代、Snapshot必須状態と既定値、出力stream・offset、alert順序、Tool結果省略、内部Workerの出所・削除・復元診断は別。:3353 の共通lifecycleで圧縮開始・終了・失敗のwire差を残す。
- `subscription` 17 は :1012– のWorker・要求・購読ID helperで版、集合正規化と重複拒否、Runtime間の同名、repository権限非混同、selectorとsnapshot・配信の一致を確認。`c152f880a` の親と保存sessionの識別は n15 の通信とは別。`identity` 2 はUUID v7と旧ID対応、`flow_observation` 3（`e4bdee358`）は欠落＝観測不能とFlowなし、終端とWorker状態を区別。
- `invocation` 9 は :725 のdescriptorで引用・Unicode境界、ID上限、引数型・重複・改変、typed segmentの保持。`feature_initialization` 4 は所有者・版・payload、重複、件数と総byte、順序と意図差。大きな入力は単体上限と合計上限の独立した負例で、通常例へ縮めない。
- `session_failure` 5・`startup_failure` 2・`background_failure` 3・`control_failure` 3。`cases`、`assert_redacted`、audience別 `roundtrip` で原因識別・操作段階の許可範囲、参照秘匿、未知版と破損、保存後の現権限による再投影、制御の証跡を確認（`1d6d7c401`, `7d5867621`）。同じ秘密非露出でも保存と再開示は別。全群ともメモリ上の変換で実通信・固定待ちは不要。別の `notice_checkpoint` や非選択の `typescript` featureの生成物照合を含めない。
