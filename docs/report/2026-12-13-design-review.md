# Yoi 設計レビュー（2026-12-13）

**最優先は Workspace 削除の復旧経路である。** 一つの削除が途中で失敗すると、再起動時に他の Workspace まで利用できなくなる可能性がある（02）。最後の利用先を残す条件（01）と、子操作が失敗した後の再開方法（03）も同じ境界で確認したい。次に、成功記録と実体が食い違う Workdir の並行操作（05・06）と、完了した実行に再開を許す Pause の競合（10）を優先する。

対象は `bf7f6d35a2651faf8e7affde7318a859eb21608c` の追跡ソース。リンクの行番号もこの時点を指す。[正本・権限・実行](../principle/authority-and-history.md)、[永続操作](../principle/durable-operations.md)、[作業記録と判断](../development/work-items.md)、[Web の UX](../principle/ux-design.md) と照らし、入口から保存・実行・再読取りまでを抽出調査した。以下は当時の問題報告と改善案で、採用済みの設計判断や全経路の網羅証明には使えない。

| 調査範囲 | 高 | 中 | 構造 | 設計判断の焦点 |
| --- | --- | --- | --- | --- |
| [Workspace の削除と起動](#workspace-の削除と起動) | 01・02・03 | 04 | | 削除済みの資源を復旧の前提から外せるか |
| [Workdir の作成と観測](#workdir-の作成と観測) | 05・06・07 | 08・09 | | 作成・観測・削除のどれが登録を変えてよいか |
| [Worker の実行と履歴](#worker-の実行と履歴) | 10・11・12・13 | 14 | | 復元直後も同じ要求に同じ判断を返せるか |
| [レビューと保存の費用](#レビューと保存の費用) | | 15・18 | 16・17・19 | 判定に必要な全件と画面に返す範囲を分けられるか |
| [Runtime と Standalone の後始末](#runtime-と-standalone-の後始末) | | 21・22・23 | 20 | 予約・待機・確認の責任はいつ移り、いつ終わるか |
| [利用者に返す状態](#利用者に返す状態) | 24・25・27 | 26・28 | | どの入力の何が確定したかを画面が追えるか |
| [契約と実装の境界](#契約と実装の境界) | | | 29・30・31・32 | 一つの変更や障害がどこまで波及するか |

- **高**は記録や入力の消失・重複、資源の不整合、広域停止につながるため、発生頻度にかかわらず再現を優先する。**中**は特定の操作順・件数で作業や診断が阻まれる。**構造**は変更の波及や負荷の問題で、分割の費用や実測を踏まえて判断する。これは調査時点の相対評価である。
- **SQL 確認**は Python と SQLite 3.51.2 のインメモリ DB で、実装から抽出した SQL を最小データに適用した箇所。**関数確認**は Deno で現行の TypeScript を直接呼んだ箇所。それ以外は静的読解による。各項の「改善・確認案」は追加で保証すべき振舞いを示す。
- 既存テストは保護している条件をソースで確認した。製品プロセスでの障害注入、実 DB の検査、実モデル・外部サービス・ブラウザによる再現、性能測定は行っていない。並行処理の指摘では起こり得る順序を示し、実際の発生や発生率は推定していない。

## Workspace の削除と起動

### 01　最後の Workspace を残す判定に削除中の行が入る

**高・SQL 確認**　同じ所有者に A と B だけがある。A の削除を予約すると通常利用は閉じるが、最終化まで行は残る。その間に B を予約すると、[事前確認と予約内の再確認](../../crates/workspace-server/src/workspace_deletion.rs#L252)はいずれも所有者だけで数える。[予約時の更新](../../crates/workspace-server/src/workspace_deletion.rs#L382)は対象行だけを比較するので、書込みが完全に直列でも両方を削除中にできる。

[現行のテーブル定義](../../crates/workspace-server/src/latest_schema.sql#L1031)に架空の所有者と有効な 2 行を用意し、各回の件数取得と状態更新を順に実行した。両回とも 2 行と判定し、2 回目の後に有効な行は 0 になった。削除処理全体は実行していない。[既存テスト](../../crates/workspace-server/src/workspace_deletion.rs#L2669)は A の最終化後に B を確認するため、この順序を通らない。

**改善・確認案**　「残す対象」が所有する有効な Workspace か、参加先も含むかを明確にする。現行の所有者単位なら対象以外に有効な行が存在することを予約トランザクション内で保証し、事前確認にも同じ述語を使う。A の予約直後と削除が阻害された状態で B を拒否し、別の有効な C があれば許可できることを確かめる。

### 02　削除の最終化に失敗すると再起動が復旧を妨げる

**高**　[削除の末尾](../../crates/workspace-server/src/server.rs#L3848)では Drive と Feature storage を消去し、署名用の資材を削除してから [DB の最終化](../../crates/workspace-server/src/workspace_deletion.rs#L534)を行う。署名情報が有効な Workspace で最後のトランザクションだけが失敗すると、DB に削除中の Workspace と署名情報が残り、[対応する資材は既にない](../../crates/workspace-server/src/workspace_signing_identity.rs#L267)。

[起動処理](../../crates/workspace-server/src/server.rs#L16840)は削除の復旧に先立って[全状態の Workspace](../../crates/workspace-server/src/store.rs#L7183)を[順に初期化](../../crates/workspace-server/src/server.rs#L3923)する。[通常の初期化](../../crates/workspace-server/src/server.rs#L5457)には[有効な署名情報と資材の一致](../../crates/workspace-server/src/workspace_signing_identity.rs#L225)が必要で、[欠落がエラーになる](../../crates/workspace-server/src/workspace_signing_identity.rs#L332)。結果として他の Workspace も HTTP 受付に到達できない。さらに、[失敗として記録できた操作](../../crates/workspace-server/src/server.rs#L3611)は[自動復旧の選択外](../../crates/workspace-server/src/workspace_deletion.rs#L426)となる。同一プロセスには [Drive 消去済みのフラグ](../../crates/workspace-server/src/workspace_drive_host.rs#L171)があるが、再起動では失われる。

**改善・確認案**　削除中の Workspace は削除記録から専用の復旧経路を選ぶ。未完の子操作が必要とする資源を最後まで保持し、消去済みと確認できる段階では通常 API の構築を要求しない。最終化できない場合にも状態照会と同一依頼の再開を可能にする。資材削除後の DB エラーを注入して新しい Server を起動し、別 Workspace の利用、対象の通常操作拒否、同一削除の完了を合わせて検証する。

### 03　Workspace 削除の再送が失敗済みの子操作を繰り返し読む

**高**　事前に正常だった Workdir について、削除時に [Runtime への照会だけが失敗](../../crates/workspace-server/src/server.rs#L33396)したとする。子は[失敗を保存](../../crates/workspace-server/src/workdir_removal.rs#L471)し、[親は阻害中になる](../../crates/workspace-server/src/server.rs#L3801)。Runtime が回復して親を再送しても、[親と対象から同じ子 ID を作り](../../crates/workspace-server/src/server.rs#L33579)、[既存の結果を取得](../../crates/workspace-server/src/server.rs#L33522)し、[終了済みなら照会前に返す](../../crates/workspace-server/src/server.rs#L33329)。同じ登録が残る限り、この経路では阻害が解けない。

[Workdir の契約](../../crates/workspace-server/src/workdir_removal.rs#L1)は、一度失敗した依頼の結果を固定し、原因解消後の再試行には新しい明示的な依頼を求める。ところが、[削除中の Workspace は通常操作を受け付けない](../../crates/workspace-server/src/server.rs#L4403)。親の再送と新しい子の依頼を使い分ける経路が欠けている。

**改善・確認案**　親の ID と既存の子の結果を保ち、失敗が確定した対象には現在の制約を照合して新しい子を結び付ける明示的な復旧操作を用意する。作用が不明な子は従来どおり既存 ID で観測する。削除前の照会失敗と削除後の応答喪失を別々に起こし、前者は再開でき、後者では重複削除が起きないことを確認する。

### 04　削除を阻む理由が多いと、その理由を保存できない

**中**　[事前確認](../../crates/workspace-server/src/server.rs#L3695)は[表示件数と文字列長を制限](../../crates/workspace-server/src/workspace_deletion.rs#L764)する。一方で、[許容する子操作数は保存できる阻害要因数より多い](../../crates/server-api/src/lib.rs#L7300)。実行中に新たに見つかった阻害要因は、[子操作ごとのエラーを含めて集めたまま](../../crates/workspace-server/src/server.rs#L3801)保存に渡す。[保存時の検査](../../crates/workspace-server/src/workspace_deletion.rs#L938)は上限を超えると更新全体を拒否するため、多くの子が一斉に失敗したときや一つの診断が長いときに、再開に必要な情報が一般的な実行失敗に埋もれ得る。

**改善・確認案**　子操作の詳細は子の記録に残し、親には対象・原因分類・残件の有無を持つ上限付きの要約を作る。長い多バイト文字列と表示上限を超える失敗を別々に発生させ、阻害中と判別でき、以前に確定した子の識別子も保たれることを確認する。

## Workdir の作成と観測

### 05　遅れて届いた詳細応答が削除済みの Workdir を再登録できる

**高・SQL 確認**　[詳細取得](../../crates/workspace-server/src/server.rs#L33012)は登録を読み、Runtime へ照会し、その結果を登録・更新兼用の処理へ渡す。この間に[削除確定](../../crates/workspace-server/src/workdir_removal.rs#L581)が登録を消せる。[書込み](../../crates/workspace-server/src/store.rs#L11129)は行がなければ挿入する。つまり物理的には削除が終わり、削除操作も完了しているのに、一覧には存在するという組合せが生じ得る。[一覧の再照合](../../crates/workspace-server/src/server.rs#L40442)にも同じ書込みがある。

[登録テーブル](../../crates/workspace-server/src/latest_schema.sql#L508)と [Runtime 削除中の書込みを止めるトリガー](../../crates/workspace-server/src/latest_schema.sql#L1174)を使い、参照先を最小限にした DB で登録、削除、元の観測値の再適用を順に実行した。登録行は復活した。[次回の一覧同期](../../crates/workspace-server/src/server.rs#L40481)で実体の不在を再確認できる場合もある。実際の通信遅延や物理削除は再現していない。

**改善・確認案**　新規登録は作成の確定だけに許し、観測の反映は同じ登録・生成元が存続する場合の更新に限る。更新対象が消えたら旧応答を捨てる。[容量照会の再確認](../../crates/workspace-server/src/server/workdir_capacity.rs#L93)を参考に、書込み側では照合と更新を原子的に行う。詳細・一覧の応答を削除確定後まで保留し、同名資源を作り直す場合も含めて検証する。

### 06　同じ作成依頼の遅れた失敗が、先に確定した登録を消す

**高**　[同じ操作の再送](../../crates/workspace-server/src/server.rs#L32703)が保留中の予約を共有しても、二つの呼出しがそれぞれ[未作成と観測して作成へ進める](../../crates/workspace-server/src/server.rs#L32843)。先に一方が[登録と成功を保存](../../crates/workspace-server/src/server.rs#L32977)し、他方が[既存ディレクトリのため作成を拒否](../../crates/worker-runtime/src/working_directory.rs#L1181)され、[リモート接続が失敗結果を返す](../../crates/workspace-server/src/hosts.rs#L7648)場合を考える。

[失敗処理](../../crates/workspace-server/src/server.rs#L32926)は操作を失敗にできるか確かめる前に[未接続の登録を削除](../../crates/workspace-server/src/store.rs#L11288)する。[完了状態の上書き防止](../../crates/workspace-server/src/workdir_create_operations.rs#L402)が成功から失敗への遷移を拒否しても、別トランザクションで消した登録は戻らない。成功の再送がその登録を使って詳細を返すため、結果の再取得にも影響する。

**改善・確認案**　操作の現在状態と試行の所有者を照合し、登録と結果を同じ DB トランザクションで確定する。外部作成の結果が不明なら予約済み ID で実体を確認し、他の試行が作った資源を後始末しない。二重送信で双方の事前照会を終えてから成功と失敗の到着順を入れ替え、操作結果・登録・実体が一致することを確かめる。

### 07　Web からの作成で応答を失うと再試行が別の依頼になる

**高・関数確認**　[新規 Worker 画面内の Workdir 作成](../../web/workspace/src/routes/w/%5BworkspaceId%5D/workers/new/PageContent.svelte#L258)は送信中の連打を抑えるが、操作 ID を付けていない。[Web の変換](../../web/workspace/src/lib/workspace/api/workdirs.ts#L307)に画面と同じく ID を省いた入力を渡すと、送信用の要求にも ID がなかった。[Server](../../crates/workspace-server/src/server.rs#L32545)は省略時に毎回採番し、[別の Workdir を予約](../../crates/workspace-server/src/server.rs#L32633)する。作成済みで応答だけが失われたとき、再試行で別の複製が残り得る。

**改善・確認案**　画面で作成意図が決まった時点の ID と入力を保持する。結果不明ならその依頼を照合し、利用者が明示的に別の作成を選んだときに新しい ID を作る。初回成功後の応答だけを遮断し、再試行後に登録と実体が一つであることを確認する。処理中の再送もあり得るため 06 と併せて扱う。

### 08　同じ空白の selector が初回と再送で違う入力になる

**中**　[公開要求](../../crates/server-api/src/lib.rs#L8425)は任意の文字列を受ける。[初回](../../crates/workspace-server/src/server.rs#L41446)は空白だけの文字列を除くが、[既存操作の照合](../../crates/workspace-server/src/server.rs#L32557)では[明示された未加工の文字列を優先](../../crates/workspace-server/src/workdir_create_operations.rs#L22)する。未指定と空白ありは[異なる指紋](../../crates/workspace-server/src/workdir_create_operations.rs#L57)になるため、同じ JSON を再送しても入力不一致になり得る。設定変更を必要としない。

**改善・確認案**　省略・空白・明示値の意味を受付時に一度だけ定義する。空白を許さないなら予約前に拒否する。省略時の既定値の解決と再送時の保存値照合を分け、各入力で初回と完全再送の判断が一致するか確認する。

### 09　一覧の件数制限で Worker の接続が表示から消える

**中**　[Worker 一覧](../../crates/workspace-server/src/server.rs#L39326)は [Workspace 全体を更新順に区切った Workdir](../../crates/workspace-server/src/store.rs#L11198)を結合に使い、[範囲外の接続先を黙って飛ばす](../../crates/workspace-server/src/server.rs#L40284)。最近更新された Worker が古い Workdir に接続していると、接続の記録はあっても一覧で見えない。[Runtime 別一覧](../../crates/workspace-server/src/server.rs#L40087)も全体を区切った後に対象 Runtime で絞る。対象外と未取得を利用者が区別できない。

**改善・確認案**　Worker のページを決めた後で、そのページの接続先を ID でまとめて取得する。Runtime の絞込みは件数制限より前に行い、続きの有無を返す。Worker には接続先より新しい無関係の Workdir を上限以上用意する。Runtime 別一覧では[直前の同期](../../crates/workspace-server/src/server.rs#L40464)でも更新順が変わるため、同期後に対象外の行が先頭を占める条件を作って確認する。

## Worker の実行と履歴

### 10　実行終了後の Pause で再開に必要な状態が欠ける

**高**　次の順序で Controller と Engine の判断が分かれる。

1. Engine は実行を完了し、[再開用のターン数を解放](../../crates/agen/src/engine.rs#L803)して[結果を返す](../../crates/agen/src/engine.rs#L1490)。
2. Worker が[終了フックや保存後の処理](../../crates/worker/src/worker.rs#L8429)で [Journal への記録要求](../../crates/worker/src/feature/builtin/journal.rs#L551)などを待つ間、Controller はまだ実行中として [Pause を受け付けられる](../../crates/worker/src/controller.rs#L3736)。
3. [完了の受取り](../../crates/worker/src/controller.rs#L3633)では Pause 要求があれば完了を一時停止に変える。[再開要求](../../crates/worker/src/controller.rs#L3148)はこの状態を見て受理されるが、[Worker の再開](../../crates/worker/src/worker.rs#L8112)はターン数が必ずあると仮定し、`expect` で panic に達し得る。

[既存テスト](../../crates/worker/src/controller.rs#L5422)は模擬した完了から一時停止への変換を期待する。実 Engine で再開できることまでは確かめていない。

**改善・確認案**　実行を終了したか、中断点を保存したかを Engine の結果で決める。再開用データを持つ結果からだけ再開可能な状態を作り、遅れた要求には既に終わった事実を返す。終了フックで待機させて Pause を送り、完了後の Resume と次の新規入力まで通す。実際に一時停止した場合のターン予算も確認する。

### 11　Notify は古い受領記録が消えると同じ通知を新規として受け付ける

**高**　[通知受付の契約](../../crates/protocol/src/lib.rs#L1297)は同一要求の再送で通知を二重追加しないとする。[Worker](../../crates/worker/src/worker.rs#L375)は Submit の記録を保持する一方で、Notify は送信元共通の保持枠から古い順に捨てる。[再送の照合](../../crates/worker/src/worker.rs#L3219)はこの記録だけを使う。最初の応答を失い、後続の通知を処理して枠が一巡した後に同じ要求を送ると、再びモデル入力になり得る。異なる本文への ID の使い回しも区別できない。

**改善・確認案**　同じ Session で再送できる期間と記録を捨てられる条件を一緒に決める。無期限の照合が必要なら永続索引を持ち、有限なら送信側と合意した期限切れを識別して拒否する。単に保持数を増やしても境界が移る。上限前後で同一本文と異なる本文を再送し、再起動後と[一時停止中](../../crates/worker/src/controller.rs#L3043)も追加入力・再開が重複しないことを確認する。

### 12　未供給の通知が件数とバイト数の上限から外れる

**高**　[受付時の合計](../../crates/worker/src/worker.rs#L3229)は待ち行列だけを数える。実行中の通知を[受理直後に移動](../../crates/worker/src/controller.rs#L3912)すると、[投入準備中の列](../../crates/worker/src/worker.rs#L3291)には本文が残るが次の受付の合計から外れる。モデル応答待ちなどで消費が止まっている間も、未供給分の合計が増え得る。

さらに、[受付時の保存](../../crates/worker/src/worker.rs#L2952)は投入準備中も含む状態全体を追記し、[ミラー](../../crates/worker/src/segment_log_sink.rs#L143)が保持し、[購読開始時](../../crates/worker/src/segment_log_sink.rs#L246)に複製する。同じ長さの通知を消費せずに n 件受け付けられる区間では、追記される本文の総量は 1 件分から n 件分までの和になる。実際の停止点や消費メモリは未測定。

**改善・確認案**　受付で確保した容量は、履歴への投入確定か明示的な破棄で解放する。移動では総量を変えない。残る書込み量は差分記録と復元の区切りを比較する。応答を保留し、件数だけ、次に総バイト数だけを超える入力を送り、拒否・消費後の再受付・再起動後の残量を確かめる。

### 13　復元記録の一部が壊れると Submit 受付と添付照合が空のキューを使う

**高**　JSONL が読めても、最新の [PendingActivationState の復元](../../crates/worker/src/worker.rs#L3883)で型が合わない、または同居する機能呼出しの受領記録が不正な場合がある。この経路では呼出しの再実行を止めるフラグだけを立て、待機入力や Submit の受領記録もまとめて復元しない。[復元の後続処理](../../crates/worker/src/worker.rs#L10313)はそのまま進み、[添付ファイルの保持対象](../../crates/worker/src/worker.rs#L3477)を照合する。[通知起動や再開には防御がある](../../crates/worker/src/worker.rs#L7695)が、[添付の保持解除](../../crates/session-store/src/uploaded_file.rs#L679)が起こり得るほか、[通常の受付](../../crates/worker/src/worker.rs#L3073)では過去の要求が見つからない。ファイル全体が構文エラーになる場合とは条件が異なる。

**改善・確認案**　拡張記録が存在しない場合と、存在するが解釈できない場合を復元結果の型で分ける。後者は対象 Session の再受付と添付回収を保留し、復旧に必要な診断を返す。待機入力・受領記録・添付を一緒に持つ最新の記録だけを不正にし、二重受付も保持解除も起きず、他の Session を開けることを確認する。

### 14　巻き戻し直後と再起動後で Flow の有無が変わり得る

**中**　[巻き戻し対象の選択](../../crates/worker/src/worker.rs#L10618)は、同じ Segment 内で Flow 開始より前の入力も選べる。以下は書換えフックが許可する場合に限る。[巻き戻し](../../crates/worker/src/worker.rs#L6088)は受領記録を保持して履歴や Task を復元するが、実行中の Flow を同じ履歴から構成し直さない。開始記録を除いた直後は[メモリ上の状態](../../crates/worker/src/worker.rs#L7142)で次の Flow を拒否できる。再起動は[残った拡張記録](../../crates/worker/src/worker.rs#L10706)を使い、先に[圧縮](../../crates/worker/src/worker.rs#L9324)すると古いメモリ上の状態を再保存し得る。

**改善・確認案**　Flow が会話とともに戻る範囲を定義する。履歴に従うなら置換後の記録から状態を作り、維持するなら境界を越える巻き戻しを拒否するか、維持する根拠を明示的に保存する。外部の実行済み操作を巻き戻した扱いにはしない。直後・再起動後・圧縮して再起動後で次の Flow の受付と表示を比較する。

## レビューと保存の費用

### 15　Ticket に関係する MR の先頭ページを全件として使っている

**中・SQL 確認**　[list_for_ticket](../../crates/merge-request/src/lib.rs#L1518)は一覧の最初のページから項目だけを返す。[Ticket の投影](../../crates/workspace-server/src/authority.rs#L663)と[レビューの対象集合](../../crates/workspace-server/src/server/review_status.rs#L5)がそれを全件として使う。対して[レビュー依頼の保存](../../crates/merge-request/src/lib.rs#L897)は同じトランザクションで[関係する全 ID](../../crates/merge-request/src/lib.rs#L1798)と比較する。保存側は不足を拒否できるが、要求を作り直しても同じ不足が起こる。

架空の Ticket に MR を関連付け、[一覧 SQL](../../crates/merge-request/src/lib.rs#L1588)から実装と同じ件数を切り出して全 ID の SQL と比較した。100 件で一致し、101 件で 1 件欠けた。これは読取りの差であり、実際の API からその件数を作成する試験は行っていない。対象 MR 自体がページ外なら[自身の欠落](../../crates/merge-request/src/lib.rs#L863)でも拒否される。

**改善・確認案**　レビュー用には特定時点の全関連 ID と観測に必要な最小情報を取得する。表示用の一覧には続きの有無を返す。外部観測後に集合を再照合する防御は残す。上限の前後、対象が最古のとき、観測中に関係が増減したときで、本当の競合だけを拒否できることを確かめる。

### 16　小さな MR 要約を返すにも全履歴と外部観測が必要になる

**構造**　[一覧](../../crates/merge-request/src/lib.rs#L1646)は ID ごとに [load_mr](../../crates/merge-request/src/lib.rs#L1823) で全イベント本文を読み、[Server](../../crates/workspace-server/src/server.rs#L21644)は条件を満たす各行の公開元を順に照会する。詳細の要約でも[全履歴から判定](../../crates/workspace-server/src/server.rs#L21831)した後に[本文を除いている](../../crates/workspace-server/src/server.rs#L21907)。さらに[レビュー状態の取得](../../crates/workspace-server/src/server.rs#L22045)は関連 MR の観測と、内容の識別値を得るための Ticket 詳細取得を伴う。応答量が一定でも、履歴長・関連件数・外部応答時間で待ち時間が変わる。

**改善・確認案**　取消・失効を含む全証拠で判断する要件は維持する。判定に必要なイベントの識別子・関係・決定と、表示時だけ必要な本文の読取りを分離し、同じ判断で使う証拠を揃える。Ticket の内容照合には専用の読取りを使う。応答件数を固定して履歴長と関連件数だけを変え、DB 読取り量、外部照会回数、応答時間を測る。表示範囲外の取消によって承認が失効する例を比較に含める。

### 17　設定を一箇所直すたびに全祖先と本文を検査する

**構造**　[設定採用](../../crates/workspace-server/src/config_adoption.rs#L298)は書込みトランザクション内で候補を評価・保存し、[履歴の採用](../../crates/content-history-store/src/lib.rs#L210)が旧先頭からすべての祖先を[本文まで辿ってメモリに保持](../../crates/content-history-store/src/lib.rs#L177)し、到達済みの各オブジェクトにも登録を試みる。保存先で重複を除いても走査は残る。等量の異なる本文が毎回増える場合、n 回の新規採用で累計の訪問数は n の二乗に比例する。同一依頼の再送は保存済み結果を返すので別扱いになる。

**改善・確認案**　祖先の破損を新しい先頭の採用時に検出する保証は重要である。全量検査を保つ場合は本文を一度に保持せず、書込み前に安全に検証できる範囲と、確定時に再確認する先頭・内容を定義する。履歴長を変え、最大メモリ、SQL 実行数、他の書込みの待ち時間を測る。古い本文を壊した場合も採用を拒否できるかを併せて比較する。

### 18　Drive の未参照ファイルを通常運用で回収する主体が見当たらない

**中**　[Drive の更新](../../crates/workspace-drive/src/lib.rs#L452)は新しいファイルを作って参照を入れ替え、削除はメタデータから参照を除く。トランザクションが戻った場合もファイルが残り得る。[回収関数](../../crates/workspace-drive/src/lib.rs#L607)と[実ストレージのテスト](../../crates/workspace-drive/tests/storage.rs#L339)はあるが、対象コミットの Rust ソースを呼出し側から検索しても、稼働を続ける Workspace で通常の回収を進める製品経路を確認できなかった。[Workspace 全体の消去](../../crates/workspace-server/src/workspace_drive_host.rs#L149)は別の契機である。

**改善・確認案**　最新版しか見えないファイルでも、更新回数に応じてディスク使用量が増え得る。Host に少量ずつ回収する責務を置き、走査の再開・一巡後の先頭再訪・失敗の観測を定義する。同じファイルを繰り返し更新し、途中で書込み失敗も挟む。公開中の内容と再送結果を保ったまま未参照分が減ることを Host 経由で確認する。リポジトリ外の運用で補っているかは未確認。

### 19　Drive の読取りとファイル操作が Server 全体の書込みと競合する

**構造**　[Host](../../crates/workspace-server/src/workspace_drive_host.rs#L108)は削除予約と既存ハンドルの操作を直列化するため、[Server DB を Drive の接続に追加](../../crates/workspace-drive/src/lib.rs#L286)する。書込み可能な接続の[トランザクション](../../crates/feature-storage/src/lib.rs#L1483)は初めに書込み枠を取り、[チャンク読取り](../../crates/workspace-drive/src/lib.rs#L503)や[検索中の本文確認](../../crates/workspace-drive/src/lib.rs#L572)もその中にある。ファイル I/O が遅いと他の Workspace の書込みも待ち得る。18 の回収も[候補の上限とは別に全ディレクトリを走査](../../crates/workspace-drive/src/blob.rs#L238)する。

**改善・確認案**　削除開始後に古いハンドルを使えないこと、読取り中のファイルが回収されないことを先に固定する。Workspace 単位で読取り中の参照を保持する方式と現状を比較する。A の読取りを止めて B の書込み待ちを測り、A の削除予約・回収も同時に試す。排他を外すだけでは両方の保証を失う。

## Runtime と Standalone の後始末

### 20　Worker 一つの作成で全 Worker の保存用データを組み立てる

**構造**　ファイル保存を使う Runtime は、[作成の確定](../../crates/worker-runtime/src/runtime.rs#L4577)で共有状態をロックして [Runtime 全体の保存用データ](../../crates/worker-runtime/src/runtime.rs#L7516)を作る。[各 Worker の保存用レコード](../../crates/worker-runtime/src/runtime.rs#L9545)も構築するが、[実際の Runtime ファイルへの変換](../../crates/worker-runtime/src/fs_store.rs#L1856)では Worker 集合を使わず、対象 Worker は[個別に保存](../../crates/worker-runtime/src/fs_store.rs#L307)する。既存 Worker 数に応じた複製と[ファイルの同期](../../crates/worker-runtime/src/fs_store.rs#L2562)が共有状態の占有時間に乗る。

**改善・確認案**　復元に必要な全体像と Runtime ファイルへの書込み入力を型で分ける。まず不要な複製を除き、残る待ち時間を測ってから、対象別に直列化できる処理を判断する。既存 Worker 数だけを増やし、作成時の複製数と別 Worker への応答時間を比較する。保存に失敗した Worker を公開しない順序を維持する。

### 21　Restore の再試行回数を制限しても待機資源の総量は制限されない

**中**　[継続処理の開始](../../crates/worker-runtime/src/runtime/restore_continuation.rs#L264)は未解決の操作ごとに専用スレッドを起こし、同じ操作の重複起動を防ぐ。[再試行を打ち切った後](../../crates/worker-runtime/src/runtime/restore_continuation.rs#L482)は通知待ちに入り、完了した場合はスレッドを終えるが登録とハンドルは[所有者の破棄](../../crates/worker-runtime/src/runtime/restore_continuation.rs#L62)まで残る。未解決の操作数に応じた待機スレッドと、過去に完了した操作の登録残りは別の問題である。同期的に完了した全 Restore が対象になるわけではない。

**改善・確認案**　永続的な結果照会は保存記録に委ね、完了した実行資源は通知・参照との競合を解決して回収する。未解決分は並行数を制御できる実行器に登録する。異なる操作で保留と完了を繰り返してスレッド数と登録数を別々に測り、完了直後の再送で同じ実行を増やさないことを確認する。

### 22　Standalone の Journal は実行枠が空いても起きないことがある

**中**　[Job の同時実行数](../../crates/standalone/src/jobs.rs#L648)は後始末まで数えるため、結果が確定していても次の起動が一時的に拒否される。[Journal の起動処理](../../crates/standalone/src/subjektiv/journal.rs#L589)はこの場合も処理中の印を外して終了する。[未開始の予約](../../crates/standalone/src/subjektiv/journal.rs#L680)は残るが、[枠が空いた通知](../../crates/standalone/src/jobs.rs#L817)を待っていない。Memory 完了や次のターンがあれば動き得るものの、別の結果専用 Job が終わるだけでは進まない可能性がある。

**改善・確認案**　[Memory の起動待ち](../../crates/standalone/src/subjektiv/admission.rs#L126)と同じく、一時的な不足だけを再選択の対象にする。空き確認より先に待機を登録し、起動直前に元の予約・試行・書込み主体・期限を確かめる。他の Job で枠を埋めた後、新規入力を送らずに枠だけを空け、同じ Journal が一度だけ起動するかを確かめる。

### 23　Memory 統合が成功しても受領確認の失敗で引継ぎが止まる

**中**　[統合完了後](../../crates/standalone/src/subjektiv/admission.rs#L81)に結果の受領確認が失敗しても、エラーを捨てて起動担当を外す。[起動時の照合](../../crates/standalone/src/subjektiv.rs#L886)には再確認の機会があるが、ここでも列挙や確認の失敗を残さない。[書込み主体の引継ぎ](../../crates/standalone/src/subjektiv/journal.rs#L367)は Journal の未確認分を処理した後、種類を問わず未確認分が残っていれば拒否する。保存先が回復しても、同じ Host で引継ぎだけを繰り返すと進まない場合がある。

**改善・確認案**　未確認結果を所有する処理を残し、[統合の対象・入力・試行・保存済み結果](../../crates/standalone/src/subjektiv.rs#L974)を照合して確認だけを再試行する。受領確認の書込みだけを一度失敗させ、モデルの再実行や二重反映がなく、再起動を挟まずに引き継げることを確かめる。

## 利用者に返す状態

### 24　入力確定前の失敗が Web・TUI で受付成功に埋もれる

**高・関数確認**　[入力の結果](../../crates/protocol/src/submission_outcome.rs#L10)には受付のみ、入力確定、確定前の終端失敗がある。[同じ Submit の再送](../../crates/worker/src/worker.rs#L3073)には最初の受付区分と最新の結果が一緒に返る。初回の受付応答を失い、その後の入力準備が失敗した場合にも、受付済みという事実自体は変わらない。

[ComposerAdmissions](../../web/workspace/src/lib/workspace/console/composer-delivery.ts#L88) に送信、切断、再試行、同じ ID の受付イベントを順に渡した。上の 3 種類すべてで受付成功を返し、照合用の記録を消した。[Web の呼出し元](../../web/workspace/src/routes/w/%5BworkspaceId%5D/workers/%5BworkerRef%5D/console/PageContent.svelte#L1745)は一致する下書きを消し、開始区分なら表示用状態に実行中を代入する。[イベント反映時](../../web/workspace/src/routes/w/%5BworkspaceId%5D/workers/%5BworkerRef%5D/console/PageContent.svelte#L739)に再計算されるため、実際の描画までは断定できない。[TUI](../../crates/tui/src/app.rs#L1784)も[受付成否だけで送信を精算](../../crates/tui/src/app.rs#L1283)する。入力履歴や別のエラー表示はあり得るが、この経路では元入力と終端失敗が結び付かない。

**改善・確認案**　要求 ID ごとに受付と入力の結果を照合し、[再接続時の結果](../../crates/protocol/src/lib.rs#L1019)も反映する。実行中かは Worker の状態に従う。終端失敗の入力は編集して新しい依頼にできるようにし、送信後に行った別の編集は保持する。応答喪失後の再送と再接続の両方で Web・TUI の表示と再実行回数を確認する。

### 25　空ターンの取消で、どの入力が履歴から消えたか伝わらない

**高・関数確認**　Worker は[巻き戻せる空ターン](../../crates/worker/src/worker.rs#L7448)で[保存履歴とミラーを置換](../../crates/worker/src/worker.rs#L7061)する。[RunEnd](../../crates/protocol/src/lib.rs#L1497)には取消対象の入力 ID がない。[Web の投影](../../web/workspace/src/lib/workspace/console/model.ts#L1668)に利用者の発言と巻き戻し終了を順に渡し、[空の確定履歴と結合](../../web/workspace/src/lib/workspace/console/model.ts#L374)したところ、発言と実行統計が残った。新しい完全なスナップショットで投影全体を作り直す場合とは異なる。

TUI は[直近の送信内容を一つ保持](../../crates/tui/src/app.rs#L1395)し、[巻き戻し時に復元](../../crates/tui/src/app.rs#L2419)する。A の受付後、モデルの出力前に B の待ち行列への追加も受理され、編集欄が空の状態で A が巻き戻されると、B を編集欄へ戻す可能性がある。この順序の TUI は未実行。

**改善・確認案**　履歴を置換した範囲と対象入力の識別子を通知し、必要なら該当範囲の確定履歴を再取得する。下書きの復元は自分が送った該当要求に限る。A の取消後に B が一度だけ残り、別クライアントと再接続後でも履歴が一致することを確認する。

### 26　Console の手動再接続で履歴取得中の表示が解除されない

**中**　[履歴取得](../../web/workspace/src/routes/w/%5BworkspaceId%5D/workers/%5BworkerRef%5D/console/PageContent.svelte#L421)の途中で同じ対象を[手動で再読込み](../../web/workspace/src/routes/w/%5BworkspaceId%5D/workers/%5BworkerRef%5D/console/PageContent.svelte#L701)すると、古い応答は世代の違いで捨てられる。ところが終了処理は対象キーだけで再取得の印を消し、世代が異なるため取得中の印を戻さない。[次の更新](../../web/workspace/src/routes/w/%5BworkspaceId%5D/workers/%5BworkerRef%5D/console/PageContent.svelte#L574)も[取得開始の条件](../../web/workspace/src/lib/workspace/console/history.ts#L47)で止まり得る。

**改善・確認案**　対象と読込み世代を組にして取得中の要求を所有し、切替時に旧世代の待機状態を無効にする。旧応答が新しいスナップショットの直前と直後に届く両方の順序で、古い履歴を混ぜず、新しい要求だけが完了することを確認する。

### 27　Drive で別の項目を開くと、離脱確認から以前の下書きが漏れる

**高・関数確認**　[DriveController](../../web/workspace/src/lib/workspace/drive/controller.svelte.ts#L79) は項目別に下書きと受領記録を持つが、[選択後の状態](../../web/workspace/src/lib/workspace/drive/controller.svelte.ts#L177)には選んだ項目の分だけを出す。[ページの離脱確認](../../web/workspace/src/lib/workspace/drive-ui/DrivePage.svelte#L108)は[この表示中の値](../../web/workspace/src/lib/workspace/drive-ui/DrivePage.svelte#L46)で判断し、離脱時に Controller を破棄する。

通信を代替して同一 Workspace の A を編集し、未保存のまま、または保存の応答前に B を開いた。どちらも B では変更なし・未解決なしとなり、A に戻ると下書きが残り、保存中だった場合は結果不明の記録も残った。B から別機能へ離脱すると警告の条件を満たさない。ブラウザの遷移自体は未実行。

**改善・確認案**　破棄する範囲と同じ単位で未保存・要照会の項目を集計し、離脱前に対象へ戻れるようにする。本文の永続保存を前提にしない。A の再取得に失敗しても要求 ID で結果を照会でき、B からの離脱を取り消せることを確認する。

### 28　一つの不適合な応答が同じ接続の他の購読を巻き込む

**中**　[Web の受信処理](../../web/workspace/src/lib/workspace/multiplexer.ts#L296)は解釈できないフレームを[プロトコル異常として切断](../../web/workspace/src/lib/workspace/multiplexer.ts#L385)する。[切断時](../../web/workspace/src/lib/workspace/multiplexer.ts#L217)には[応答待ちの Messaging 要求も結果不明](../../web/workspace/src/lib/workspace/multiplexer.ts#L160)になり、[アクセス確認](../../web/workspace/src/lib/workspace/multiplexer.ts#L247)で拒否されなければ固定の待ち時間で再接続する。同じ購読の初期応答が毎回検証に失敗する条件では、正常な他の購読にも切断が繰り返される。現行の製品同士でその応答が発生したという観測はない。

**改善・確認案**　解釈できないフレームを破棄する判断を保つ。送信側で対象を識別できる配信失敗は購読ごとに返す。接続全体の不一致が続いたときは理由を示して自動再試行を止め、一時的な通信断では待ち時間を段階的に延ばす。正常な購読と不適合な購読を混在させ、未応答の要求を重複送信せず、問題解消後に復帰できるか確認する。

## 契約と実装の境界

### 29　Workspace ごとの初期化に Server 全体の仕事が入る

**構造**　[API の生成](../../crates/workspace-server/src/server.rs#L3576)は全 Workspace 共通のマップのロックを保持し、DB 読取りから[個別の復旧処理](../../crates/workspace-server/src/server.rs#L5700)まで待つ。加えて [Workspace ごとの初期化](../../crates/workspace-server/src/server.rs#L5432)は、[Server 共通のデータルート](../../crates/workspace-server/src/server.rs#L498)にある Plugin 保管先で[全体の参照集合とファイルを調べる回収処理](../../crates/workspace-server/src/plugin_catalog.rs#L711)を毎回行う。起動時は Workspace 数だけ同じ領域を走査し、途中の失敗は全体へ伝わる。既に構築済みのルーターを使う全リクエストがこのロックを取るわけではない。

**改善・確認案**　共通保管先の回収は Server が所有し、公開中のファイルを守る既存の排他を維持する。個々の初期化は同じ Workspace への要求だけが完了を共有し、共通 DB の異常と個別の復旧不能を分けて扱う。保管量を固定して Workspace 数を増やし、走査回数と起動時間、一つの初期化を保留したときの他の生成要求を観測する。

### 30　同じ WorkspaceApi 型でも複製した時点で使える機能が違う

**構造**　[WorkspaceApi](../../crates/workspace-server/src/server.rs#L2366) はストア・Runtime・各種の排他・背景処理の寿命をまとめて持つ。循環参照を避けるため、[観測用、Journal 用](../../crates/workspace-server/src/server.rs#L5648)、[Plugin 用](../../crates/workspace-server/src/server.rs#L5285)に構築途中の異なる時点で自身を複製する。どの複製も同じ型なので、[Worker 削除サービスの組立て](../../crates/workspace-server/src/server.rs#L2587)に必要な所有者が存在するかを引数から判断できない。

実際に [Journal の削除再開](../../crates/workspace-server/src/server/worker_input_handoff.rs#L800)は、その複製では参照元が空になることを知っており、別途所有者を保持してサービスの弱参照を差し替えている。現状はこの処理が必要な寿命を守っているが、再開経路を増やすたびに開発者が初期化順を把握する必要がある。

**改善・確認案**　観測に必要な読取り、削除に必要な操作、背景処理を生存させる所有者を分ける。削除サービスは必要な所有者を構築時に受け取り、構築後の差し替えを不要にする。通常と復旧の両方で、呼出し元を先に破棄しても必要な処理が完了し、終了後は循環参照が残らないことを確認する。

### 31　HTTP の型を使うだけで保存・実行実装への依存が入る

**構造**　[Rust クライアント](../../crates/client/Cargo.toml#L7)が利用する [server-api](../../crates/server-api/Cargo.toml#L12) は、[Ticket の公開表現](../../crates/server-api/src/lib.rs#L9287)に [SQLite と agen に依存する crate](../../crates/ticket/Cargo.toml#L7) を使い、[Drive の失敗表現](../../crates/server-api/src/drive_failure.rs#L9)にも[物理ストレージを含む crate](../../crates/workspace-drive/Cargo.toml#L8) を使う。型共有には変換の重複を減らす利点があるが、保存側だけの変更でもクライアントのビルド依存に入る。最終バイナリに全実装が入るという主張ではない。

**改善・確認案**　最初の候補は Drive の共有失敗型である。純粋な契約とストレージ固有のエラー変換を分離し、双方が一つの契約を参照できるか調べる。公開 JSON と生成型の一致、クライアント単独の依存経路、保存実装だけを変えたときの再ビルド範囲を比較する。Ticket は client からも直接依存するため、片側だけ外しても分離は完了しない。

### 32　削除の実行保証をソース中の文字の並びで判定している

**構造**　[起動時の復旧と子操作の先行記録を検査するテスト](../../crates/workspace-server/src/server.rs#L46549)はソースを読み、関数名を含む文字列の有無や出現順を検査する。復旧関数が書かれていても 02 のように到達前に失敗する場合、子の記録が先に書かれていても分岐によって実行されない場合を区別できない。逆に同じ振舞いを別モジュールへ移しただけで壊れる。[登録と消去の実 DB テスト](../../crates/workspace-server/src/workspace_deletion.rs#L2261)や[Drive の再構築テスト](../../crates/workspace-server/src/server/tests/drive_tests.rs#L83)は別の保証を実際に観測している。

**改善・確認案**　[テスト設計規則](../development/rust-testing-strategy.md)に沿い、外部処理の直前で待機させ、別接続から同じ子の記録が読めるか確かめる。応答待ちを取りやめても処理が継続し、状態照会で実行数が増えず、再起動時に未完の処理が選ばれることを対応する境界で検証する。そこで守れる振舞いの文字列検査は重ねない。
