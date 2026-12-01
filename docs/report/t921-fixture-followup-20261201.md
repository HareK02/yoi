# T-921 F04/F54の正規fixture追随（2026-12-01）

## 成果と原因の範囲

**現基点で2失敗をexact再現し、製品規則を変えず正規fixtureへ追随して本来の後段assertを通した。** 性能変更とは別差分であり、失敗して未到達だった仕事を実行短縮に数えない。基点は `ed2eae3b45bd3a34e98b66d295645984ec80d7d8` / tree `6c17f327f8e18161b302af44734e72692b4f7ebd`。W1219の旧source監査 result `01a23122-99e2-71f0-84ad-4a9acb4323a6` と補足 `01a231fe-d062-7cf0-9a34-5e8be9589506` をtyped全文読取し、新実行と分けて再利用した。

- F04 `server::tests::cleanup_http_entry_publishes_atomic_catalog_removal_without_runtime_event` は修正前2.014785秒で実WS購読時BrokenPipe。actor Extensionだけで実資格がなく、operation-time再認証を満たしていなかった。同moduleの既存 `authenticated_protocol_fixture_router` へ1行接続し、実storeのtokenを供給する。Runtime projection consumerを落とすfault、acting/observing/freshのsnapshot・Removed、catalog/retention/REST・receipt再送assertは不変。修正後2.635967秒1P、初めて後段まで実到達した差であり速度悪化の比較ではない。
- F54 `subjektiv::journal::tests::connected_compaction::local_host_compaction_freezes_pending_journal_through_request_and_durable_seed_during_update` は修正前0.438726秒で `publication_denied: restore requires separately confirmed Session attribution`、モデル要求/compaction前に停止。旧fixtureのHost登録だけではlocal receiptがなく、保存key `journal-test` とHost/manifest `standalone-{id}` も不整合だった。F54専用fixtureを**最初から正規 `WorkerBootstrap::prepare` + 実LocalHostで生成**し、同Session/Subjectの保存Confirmedを検査する。保存key/manifest/Host identityを揃え、そのSessionの元historyを作り、正規active-head CASでmaterializeしてから元のattached **no-repair `prepare_restored`** を通す。既存materialized SessionをNewSessionへ置換する回避ではなく、生成時点で正しいfixtureを作る。一般Fixture/default callersは変更しない。手書きConfirmed、Host存在だけからの捏造、restoreの自動repairはない。bootstrap専用モデルは要求が来ればpanicする。修正後0.670909/0.632532秒の2P、元interleave（最初の実Request保存後にAFTER更新）と凍結BEFOREのRequest/seed一致・1回だけ・AFTER非混入・checkpoint/Job未完/同generation/元segment不変までpass。

## 追加の拒否境界と所有

新 `worker_operations_tests::workspace_subscription_refuses_missing_revoked_and_foreign_origin_credentials` は実public router/loopback WS/本物のbrowser sessionを使用。無資格/foreign OriginはHTTP401/403またはpolicy Close1008、失効は同じ資格で先にsnapshot成功→実session失効→1008を要求し、protected TextやBrokenPipeを成功扱いしない。3入力1case、2.337021秒1P。既存API再認可・overflow拒否と別にWS writer接続を確認する。

新実行した既存ownerは、snapshot正例、同senderの資格/会員失効拒否、cookie foreign Origin拒否、overflow前の失効拒否、実LocalHost attribution判断/再開、登録中writer失効、Workerのmissing/legacy_unknown/outcome_unknown/failed **no-repair restore**（Host requests0/metadata不変）、確認済みpin復元、matching/ambiguous legacy確認、遅延応答CAS拒否。後者の実symbolは `worker::build_summary_prompt_tests::*` で、source上のmodule名推測を実登録名と混同しない。認可/保持/隔離/取消回収や製品コードは変更していない。

## 検証証拠・費用・未実行

全command/raw/result/環境/dirty patch/source hash/資源は同Workdirの `target/t921-dominant-20261201/`。`B-validation.json`（SHA-256 `9bc3bcd19a22408011cc81df962027e2528037d20457ab330193b6d83e44238b`）は140ファイルhashと各結果を保持し、`summarize-B.cjs` で照合する。任意cloneでrawが読めるとは約束しない。

- **修正前2Fを新再現、修正後15pass invocations/14名**（F54のみ2回）、0ignored/timeout/cancel。B-owners `selected-1796136276045` の先頭9件と `selected-1796136344775` のWorker5件、先行F54 `selected-1796136000979` がpass。baselineは `selected-1796134834174` / `selected-1796134881338`。
- Worker filterを2回誤り各0selected、driverはfooter mismatchで失敗。passへ数えず、保存binaryの実listingからexact名を取得して5owner全到達した。初回buildは追加負例の `Duration` alias誤用で56.791948秒/exit101（standalone compileは完了しF54初回で使用）、`std::time::Duration` へ修正後221.778396秒/exit0。各build1200秒上限。ビルド失敗/未到達をbaseline再現や実行passにしない。
- 通常workspace compile-onlyは `cargo test --workspace --exclude yoi-e2e --no-run --message-format=json`。通常外側sccache/KACHE継承、各実行は現行 `tools/test.ts` の `prepareTestIsolation/execute`（HOME/Git/temp分離、wrapper無効）を再利用。exact/libtest1、各case180秒、Linux x86_64/rustc1.99.1/Deno2.9.8。Server/standaloneの既存profile/featuresを変更しない。
- root `cargo check` 5.057307秒、`cargo fmt --all -- --check` 5.978767秒、命名検査0.608612秒、diff-check pass。保存Server binary SHA `882fa6d81014e8d97d8d045668f727b6895b9504dcdd2931efdcf4e0c98a1af6`、standalone `6651d5b72a100ef6e0b8d7ad14b91fc430f3242ef8524adce5909e93898e8766`。helperのsource修正と同file既存bodyのrustfmt整形を含む。
- Aの250.954731秒diagnostic準備build/53.178761秒caseは**別成果の診断費**。Bの性能効果へ移さない。command合計はscope全体wallでなく、build/検証/解析/reviewも分ける。資源monitorは各driver保存、疎なsamplingをpeakRSSや全host同負荷の証明にしない。
- **追加root0、標準 `deno task test` / Server・standalone・Runtime・Worker全crate / 明示E2E / ignored body / UIは未実行**。現scopeの有限exact/owner確認であり全体成功ではない。T924/T925・別製品修理・他失敗修理を開始せず、旧48nonzero suites/54failed casesのうち全体で何件解消したかは最終root未実行なので未認定。6748.698case秒残差/全体受入は未達のまま。総scope5400秒、期限15:47:50Z、close/cleanupなし。
