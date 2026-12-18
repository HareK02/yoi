# T-921 #287：Server上位3群を外した有限診断と受入照合

**3群を含む通常選択で2走とも588/588。** 3群だけ外すとwallは2つの順序でそれぞれ97.230秒、210.070秒短く観測されたが、選択差・負荷差を含む。除外側1走は残したテストが失敗した。この比較は全体の時間配分を知るための診断で、通常成功・テスト削減の採用・同じ保証を保った高速化のいずれでもない。

## #17：全選択 A と除外 B

固定対象は `497ea34ff5c2b63302da03defc59589aad845f7d` / tree `4e3acd4d9f94fcf2c01fef9890d5bc775754d353`（計測4走とも追跡差分なし）。Linux x86_64、rustc 1.99.1 / Cargo 1.99.0 / Deno 2.9.8。同一Workdirの準備済みcacheで、Cargo feature/profile、4走の実artifact 140の package/target/executable/features/profile と `fresh` を照合。Server lib は features `[]`、test `opt=1`、debug infoなし、assert/overflow checkあり。通常runnerの軽量出力のみ。16はtop-level枠で、Serverは分割ごとに `--exact --test-threads 1`。通常のtimeout・隔離・結果記録を変えていない。別枠の外側準備buildは監視込み282.115秒（Cargo表示4m40s）。具体条件・再計算は[証拠索引](evidence-287/README.md)。

