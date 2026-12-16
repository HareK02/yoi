# Producer交代後にW-1209を操作できない問題

W-1209への操作が拒否された直接原因は、現在のProducerから対象を管理するcontrol grantが存在しないことである。grant継続機構は実装済みだが、追加調査により旧Producerの保存Feature初期化がNULLであり、子spawn後の継続接続hookを通らないことが分かった。通常restoreと親削除には、この旧形式を接続し直す入口がない。旧Producerを削除してから新本体を作る順序では、未接続grantの保持が間に合わない。対象grantの削除直前行・削除イベント自体は未採取であり、特定行の消失時点まで実測したものではない。

## 対象と調査範囲

- W-1209: `arcadia / 01a22443-ac5c-7d92-aa73-c3312cdf4df2`。
- 旧Producer: `embedded-worker-runtime / 01a20c90-6de1-72b0-bbcc-3c4be26bdf9f`。
- 現Producer: `embedded-worker-runtime / 01a27c96-f6b3-7442-beb4-ea42da0d4bf8`。
- 新規W-1736: `arcadia / 01a27c99-8e3e-7d11-b4d5-59e75fb419d0`。

照合したsourceは`8e8d19756241fcf778fca8a8ea6ca72fb3d3b147`と既存の未commit変更を含む作業ツリー。Server DBは`node:sqlite`の`DatabaseSync`を`readOnly: true`で開き、対象行とtrigger定義を限定照会した。保存Tool結果は対象callの時刻・結果を抽出し、プロンプトや認証情報は転載していない。稼働Workerへの新たな操作要求、入力再送、restore、再起動、権限・実データ変更は行っていない。

## 確認した事実

時刻は保存記録のUTCである。

1. 旧ProducerによるW-1209の作成成功は、Archive `wra_1d306a7e5005bf3051a66bdf9dc0031e`内のSegment `01a2238f-1709-7db3-94ff-3cee9bc9622d`に残っている。2026-11-28 22:25:49の`WorkerSpawn`結果（410行目、call `call_273e87d826ba4906aad888a722e48be8`）が対象IDと一致する。
2. 旧Producerの削除operation `wro_1d306a7e5005bf3051a66bdf9dc0031e`は2026-12-16 02:02:40.285 UTCに`succeeded`。保存されたJournal削除状態は`discard_unrecorded: true`であり、旧Producerのregistry行は存在しない。
3. 同じSubjectの本体として現Producerが02:03:18 UTCに作成された。保存reservationのsingleton世代は旧本体7、新本体8。
4. 現ProducerのSegment `01a27c96-f73f-7470-a0cd-ced9ee5311aa`で、02:04:22 UTCの`WorkerDetails`が404 / `worker_missing`を返した（49行目、call `call_a2f9318d3c5e4714bbeb7f4893fd973e`）。同時の`SearchSessionEntries`も対象が存在しないかアクセスできない旨で失敗した。ここで失敗したのは観測であり、restore成功・失敗を示す記録ではない。
5. Server正本にはW-1209のregistry行が`normal`で残っている。最新の保存観測は01:59:14 UTCの`idle`で、操作不能時より前の観測である。対象に関係する`worker_control_grants`は、controller側・subject側を合わせて0件。一方、W-1209自身のexecution grantは未失効で、旧Producerを起点とする同Subjectの委譲である。Worker自身の実行権限と、他Workerから管理する権限は別である。
6. W-1736は02:06:08 UTCに作成され、現Producerからの`spawned`管理grantと逆方向のnotify専用`reply` grantを持つ。両方に同Subjectの論理ownerへの継続接続が保存されている。

## 認可・継続境界との照合

[`authorize_control_permission`](../../crates/workspace-server/src/server/subject_authorization.rs)は対象のactive control grantがなければ`UnknownWorker`を返す。したがって、今回の404はWorkerの実体消失を証明しない。対象registryの存在と管理grant欠落は、この拒否条件に整合する。

[`worker_control_grant_endpoint_removed`](../../crates/workspace-server/src/latest_schema.sql)は、registryから削除したWorkerを端点とするcontrol grantを除去する。ただし`continuation_side`が対応する側に設定済みのgrantは保持する。稼働DBにも同じtrigger定義が存在する。この処理は通常削除とforce削除の共通境界であり、force専用の子Worker削除処理ではない。

[`worker_management`](../../crates/workspace-server/src/store/worker_management.rs)では、保持したgrantを現在のsingleton ownerへ投影する。既存の直接spawn関係を継続接続する処理もあるが、その入力は残っている未失効grantである。grant自体が削除された後は、同じSubject、起動履歴、作業領域の存在だけから管理権限を再発行しない。

