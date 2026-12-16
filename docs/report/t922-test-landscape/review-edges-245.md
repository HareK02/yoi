# T-921 #245：通常選択が空の Rust と doc・Web・UX（n130–140）

**`b4615b0a7` で n130–136 は U 継続（判定なし）、n137–140 は U → R。** [#239 の145行](inventory/review-coverage-fc9a1488a.json)の `rows[].n` を固定し、[#241・243 の追補](README.md)に対するこの範囲だけの差は R +4、P ±0、U −4。[R の基準](review-coverage-fc9a1488a.md)は論理対象全体の検出責務と接続・準備・入力・待機・重複について処置を判断できたこと。全 assertion の妥当性、全ケースの秒数、実行成功、案の採用とは別。**新規実行・採用はなく、どの案も短縮量は未測定。**

## 根拠と時間の境界

[通常 A3](cost243.md) の `target/normal-tests/2026-12-16T14-01-44.365Z-02f9d492-c049-46e4-a684-ea56830d8b26/` を再利用。実行版 `5712419c8` から基点までの差は報告4文書だけ。`fc9a1488a` 以後、今回の各入口に関する `tools/test.ts` の差は大きいホストの既定上限12→16。対象 crate・Web・UX の本文にこの間の変更はない。旧表の比較元 BI `5e4b4510b` からの変更も下記で区別した。

Linux、通常 features・準備済み cache、`env -u LD_LIBRARY_PATH deno task test --jobs 16`。`summary.json` の `log` と各 stdout/stderr を照合。対象11本は終了0、失敗・timeout・取消なし。外側 build 0.850秒、Rust 列挙 0.732秒、doc 準備 0.727秒、本体並行区間 614.204秒、runner wall 616.579秒。以下はプロセスごとの経過であり、並行区間から引ける時間ではない。旧約1200秒の実行への外挿もしない。

| n・ID | A3 ログ先頭番号 | 成功 / ignored | 経過秒 | 処置 |
|---|---:|---:|---:|---|
| 137 `rust/doctests` | 000 | 13 / 21 | 24.209（準備込み） | 型の負例を維持。空所有分の起動費は分離が先 |
| 138 `web/unit` | 001 | 990 / 0 | 10.397 | 不変ソースの反復読取を削減候補に。実スキーマと境界入力は残す |
| 139 `web/component` | 002 | 975 / 0 | 9.987 | 固定待ちを完了観測へ。DOM 不要の編集規則は移管候補 |
| 140 `web-ux/unit` | 003 | 29 / 0 | 4.689 | 実子での回収を維持。準備完了の証明と時刻依存の改善が先 |

## n130–136：テスト本体なし、別担当あり

[前回の空7行](review-small-241.md)を A3 の `build.stdout`（test artifact の executable・kind・features）、`inventory.json`（binaryIndex、listing、shard）、`summary.json`（inventoryRef）と再照合。`crates/<package>/src/lib.rs` 以下の通常構成に harness 登録のある単体試験はなく、`list-133`～`list-139` は終了0・stdout 空。`tools/test.ts:64–86,124–150` は空でも1 shard を返す。7本とも `selectedNames: []`、shardIndex 0、実行引数にも絞り込みなし。実行結果も各0成功・0失敗・0 ignored・0 filtered。**外部 `tests/` の実名は別 binary に登録される。空7本自体には assertion の担当がない。**

下表の左は binaryIndex / 実行ログ番号、時間は列挙 / 実行の ms。右は各入口の履歴と、別担当の旧 n・A3 stdout 番号・成功数。別担当の再判定や空行への合算ではない。

| n・ID | index / log | ms | 空の理由と実際の検出先 |
|---|---|---:|---|
| 130 `content-history-adapters/content_history_adapters[lib]` | 133 / 427 | 10.42 / 4.29 | `223aa125d`。変換を提供する側。固定 root、Ticket の順序・著者、設定の欠落・余剰 metadata や不正なパスで部分復元しないことは n102 `contracts`（403・12）。設定の TS 生成照合とは別。 |
| 131 `content-history-store/content_history_store[lib]` | 134 / 428 | 17.06 / 5.28 | `29cb24a87`。保存実装をリンクしてもここでは DB を開かない。n107 `transactions`（379・10）が再 open、別接続の古い head、権限失効、途中失敗・呼出側 rollback での非公開を実際に検査。n130 の変換だけでは代替不能。 |
| 132 `feature-permissions/feature_permissions[lib]` | 137 / 431 | 6.21 / 4.08 | `2998f53de`。宣言・解決と型出力の提供側。n93 `wire_contract`（383・8）が JSON/TOML の形・権限の持込み拒否、n99 `resolution`（394・19）が別 Host・失効・除外・子への制限、n114 `generated_contract`（422・1）が保存 TS と出力の完全一致。README の型境界は n137。 |
| 133 `content-history/content_history[lib]` | 135 / 429 | 3.78 / 4.66 | `223aa125d`。業務変換や DB より下の符号化層。n116 `contracts`（413・14）が v1 bytes/hash、全切詰め・末尾追加拒否、同一部分木の読取省略、更新後の旧内容保持を検査。n102 の業務別 root だけでは不足。 |
| 134 `error-contract/error_contract[lib]` | 136 / 430 | 3.10 / 4.05 | `c22233220`。A3 は `test-support`・`json-schema` 有効。`test_support` は補助 module で登録試験ではない。n108 `contracts`（388・32）が `#[path]` で同ファイルを取り込み、公開先別の開示、深さ・bytes 上限、fallback と結果保持を検査。投影の型混同は n137。 |
| 135 `job/job[lib]` | 138 / 432 | 6.00 / 6.13 | `eeea282f1`。中立な要求・結果型の提供側。n73 `contract`（402・11）が不変項目と fingerprint、未知項目拒否、UTF-8 上限、finalizing 時の結果・試行状態を往復。実 Job 実行・解放をこの2本の成功からは言えない。 |
| 136 `api-macros-impl/api_macros_impl[proc-macro]` | 139 / 433 | 3.13 / 5.67 | `31b3a8786`。`openapi` 有効でも属性定義は適用例ではない。利用側 `api-macros` の n100 `compile_fail`（375・1、trybuild の `tests/ui/*.rs`）が不正宣言の診断、n129 `expansion`（425・1）が metadata・型接続、n126 `renamed_dependency`（423・1）が改名解決。n137 の正例とは役割が違う。 |

列挙延べ **49.70 ms**、続く実行延べ **34.16 ms**。実行だけを外しても列挙・build は残り、列挙と違う通常起動の異常は観測できなくなる。7 artifact は `fresh`。単独の test 構成での compile・リンク費、別 features、起動を外した場合の検出差は未精査。外部試験があることだけで harness を無効化せず、分母にも残す。

## n137 `rust/doctests`：外部利用者としての型検査を残す

`tools/test.ts:718` の `cargo test --workspace --exclude yoi-e2e --doc --no-fail-fast --message-format=json` は1回。[準備分離](../../development/validation.md)の `225ecc706` 以降、成功した `build-finished` までを他 suite 起動前に待つ。A3 の `cargoPreparation.seconds` は 0.727、`executionSeconds` は 23.483（`seconds` と別計時）。後者には rustdoc による例の compile が入る。`metadata.stdout` の doctest 有効 target と stderr の `Doc-tests` の名前集合は46で一致。stdout は空40、登録あり6所有、`feature-permissions` の通常と負例が別で計47結果。**13成功は通常3・compile_fail 9・no_run 1**。13例の実動作確認ではない。

| 所有・位置（`crates/` 以下） | 本文と履歴、何を外すと失うか |
|---|---|
| `api-macros/src/lib.rs:29,61`（通常2、`4efb0ace1`） | ダミー型と trait だけで HTTP の body/header/path・status と WebSocket の双方向 frame・path 型を別に展開。通信も応答 assert もない。n129 と型の接続は重なるが、利用者が見る宣言例自体の陳腐化は n129 では分からない。 |
| `error-contract/src/projection.rs:50,56,61`（負例3、`eb05300a3`） | Storage を Browser として渡す、直接 deserialize で投影済みにする、受信値を投影済みとして encode する、の3経路。n108 の実値検査と異なり、禁止操作がそもそも型検査を通らないこと。 |
| `feature-permissions/README.md:70,99,103`（通常1・負例2、`a7f5ecb56`） | `lib.rs` の include 由来。Host 登録→namespace 束縛→set 宣言・解決→`allows` の実 assert。`NamespaceHandle` と `ResolvedPermissions` の JSON からの直接構築は別々に拒否。n99 の現在性・別 Host 拒否とは違う。 |
| `session-store/src/capture/recording.rs:51`（`no_run` 1、`897c025b8`） | `SessionRetentionGuard` と active segment を受け、記録 descriptor から bytes を集める closure の呼出型。関数を定義するだけで実 FS・保持競合は未検証。DB 準備を追加する場所ではない。 |
| `worker/src/controller.rs:497,503,514`・`shared_state.rs:38`（負例4、`6b215631c`） | 親・内部 Worker の状態を直接送る2形、alert に Snapshot を渡す混同、共有状態を外から直接遷移する経路。E0599/E0308 の指定あり。同じ禁止メソッドでも payload・入口の退行を独立に検出するため一つの失敗例に束ねない。 |
| `agen/src`（ignored 21、`d69c36728`・`4efb0ace1`） | `callback.rs` 2、`engine.rs` 13、`handler.rs`・`llm_client/types.rs`・`timeline/timeline.rs` 各1、`tool.rs` 3。既存 engine 等を仮定する断片を含み、`callback.rs:26,184` と `engine.rs:845,884` は callback 登録の説明が重なる。`ignore` なので重複した実行負荷でも現 API 適合の証拠でもない。 |

BI 後の `ebab75a1d` は `config-source` の生成責務の説明と dev 依存 `tempfile` を追加したが、新しい実行例ではない。保存 TS の照合は n144。空40も今回の対象探索に含み、新しい例の発見を固定リストで止めない。merged compilation の表示4箇所だけでは空 crate ごとの起動・例のコンパイル・競合の全時間を分けられない。候補は **所有別に rustdoc 起動費を分離してから**重複準備の有無を判断すること。診断番号のない負例は別の compile error でも通り得るため、削減より意図した型制約での失敗確認が先。ignored の有効化可否・各負例の実診断は未精査。

## n138 `web/unit`：実生成・大入力と静的な反復読取を分ける

`web/workspace/deno.json:test` の明示110ファイルと stdout の `running … from` は一致、990個の `ok` 名に重複なし。n138・139 は全選択ファイルの本文から検査式・例外、入力生成、読取、mock、描画・待機を抽出し、変更部・大入力・待機と重なる担当を重点的に追った。以下の数はファイル / 成功。`L` は `web/workspace/src/lib/workspace`。**ファイル群別の効率判断であり、全分岐・全補助関数の逐行監査ではない。**

| 所属 | 本文で検出する退行と準備の判断 |
|---|---|
| L の `api` 9/90、`auth` 8/57、`failure` 3/20、`companion` 1/5、直下3/23 | 合成 Request/Response・Rust 由来の wire で URL、認証先、欠落・未知 variant、受信上限、失敗分類を検査。`api/ticket-browser` は閉鎖と承認根拠の混同、`protocol-validator` は購読上限、`merge-request-status` は表示根拠、`feature-permissions` は割当の往復。サーバー実認可や n114 の生成差分を代替しない。 |
| L の `console` 15/243、`sidebar` 7/49、`workers` 2/11 | 履歴と live の順序、draft・送信相関、取消の同じ要求と再試行、旧 snapshot・別 Runtime の同一 ID、起動失敗の区別。`console/model` 95件は行・状態、`worker-console.ui` 39件は主にソース構造。後者を操作試験とも n139 の描画保証とも扱わない。 |
| L の `tickets` 4/45、`memory` 5/60、`drive`・`drive-ui` 3/41 | 検索・親変更の遅延結果、会話再送・ページ境界、権限の2系統、Drive 保存競合・容量超過時の送信抑止、リンク先を検査。偽 transport と独立 controller の状態を共有しない。 |
| L の `header`・`navigation`・`settings`・`subjektiv` 6/22 | パンくず・経路の符号化、API より先に返す deferred load と失敗伝搬、容量・checkout 表示規則。小さい値・保留 Promise で十分。n139 は解決後の表示と破棄を担当。 |
| `test/config-source` 7/63 | grammar・wrapper、editor の接続、toolchain、実 WASM、API・adoption の厳密な応答。`wasm-parity` はファイル冒頭で生成済み bytes を読み一度初期化。33段 import、診断の path/digest/span、Profile の生成結果を検査。`editor-state:221` の `setTimeout` はソース検索文字列で実待機ではない。 |
| `test/` 直下7/35、同 `console`・`repositories`・`repository-access`・`sidebar` 8/51 | 履歴、MR、旧経路、SPA、SSH・Repository の読込失敗、Worker 操作の送信・再試行、ANSI 制御。`worker-startup-backend-contract` は合成 denial/lost の両方を production caller に渡し、欠落・不一致・過大・生本文露出を拒否。実 handler 採取は別 task。 |
| `tests/` 22/175 | Workspace catalog、Repository・Profile・Skill、認証、Runtime 登録・管理、Workdir、Memory・Journal の要求と応答、貼付、CSS・tooltip 等。未知 enum や古い応答の拒否は利用側、ソース内の指定の有無は静的検査。実画面の見え方までは判定しない。 |

**残す準備。** `generate:profile-schema` は毎回 `cargo run -q -p manifest --example profile_authoring_schema` で `target/profile-authoring-schema.dcdl` を作り、`wasm-parity.test.ts:618–` が読む（`9e0dde575`、旧 fixture 修正 `56fd92e41`→`660414d04`）。古い固定出力では Rust 型とのずれや廃止済み authoring 指定の受理を見逃す。BI 後の `generate:config-source`・`check:config-source` 追加は別入口。`companion/repository/ticket-api.ts` の差は入力 hash コメントで、config-source の型出力変更や n144 の全ファイル照合と混同しない。`6858ccd42` の `test/worker-observation-connected.ts` は明示110本にも n139 の glob にもない。`sidebar/worker-subscription.test.ts:89–` の10件は reducer の順序・識別・削除、遅延 GET と store の競合は n139。

**残す入力。** `protocol-validator.test.ts:39`（`155d2b27f`、`c152f880a`）は 1 MiB ×18項目で旧16 MiB 超を実測してから、子の transcript を同梱しない選択 snapshot の decode・再直列化一致まで検査（A3 表示190 ms）。`memory/conversation-api.test.ts:145`（`24694dfdd`）は制御文字の JSON 膨張を含む最大ページの読取（91 ms）。単に短文にすると両方とも旧上限の再発を見逃す。後者は transport の読み切りで、前者の frame decoder とは重複しない。

**候補。** `console/worker-console.ui.test.ts` だけで `Deno.readTextFile` 呼出箇所105、`ComposerInput.svelte` と `ConsoleLineItem.svelte` 各5、`ConsoleTasks.svelte` 4。ファイル内だけで同一 URL の不変な文字列読取を共通化し、個別の禁止・必須判定と読取失敗を残せる。変動する生成物や mock 状態には広げない。逆に同名の `L/merge-request-status` 8件と `test/merge-request-status` 6件は保存済み承認と route の表示、取消済み依頼・部分履歴・対象不明を分担する。単純な片側削除は不可。A3 では内部 Cargo、Deno の検査・module 初期化、実 I/O の寄与は未分離。105 は実ディスクアクセス回数ではない。

## n139 `web/component`：表示の競合と単純な値変換を分ける

`test:component` → Vitest 5.0.3、`vitest.config.ts` が SvelteKit と `svelteTesting()` を含む Vite 設定を併合。`src/**/*.browser.spec.ts` と stdout の77ファイル・975件が一致。76ファイルは `@vitest-environment happy-dom`、残りは下記 `composer`。実ブラウザー E2E ではない。`W` は `src/routes/w/[workspaceId]`。

| 所属 | 検出責務と必要な接続 |
|---|---|
| W 以外の `src/routes` 8/159、L の `auth` 5/85 | entry・account・activation・hosting、catalog・sidebar 折畳み、セッション境界。偽 fetch・認証結果で取消や失効時に私的表示を残さず、新旧セッションを取り違えないこと。n138 の request 検査だけでは描画更新は分からない。 |
| L の `navigation` 3/21、`sidebar` 8/127、`multiplexer` 1/19、W 直下3/24 | 遅延解決・破棄、上書きの解除、再接続・終端と通知、home・エラー・layout の解放。`multiplexer` は FakeWebSocket と仮想タイマーで再接続し、実時間へ復帰。`swipe-sidebar` 76件は初期開閉両方から touch の方向・解放・既定動作を判定。逆方向と cancel を残す。 |
| W の `workers` 5/133、L の `console` 7/66、`composer` 1/2 | 一覧・復元・空状態・エラーと Console を分担。`console-display` 73件はページ再開、古い取消、同一 prefix の再入力、拒否時の draft 保持と解放。`ComposerInput` 35件は実 editor の入力・readOnly・snapshot。モデルが同じでもイベント配線が別。 |
| L の `config-source` 1/23、`settings` 7/45、W の `settings` 3/32 | 編集・非同期保存、メンバー、容量、登録・Repository、Workspace 切替。未取得を0にしない、遅延応答で新 scope を変更しない、送信中の重複を防ぐ。CodeMirror の選択やフレーム処理は単純な値比較で代替しない。 |
| L の `memory` 6/99、`subjektiv` 1/3、W の `subjektiv` 4/48 | Subject 本文・権限・会話、日時、経路変更、Journal・原資料。応答喪失後の試行保持、別対象への表示漏れ、読取専用時の操作抑止。合成 policy 自体の正しさは n140 の別検査。 |
| L の `tickets` 5/32、W の `tickets` 2/19、`merge-requests` 1/7、`objectives` 1/2 | 一覧・コメント順、階層・担当・関連 Worker、分類変更の再送、MR の状態・旧経路。loader、応答保留、再描画後の書込回数や遷移先まで必要。 |
| L の `drive-grants`・`drive-ui` 3/26、`failure`・`markdown` 2/3 | 選択と権限変更の送信、Drive 文書・画像、Markdown 要素、失敗理由の alert。パーサ単体では属性・公開先・操作状態の退行が残る。 |

**同じ遅延でも担当が違う。** `6858ccd42` で `sidebar/worker-subscription.ts:200` 付近の catalog GET から順序付き projection への書戻しがなくなった。`worker-restore-store.browser.spec.ts:181,208,236,297` は遅い GET、世代更新、結果不明時の GET 限定、破棄後の非公開を store で判定。`worker-subscription.browser.spec.ts:323,414` は Sidebar の巻戻り・未確定を Idle として見せる誤りを検出。fixture の保留応答を作る処理は共有できても、store と DOM の両判定、各購読の破棄は残す。

**外す候補は完了後の余白。** W の `settings/settings.browser.spec.ts:476,496,523` は旧 scope の名前 PUT・署名 identity・削除照会を解放して各20 ms 待ち、旧表示・invalidate・遷移・保存要求の消失を否定する。応答処理の完了通知と Svelte 更新を待つ形なら、未処理なのに否定が通る危険も減る。単なる待ち削除や即時の否定 `waitFor` では不足。`workers-page` 等の0 ms はイベントループの境界で、同じ固定余白とは数えない。

一方 W の `tickets/ticket-list.browser.spec.ts:370–`（`b67aa2de7`）は20/100 ms の順序を意図的に作り、旧 `Promise.all` と現在の loader で同じページを描画、各回 outstanding を回収する。A3 表示103.93/24.99 ms は合成比較で速度 assert ではない。通常の故障検出を「副要求を保留したまま一覧表示、不要な Repository 要求なし」に固定できるかが候補。旧側を外せば比較観測を失うので、同等性確認なしに省かない。

**純粋処理の移管候補。** `74cc21fd2` の `L/composer/composer-draft.browser.spec.ts` 2件は貼付の完全な改行・opaque atom と Worker adapter の非破壊変換。描画なし。n138 の `console/composer-draft` の要求組立と近いが同じ assert ではない。2件ごと Deno の明示選択へ移せるか、alias 解決・型検査・移管前後の欠落と二重登録を確認する余地がある。

Vitest 内部表示は9.27秒、transform 68%（追跡延べ110.65秒）。[旧比較](js-observation.md)の `fsModuleCache` は外部入力変更の見逃し、threads は互換性、worker 数変更は効果に問題があり、表示された推奨だけでは再採用しない。stderr に localhost:3000 の `ECONNREFUSED` を含む `AggregateError` あり。終了0とは別に、要求元・意図した負例か mock 漏れかは未確定。通常 reporter はファイル単位で、各展開名の一意性や個々の transform 費は未精査。

## n140 `web-ux/unit`：実プロセスの待機と小さい契約検査を分ける

`tools/web-ux/deno.json:test` は read/write/run/env/sys を許す `deno test … tests`。`tests/*_test.ts` の6ファイル・29件。明示 capture や撮影、実ログイン、画面比較の実行ではない。

| ファイル・件 | 履歴、本文、重複と処置 |
|---|---|
| `auth_state` 2 | `c4a3f4ba1`・`eea79dead` 系。temp に空の state と metadata を置き、同 origin の別 path は許可、別 persona・origin・期限外は拒否。未来時刻を引数で与え実待機なし。二重削除後の両ファイル不在は実 FS の担当で、単なる mode 検査とは違う。 |
| `cli` 3 | `4a4a01b73` 以後の引数・可視エラー分類。persona 群・headed、通常文と401、位置引数拒否。純粋入力を維持。末尾の試験名にある値欠落は位置引数の例だけでは直接保証されず、独立の負例が先。 |
| `scenario` 6 | `c4a3f4ba1`・`eea79dead`。小 JSON を読み goal・dataState・ready、ID 重複、URL・環境補間拒否、保存先の分離。保持は完成印付き3ディレクトリと無関係な auth を作り、keep 1 で除去2・auth 保持を検査。`src/lifecycle.ts:95–` はディレクトリ mtime 順。現在の各5 ms 待ちは明示的な異なる mtime に置換し、残るのが最新かも確認する候補。 |
| `subject_permissions_fixture` 10 | `d86b29269`→`8424e88e3`。`browser-tests/subject_permissions_fixture.ts` の合成 handler に Request を渡し製品 `memory/permissions.ts` で読む。synthetic 表示・cookie 不在、専用 GET と config 非使用、unset/削除印/空、実行と委譲、除外・失効、旧制限・長名・未知参照、401/403/503 等。全対象の応答形と要求履歴の走査は目的が違う。履歴を持つ handler を共有しない。n138 の parser・n139 の画面だけでは fixture の逸脱を検出できない。 |
| `png` 3 | `63d9f320e` で `compare.ts` から `png.ts` に分離し pngjs 型・lock を更新。実 codec で1×1の同一/差分、2×1との寸法違いで全面を数えること、出力の再 decode、左右それぞれの破損拒否。差分画像の全画素値・閾値全域の保証ではない。ブラウザーを足さず小入力のまま維持。 |
| `lifecycle` 5 | `4a4a01b73`→`eea79dead`。文字列・URL の秘匿と private JSON の実 mode 0600 に加え、実子3件でログ秘匿・非切詰め、1 MiB + 32 KiB の出力で上限・metadata、TERM 耐性のある子孫の終了を分担。文字列テストの `assertRejects` は await されておらず、負例の完了を明示するのが先。 |

**最長の約3秒は単なる fixture の sleep とは違う。** `lifecycle_test.ts` の実子3件は A3 表示270 ms、140 ms、3秒。ログ作成・上限・PID を各10 ms 間隔、最大20/100/100回で観測。`src/processes.ts:210–248` は親と子孫への TERM 後、親 status と子孫生存を並行して最大3秒待ち、未終了なら再列挙・強制終了、親 status・残存確認・出力回収まで行う。最後の試験は Windows で早期 return、A3 は Linux で診断空と `ps` の PID 出力なしを確認。ログ上の3秒はこの猶予と整合するが、内部区間の実測ではない。

PID 公開は spawn 直後で、子の signal listener 登録完了の証拠ではない。強制分岐に入ったことも最終不在だけでは証明できない。候補は親子の準備完了を明示し、猶予・再列挙の規則を制御時計で別に確認した上で、実子側だけ短い猶予を注入できるか比較すること。製品既定の3秒そのものの検証を外す損失、回収失敗時の残存、負荷時の競合は未評価。実 OS での隔離・回収を mock だけに置換せず、通常の猶予短縮や成功結果の再利用は採らない。