除外には [#284 の主分類](followup-284.md)を固定して使用。[分類規則](evidence-284/classify.cjs)と[全Server名](evidence-284/server-cases.tsv)を使い、#285の追加監査による未分類17件の再帰属は適用しない（採用するとTicket/Assignmentに2名増える）。副分類にだけ該当する名前や、他のbinaryの類似機能は外さない。

| #284主分類（Server libのみ） | 通常の実行名 | 通常からignored | Bで外す名前数 |
|---|---:|---:|---:|
| Plugin/Service |253|0|253|
| Ticket/Assignment |293|3|296|
| Journal |137|8|145|
| 計 |683|11|694|

**Server 2,451→1,757名、Rust全体8,930→8,236名。** 通常の307分割を組んだ後で名前だけ抜き、306の混合分割を詰め直さず、対象名を含まない1分割はそのまま。空分割は0。全588タスクの登録順・分割番号・binary・選択残存名と順序・除外名以外の引数・環境・cwdをinventoryで照合した。4走のRust終端を各名前と突合し、全名が1分割に帰属すること、一致するはずの終端の差はBの1失敗だけであることを確認した。doctestは各走13成功/21既存ignored、Web unit 990、component 975、UX tool 29、tool 35成功。任意E2Eは含まない。

| 実行順 | runner wall 秒 | 外側fresh build / 発見 秒（wall内） | 成功タスク / 全タスク | Rust成功 / 失敗 / 既存ignored |
|---|---:|---:|---:|---:|
| A |679.747|0.405 / 0.739|588/588|8,872 / 0 / 58|
| B |582.517|0.929 / 0.794|587/588|8,188 / 1 / 47|
| Bʳ |471.115|1.605 / 0.810|588/588|8,189 / 0 / 47|
| Aʳ |681.185|1.285 / 0.724|588/588|8,872 / 0 / 58|

各列は `summary.json` の値。runner timeout・取消は全走0。保存ログの取得と約2秒間隔の外部観測は4走共通で、監視側のwall（監視終了待ち込み）は順に680.879 / 584.222 / 472.718 / 682.221秒。差は計測境界であって、計測自体の負荷実験ではない。[#284の576.518秒](followup-284.md) や [#285の段階計時](followup-285.md) と別走。条件が異なるのでその値をAとして引き直さない。

## 残った仕事と末尾

下表は同じ[タスク索引](evidence-287/results.tsv)からの**並列タスク時間の和**（秒、各3桁値の和）。混合分割のAは3群と残存の両方を含む。したがってこの和の差も、除外した群だけのコストや、残存した各Server機能の個別秒ではない。今回の軽量記録で名前ごとの秒は測っていない。

| タスク群 | A | B | Bʳ | Aʳ |
|---|---:|---:|---:|---:|
| Serverの混合306分割 |8,883.932|7,158.165|5,747.562|9,451.687|
| Serverの変更なし1分割 |16.103|18.338|31.532|15.583|
| Server以外のRust 276タスク |1,481.291|1,909.787|1,482.548|1,203.281|
| うち Worker/Runtime 2 lib（上行に含む） |711.206|1,083.129|761.267|613.523|
| doctest（Cargo準備を除く） |22.399|23.961|31.076|27.950|
| Web unit / component |9.578 / 9.094|10.003 / 9.912|10.829 / 11.079|11.814 / 11.890|
| UX / tool |4.671 / 13.929|5.014 / 14.234|4.760 / 14.224|4.773 / 15.146|

登録順の維持は実時刻や実行重なりの一致ではない。保存時刻からの推定では、Server先頭の束は全走で開始2–4秒付近に投入されるが、例えば225号分割の開始は A 387.620 / B 232.420 / Bʳ 199.266 / Aʳ 424.399秒。最後まで残ったServer分割は各走294（終了595.216 / 511.349 / 401.445 / 627.209秒）。この分割自身は8→7名でもBで120.138秒、Aで74.548秒。**全体末尾はどの走でもServer外**で、Aは529 `api-macros/compile_fail`、Bは464 `subjektiv/subjektiv`、逆順の両走は509 `merge-request/store`。Aの528/529では実内部compileが走った（529のCargo表示20.15秒、後続B/Bʳ/Aʳは2.18/0.34/0.25秒）。外側が全てfreshでも内部cache等価ではない。

1分loadの観測 min/中央値/max は A **5.30/21.01/33.93**、B **22.08/33.56/64.29**、Bʳ **21.78/22.91/36.17**、Aʳ **21.44/24.08/36.36**。別scopeのCargo/rustc等が見えており、負荷は統制していない。順序を入れ替えても同条件下の繰り返しにはならない。上の差から3群の独立寄与・相互作用・通常側の改善幅は推定しない。

Bの225で残存の `subject_successor_adopts_spawn_completed_during_body_replacement` が失敗。HTTP request timeout、ACK gateの `Elapsed(())`、通常継承とspawn完了の重なりを要求するassertが記録された。他3走で同名 `ok` だが、同時負荷は原因と確定できず、通常選択での同症状再現もなく**未分類**。失敗・timeoutを診断から捨てたり、timeout延長や除外で修理扱いしたりしない。

## C-3 #1022–1024：保守する入口

測定基点では `AGENTS.md` から検証規則、通常runner、テスト設計には辿れたが、8領域の地図・固定IDは実験側にあり、開発規則から辿る保守入口がなかった。今回 [開発時のテスト地図](../../development/test-map.md)に責務・保証と非責務・固定IDチェックリスト・更新方法を置き、検証規則からリンクした。[旧索引](README.md)と旧固定チェック見出しは残して新入口に繋いだ。過去の到達・測定・X項目の当初の具体問いは履歴のまま、可変ケース数や新しい進捗台帳は作らない。

## F06/F07：seq5 Aと現行の正・負検査を照合

比較対象はMR `01a23d44-8858-7313-a48b-e3e313c310ac` seq5（承認 `01a23d4e-f66d-72b1-95b5-c3aea7594167`、当時のsource `f6a105892`）の **A**。現行A走の正確なstdout位置は下表（接頭辞込み完全名・逆順/除外側とrun IDは[再計算索引](evidence-287/README.md)）。旧名自体の再成功ではない。[旧名と旧期待の対応](../t921-history55-20261216.md)も参照。

| 行 | 現行の検査名・該当箇所 | 通常A/Aʳのログ | seq5 Aとの照合 |
|---|---|---|---|
| F06 | `new_job_and_same_session_restore_bind_locally_then_authorize_model_supply` — [feature_initialization_connected_tests.rs:798–868](../../../crates/workspace-server/src/server/tests/feature_initialization_connected_tests.rs#L798-L868)、共通 `restore_locally` [584–634](../../../crates/workspace-server/src/server/tests/feature_initialization_connected_tests.rs#L584-L634) | 006:66 `ok` | 実Factory/署名付きHostを通す。Stop後のローカルRestoreはGETなし、同Worker/Session/Segment・保持入力とmanifestを確認し、復元だけではモデル呼出は増えない。追跡Submit後、保持の凍結入力とcontinuationがモデルへ届き、署名付き供給200、呼出1→2。Worker・input digest・元run ID不変。 |
| F07 | `restored_job_with_revoked_policy_or_terminal_attempt_refuses_model_supply` — [同ファイル:871–990](../../../crates/workspace-server/src/server/tests/feature_initialization_connected_tests.rs#L871-L990) | 008:16 `ok` | 現在policyを失効させる場合、attemptを終端させる場合の両方でローカルRestore自体は成功。新Submitが完了したことをrequest IDで照合し、canonical `RunErrored`（protected supply）と署名付き供給403、GETなし、追加モデル呼出なしを確認。保存attempt状態・Worker・input digest・元run IDも期待どおり。復元時の認可を省いて供給時も通す、あるいはWorker不在やSubmit拒否で代用する検査ではない。 |
| F07 補足 | `signed_job_host_policy_origin_and_attempt_fences_stop_frozen_input_model_supply` — [subject_job_model_supply_tests.rs:215以降](../../../crates/workspace-server/src/server/tests/subject_job_model_supply_tests.rs#L215) | 243:7 `ok` | 別検査であり、seq5 AのRestore検査を代替しない。Journal/Consolidationの正当な凍結入力到達と、policy/attempt/必要なorigin・late hook・scope境界で追加（または初回）モデル呼出を止める条件を分担。旧body解放後もJournal自身の有効grantで供給できる正例を持つ（実Compaction成功ではなく、モデル到達と `CompactSummaryMissing`）。fixture上のorigin解放で実Controller取消を証明しない。 |

F06/F07の接続テストファイルはseq5承認sourceと同一。補足のテストファイルは現行でCompaction featureをfixtureへ組み込む差があるため、過去レビューをこの補足の現行実行に移し替えず、今回の `ok` とassertを使った。seq5 Aは有限な修理の承認であり、T-921全体・全試行の信頼性の承認ではない。

## 残る範囲

新しい製品/通常runner変更やskipはなし。残件は除外診断Bの未分類1件、負荷・内部cacheを統制した3群の独立寄与の未測定、[旧原因16行の証拠不足](failures-279.md)、別case T-935 と任意E2Eの未確認。これらを通常A/Aʳの現行失敗数に加算せず、逆に診断B・過去原因・別caseを通常成功で解決済みにもしない。稼働変更・case閉鎖・新しい高速化案の採用は行わない。