## 引継ぎhookと旧形式データの追加照合

引継ぎ機構が未実装なのではない。今回の旧Producerには、実装済みhookを呼ぶための保存情報がない。

- 旧Producerの`worker_create_reservations.feature_initialization_json`と`initialization_binding`は両方NULLだった。作成日は2026-11-24。現Producerには`builtin:subjektiv`の`subject_body`接続とbindingが保存されている。
- 管理継続migrationの保存適用時刻は11月28日15:02:21 UTC、W-1209の作成成功は同日22:25:49 UTC。機構追加前に作った親を残したまま、その後に子を作ったケースに該当する。
- [`worker_feature_initializations`](../../crates/workspace-server/src/store/feature_initialization.rs)の8–20行は、親の保存初期化がNULLなら`None`を返す。これは旧保存証拠の欠落を新しい接続として推定しないための区別である。
- [`BackendInitializationRegistry::spawned`](../../crates/workspace-server/src/server/feature_initialization.rs)の275–289行は、上記が`Some`の場合にだけFeature adapterを呼ぶ。NULLの場合はエラーにもならず、継続接続をせずに戻る。子の通常control grantの保存はその前に[`persist_spawn_control`](../../crates/workspace-server/src/server/core_worker_creation.rs)で行うため、当初は旧親から子を操作できても、継続接続がない状態が成立する。
- [`SubjektivBackendAdapter`](../../crates/workspace-server/src/server/subjektiv_worker_initialization.rs)の504–565行にある本番入口は、本体create予約時の`reserved`による既存grant接続と、子spawn後の`spawned`による個別接続である。通常restoreには呼出しがない。親削除の[`commit_worker_removal`の実装](../../crates/workspace-server/src/retention.rs)も、registry削除前にこの接続処理を実行しない。
- 本体createの`reserved`呼出しは[`server.rs`](../../crates/workspace-server/src/server.rs)の7140行付近にある。一方、[`subject_body::start`](../../crates/workspace-server/src/server/subject_body.rs)の429–507行は`expected_current`があればrestoreへ直接進み、create予約を通らず戻る。「既存本体を開始し直す」だけでは、既存grant全体を接続するhookは実行されない。今回、新本体createは親削除完了後なので、その時点で既存grantを走査しても、既に除去されたgrantは採用できない。

Git blameでは、NULLを除外して`None`を返す分岐と`Some`限定のspawn hookは11月25日から存在する。これは現在の未commit変更で追加された動作ではない。ただし当時の稼働binaryのsource同一性や対象行の削除イベントを、この静的照合から証明したものではない。

稼働DBからread-onlyで取得した実trigger定義を、独立した`:memory:` SQLiteの最小テーブルへ適用して確認した。親を削除すると、`continuation_side = NULL`のgrantは0件になり、`controller`接続済みのgrantは1件残った。2条件とも期待どおりだった。この実験は削除境界の確認であり、W-1209を使った統合再現や履歴上の行削除の証拠ではない。

追加調査で特定できた不成立条件は、旧Producerの保存初期化欠落によるspawn hookのスキップと、削除前の再接続経路の欠落である。旧Producerを先に削除することで、その後の新本体create時に行う既存grant採用では救えなくなる。削除前の対象grant行は残っていないため、別の先行削除・失効の有無まで断定しない。

## 対応対象と残件

利用者は本件を旧データのマイグレーション不備と整理し、今から修正を適用する対象環境がないため、今回は修正を見送ると判断した。以下は不備の対応範囲を示すものであり、修正や稼働データ補正を実施する計画ではない。

対応対象は新しい引継ぎ機構の追加ではなく、保存初期化のない旧本体を既存の継続接続機構へ接続する認可済み経路と、親削除より前に関係を保護する境界である。新規spawn時の継続接続だけでなく、旧本体の初期化NULLを保持した環境で「子spawn→親削除完了→同Subject本体再作成」を検証対象にする。保存初期化を推定で埋めたり、明示失効、別Subject、Jobの管理制約を免除したり、履歴から無条件に権限再作成したりする修正にはしない。

既に管理grantがないW-1209の復旧は別の認可済み操作として扱う必要がある。本調査では既存Workerの復旧や新規Workerへの作業採用は実施していない。W-1736に管理権限があることも、旧作業・検証証拠の採用や作業完了を意味しない。

製品コードは変更せず、この報告のみを追加した。検証は文書のリンク・空白・差分と命名検査を対象とし、build・製品テスト・稼働環境での再現操作は実施しない。
