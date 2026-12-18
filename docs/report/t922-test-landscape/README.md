# T-922 / T-921: 全テスト領域の分析索引

これはT-922の初回観察とT-921の追観測を固定IDへ対応させる**source固定の分析記録**であり、現行仕様・成功台帳・schedulerではない。静的所属、実行結果、改善の採否、残る未知を分ける。初回snapshotは保存し、後続の到達は版ごとの追補から読む。チェック数を全体改善率にしない。

## T-921 #284–285：最終版の機能別・ケース別時間

- [通常576.518秒と同じ選択の個別時間診断](followup-284.md)：全Server分割の機能別帰属、遅いテスト・内部要因・優先度、既存チェックリストへの対応。
- [#285 上位3群の段階測定と受入範囲](followup-285.md)・[共有索引/再計算/再現](evidence-284/README.md)：どこを先に短縮すべきか、維持すべき検査と未測定の境界。

## T-921 #281–282：通常条件の段階計時と外部grant fixture

- [外部grantの不要なGit/source Workdir準備を省く](followup-282.md)：代表3ケースの段階、共通fixtureの範囲、16枠の順逆比較と通常全体への効果の限界。

## T-921 #279：通常583.548秒の内訳と、失敗行の現行証拠

- [時間の判断入口](followup-279.md)：実時間と占有、長いServer分割と末尾、反復で確かめた効果と適用範囲。
- [旧55行と後発の照合](failures-279.md)：verify277の個別成功位置と、当時の未確定原因・現行に残る検証不足を分ける。

## T-921 #275：Jobと停止証明の観測順、DB二重保存の対照

- [境界の再現と通常16並列の順序交替](followup-275.md)：RUST-X1–4、RUNNER-X1–3、BUILD-X1。

## T-921 #273–274：既存差の逆順測定と記録Jobの内訳

- [外部競合、SQLiteの同期診断、記録の処理と観測待ち](followup-273.md)：RUST-X1–4、RUNNER-X1–3、BUILD-X1。

## T-921 #271：第122と新規APIの共通準備

- [上位3件の内部時間、Hostロック確立の反復比較、通常対照](common-271.md)：RUST-X1–4、RUNNER-X1–3、BUILD-X1。

## T-921 #267–269：停止・復元の順序と準備済み通常一式

- [終了証明の負例、継続処理と所有確認、受入6項目の差分](order-267.md)：F33、RUST-X1–4、RUNNER-X1–3、BUILD-X1。

## T-921 #265：Server直列分割の時間上限（#18、n1）

- [第26・30と並走群、同じ対象での分割比較と通常結果](timeout-265.md)：RUNNER-X1〜3、RUST-X1/X2/X4、BUILD-X1。時間上限への余裕と経過時間の費用を分けて記録。

## T-921 #263：第37・58分割（#18、n1）

- [応答喪失4条件・再割当・後継・ABA・履歴追随](split-263.md)：RUST-X1–4、RUNNER-X1–3、BUILD-X1。読取前の履歴準備は局所短縮。#262の採用版実績と通常全体の比較限界を併記。

## T-921 #257・#258：起動時のSubject削除復旧（#18・n1）

- [新規392回・既存6回・保留あり7回の区別、同期の順逆比較と通常全体](start-257.md)：RUST-X1/X2/X4、RUNNER-X1/X2、BUILD-X1。初案は所有台帳作成後のroot同期が抜けるため撤回。競合下の初案2回434/434は修正版の検証に使わない。台帳準備後のroot同期を残す修正版で実ストア初回は順逆8組で短縮、通常434/434成功。再openと全体短縮は未確認。

## T-921 #255：第40分割の上位ケースと共通準備（n1）

- [Service・Chat・Journalの区間、代表32本と順逆比較](service-255.md)：RUST-X1/X2/X4、RUNNER-X1/X2、BUILD-X1。Serviceの不変入力だけ梱包を集約。対象3件では短縮、混合経過は逆転し全体効果は未確定。通常2回434/434成功。

## T-921 #253：受入6の証拠差分（n1、RUST-X2/X3）

- [#96 expiryの監査3項目、負例と旧原因の不足情報](audit-253.md)：実解放・復旧の担当を強化。通常選択は不変、434/434成功。
- [消去後503の8例](erased-253.md)：旧計画の再実行と在庫取得の両失敗6例、初回計画前の在庫失敗2例。到達した分岐と内側の原因を区別。

## T-921 #251：同版の並列数比較と受入条件

- [#249の569.638秒の内訳と、同一版・準備済み12→16→16→12枠](warm-251.md)：RUNNER-X1/X2、BUILD-X1、RUST-X1/X4。既定16枠でwallは平均135.159秒短縮し、延べは増加。固定並列の局所改善とは別。
- [旧55・後発の差分と未確定のID](accept-251.md)：RUST-X2/X3、RUNNER-X3、n1–3・29・130–141等。通常4回各434/434、担当78名を個別照合。旧原因の確定、別案件の完了、64段階・24問の全面達成ではない。145対象の判定数は不変。

## T-921 #249：通らなかった順序を固定し、認証設定の重複削減を検証

- [F11・Restore の追加検査と負例、F33 の診断限界](order-249.md)：n1・2、RUST-X2/X3。通常2名追加、145対象の分母・R138/P0/U7 は変わらない。
- [再 open の頻度と比較、最終検証](auth-249.md)：n1、RUST-X4、RUNNER-X1/X2、BUILD-X1。16枠の順逆で効果が反転し撤回。順序検査を残した最終 warm は569.638秒、434/434。全体短縮の証明ではない。

## T-921 #247：増分と繰返しの負荷は別

1. [なぜ通常全体が26.589秒長く見えたか](delta-247.md)：同じ154分割のうち133本が延び、上位10本以外にも増分の82%が残る。15:51の途中記録は同一選択の比較に限る。外部負荷や版が原因とは確定できない。
2. [権限変更2件の準備](plugin-247.md)：Peer は各0.5秒未満、独立した Fixture は約28秒。何を共有してはいけないかと、起動済み API の認証設定で重複する準備を分けた。
3. [旧55行と後発失敗の検出範囲](gaps-247.md)：現在の担当、通っても見落とし得る順序、失敗の段階が分からないものを区別。旧原因の復元や未修理の解消を意味しない。

### 固定項目の読取り方（基点 `f3d5e3606`）

- **145対象**：通常の実名あり138、空7。下の #245 の R138/P0/U7 を継続。[空の理由・別担当](review-edges-245.md)を15:41の `inventoryRef` と再照合。n130–136 順に空のログ427, 428, 431, 429, 430, 432, 433。別担当のログは順に403、379、383/394/422、413、388、402、375/425/423。各終了0、後者11本には計110名の選択があるが、空7行の試験ではない。空行では起動と終了以外の故障検出を評価できず、無効化もしない。
- **64段階**：下の初回表（8領域×8段階、限定チェック10）は当時のまま。今回の追加根拠は RUST と RUNNER の L/M/J（選択・測定・判断）、後発失敗の検出範囲 V に限った読取り。領域全体の I/V/R/P や完了数には繰り上げない。別の変更の承認を流用しない。
- **24問**：下の #245 の領域対応に対する差分。RUST-X1 は通常の Server 2,450名の複数回突合、X2/X4 は受理境界と準備の内訳、X3 は復旧順序の不足を追記。RUNNER-X1 は正常終端時と一部しか結果がない回を区別、X2 は同時実行の時間帯と投入順、X3 は結果欠損の範囲まで。中断時の全子回収は証明できない。DOC 2問、WEB・UX 各3問、E2E 4問、BUILD 3問、TOOL 2問は従来の限定判断と未測定範囲を維持する。24問を24件の追加テストにはしない。

## T-921 #245：どこで待つか、何を変えたか

**まず時間順に読む。** [旧約1200秒（8枠）の対象・付け外し・内部処理](time-old-245.md)と[変更前の通常616.579秒（16枠）の区間・付け外し](time-now-245.md)は別の実行。次に[現行のケース別秒数・短縮判断・変更後の通常実行と失敗](cases-245.md)へ。#17・18の問いに対し、経過、延べ、枠待ち、実際に除外した差を分けた。旧→現行の差は採用効果ではない。

### 残22対象の再判定

[#239 の固定145行](inventory/review-coverage-fc9a1488a.json) → #241 → #243 の順に差分を適用。`b4615b0a7` で **123/7/15 → R138・P0・U7**。下記資料中の部分合計はそれぞれ #243 にその資料だけを適用した値。Rは[効率判断の範囲](review-coverage-fc9a1488a.md)。実行選択が空の7行も残し、全145件の検出を確認したとはしない。

- [1・2・3](review-core-245.md) P→R、[7・26・29・53](review-libs-245.md) P→R、同資料の15・31・41・61 U→R。故障群・共通準備に対応付けて判断し、全assertの同値証明や全ケースの内部秒数は含めない。
- [130–140](review-edges-245.md)：137–140 U→R。130–136は選択0でU維持。空の理由と別入口をID別に示す。実行されない本文や別featureを見た扱いにしない。
- 最終コードで変わったのは2の単発障害の検査と56の旧行投入のみ。[56の候補](review-store-243.md)のうち投入は採用、一覧準備は見送り。2の自律処理そのものは別試験で確認する。いずれもR維持。旧143行からの増分は下の #236–239 を参照。

### 初回の64段階・24の問いへの対応

8領域×S/L/M/J/I/V/R/Pと、[初回の領域別資料](evidence.md)から辿る24の具体的な問いは**論理対象145や受入条件6とは別**。ここでの段階Rは独立レビューであり、上のRとは違う。旧snapshotの限定checked 10/64を遡及更新せず、今回は次の範囲だけを補う。各行を領域全体の8段階完了や24問の全解消には換算しない。

|領域と問い|今回までに確認できる範囲|確認していない範囲|
|---|---|---|
|[Rust](rust.md) X1–4|通常名と故障群・必要な接続（L/J）、Serverと復旧・移行前投入の代表M、56のI/V|全名と全補助処理の個別対応・全移行負荷の分離|
|同資料 DOC X1–2|通常の選択と結果、Cargo準備・本体と他群の重なり|rustdoc内の例別compile/実行・lock待ち|
|[Web](web.md) X1–3、UX X1–3|通常の現行2+1入口の検出責務と時間、廃止済みUI操作と目視・実APIの区別|全importと全step、Wasmや生成単体、旧browser・手動費用。UI操作を復活させない|
|[E2E](e2e.md) X1–4|通常対象外の明示入口を区別|現版の全feature列挙、起動・復旧・外部資産・systemd/OOM実行なし|
|[Buildとrunner](build-runner.md) BUILD X1–3、TOOL X1–2|差分準備とwarm、通常toolsと命名検査|全内部build・生成・cold、型検査単体、任意・外部CI|
|同資料 RUNNER X1–3|通常選択→分割→終端、16枠競合、失敗報告と前回の容量取消|全異常終了での回収保証、内部並列の個別負荷|

## T-921 #243：停止応答の修理と固定16枠の比較

**R123・P7・U15（残22）**。効率判断の範囲。下の #241 と [#239 の145行](inventory/review-coverage-fc9a1488a.json)を引き継ぐ。基点 `bf7d70b9f`。下記以外の判断は維持。完了率や高速化率ではない。

- [CLI・Standalone](review-cli-243.md)：6・14・24・25・33 は U→R、9 は P→R、7 は P。実接続と同じ入力の再検査を区別。
- [保存・移行](review-store-243.md)：34・51・56・82・94 は U→R。移行前の投入と実際の移行の確定を分離。
- [Tools・FS](review-tools-243.md)：28・35・44・79 は U→R。実子とファイルの負例を残し入力や登録の重複を区別。
- [F33の停止経路](stop243.md)・[所有確認の分解と比較](cost243.md)：1 は共通起動・接続、2 は変更したRuntimeと終了証明、3 はControllerの受付と応答を再確認。いずれも P。公開経路の故障を一つ修理したが、D1の原因は特定できていない。速度案は撤回。
- 残 P：1・2・3・7・26・29・53。残 U：15・31・41・61・130–140（130–136 は選択0）。次は1の初期化を一律省略せず、2の復旧fixtureのGit準備や56の投入案を局所で先に測る。137以降の非単体Rust・Web等の実行成功を意味判断に数えない。

## T-921 #241：16枠固定・残52対象の追補

**R108・P8・U29（残37）**。[#239の145行](inventory/review-coverage-fc9a1488a.json)に以下の差分を適用する。基点 `1a0eb9c70`。`fc9a1488a` からの実行側の差は枠数とその検査（141）、短い読取を許す実子の満杯同期（29、部分のまま）で、[前回の再確認](build-runner.md#239serverの準備と並列数)を維持。今回の実行コード変更は1の内部だけ。Rは効率の判断範囲であり、実行成功・改善採用・保証充足ではない。

- [重いRuntime・Workerと関連試験](review-runtime-241.md)：2はP、3はU→P、4・5はU→R、12・13はP→R。実接続を残す理由と入力・待ちの削減候補を分けた。
- [小規模18対象](review-small-241.md)：66・69・78・87・109・112・113・120・124・125・127はU→R。130–136は通常選択0でUのまま。
- 1はP。旧55件の[対応表](../t921-history55-20261216.md)は保持し、[F01の読取とpending書込](f01-241.md)、[F33の新たなRemote拒否](stop241.md)は別に追補。起動・復旧とこの2経路の精査は他の接続試験全体の判断ではない。
- [Serverの初期化と16枠の比較](cost241.md)：新規DBと再起動を分離。空schemaの一括コピーはServer延べを短縮できず撤回。最終A3の通常全体613.802秒。
- 残P：1・2・3・7・9・26・29・53。残U：6・14・15・24・25・28・31・33・34・35・41・44・51・56・61・79・82・94・130–140。他の行の理由・採否は旧表を維持。次の高負荷候補は1の所有DB初期化と2の復旧用Git準備。

## T-921 #239：現行145対象の判定（fc9a1488a）

- [再利用の根拠・新規精査・候補](review-coverage-fc9a1488a.md)と[ID別の根拠表と残件](inventory/review-coverage-fc9a1488a.json)。旧Rの81を再利用し2件を再判定。追加2と旧Uのagen 8件を新規精査し、R93・P9・U43。意味レビューの残り52。全体の短縮や旧保証の回復率ではない。
- [旧F01・F33の検出範囲](review-coverage-fc9a1488a.md#f01f33の検出範囲)。receiptの読取と書込、Stop成功・古い観測の拒否と当時の409の原因を区別する。
- [RUST-X4・RUNNER-X2の実測と採否](build-runner.md#239serverの準備と並列数)。20件まとめは撤回。24論理CPUの標準全体で12→16枠は平均762.640→662.990秒。変更後の29・141の再確認も同節。

## T-921 #236–237：b8fb7529c との対応（2026-12-16）

- [RUST-X4の続き：consumer前後の照合](rust.md#rust-x4consumer前後の所有db照合2026-12-16)。重い2件の直列は短縮、準備済み全体は763.295→777.446秒。意味レビューの母数・完了数は増やさない。
- [初回の固定チェック](#固定チェック初回の到達と完了条件)は8領域×8段階＝64セル（当時10 checked）＋親に属する24の問い。ここでのR/Pは独立レビュー/反映であり、**suiteの意味レビュー**のR/P/U（全体判断/部分/未確認）とは別。後者は[BRまでの旧143 IDで83/9/51](develop-integration-bi.md#br以降の対応2026-12-16)。現版の完了率ではない。
- [採否・通常inventory照合](develop-integration-bi.md#通常実行との照合)：旧143＋2＝145論理対象、通常434実行単位すべて成功。RUST-X4の[所有DB照合](../t921-catalog-20261216.md)は局所短縮を確認して採用、準備済み全体は761.543→763.295秒で短縮未確認。[旧55件](../t921-history55-20261216.md)の現担当の成功とF01/33の未証明部分を分ける。

## 3308での効率見直しカバレッジ（2026-12-08追補）

[BGの通常論理suite別集計](review-coverage-3308.md)と[141行の機械可読根拠表](inventory/review-coverage-3308.json)を追加した。shardを重複計上せず、全体見直し完了・部分・証拠未確認を分ける。この追補はテストの書き方の効率見直しに対するsource固定の証拠集計であり、以下の歴史的64セルや旧rootの成功数を現在の完了率へ換算しない。

## BI取込候補の効率見直し追補（2026-12-08）

[develop取込候補と検証未到達](develop-integration-bi.md)に、新候補の静的143対象（R5/P10/U128）、BH判断の再利用/差戻し、限定検証と未反映を記録した。[143行](inventory/review-coverage-bi.json)は元のBI観測を保持し、BM/BO/BP追補を同じ表へ適用する。BOは採用済み081eを基点に20suiteを全体判断し、R31/P4/U108（21.68%、残112）となった。posts fixtureのC1実装・局所比較と未実行範囲は[BO追補](develop-integration-bi.md#bo追補posts-verifier専用fixtureの縮小2026-12-09)を参照する。[BP追補](develop-integration-bi.md#bp追補787bの通常準備未到達と意味レビュー2026-12-09)は787bの通常準備未完（標準本体未起動）と、元U32suiteの26R/6P判断を分けて残す。BP後はR57/P10/U76（39.86%、残86）、新最適化実装0。意味レビュー率を速度・最終全体成功・反映率にしない。

[BQ追補](develop-integration-bi.md#bq追補df5dの標準全体失敗と32対象の意味レビュー2026-12-09)ではdf5d（code787b）の通常rootが817.343秒で終端し、143対象/430実行単位中388pass・42fail、Rust76case失敗を確認した。準備544.760秒は別費用。32 IDの意味判断を追補し**R81/P11/U51（56.64%、残62）**、新実装採用0。未検証修理15pathは原patch/hashで保全・記録sourceから分離し、全体失敗0やServer内部phase説明の未達、局所launcher拒否を保持する。文書のreview/反映と製品pass・権限許可を混同しない。

## event12の4領域返却と候補root（2026-11-29追補）

**以下が今回の追加到達であり、下のb079表の「未確認」はこの範囲だけ更新する。** A–Dはb079既存raw/codeの有限診断、候補最終rootはacaf20aeb/tree1ab9f1daの別実行である。固定ID/チェック分母は変更せず、各報告の全表・全名は複写しない。target内の一次資料はローカル限定で、Git公開/別clone可読とは扱わない。

| 返却箱／既存ID | 取り込んだ到達・採否 | 残る具体項目／領域記録 |
|---|---|---|
| A Runtime/Worker：RUST-X1/X3/X4 | 14binary/82suite/2617登録、両run2607pass/9fail/1ignored。warm581.755suite-s。性能変更採用0、thread増加/skip/timeout延長は選ばない | 旧long-poll期待1件とretention8失敗を6署名群へ分離。正常lost-ACK/cleanup deadline、257MiB保持、Git/profile準備のphaseは未分離。[Rust領域](rust.md)へ接続。残3packageは後続A/Cで7binary/12suite/267名265pass1fail1ignoredへ補完、全保証は未完。cleanup5秒は既存paused時計の論理期限（実5秒仮説撤回）。[追補](rust.md)参照 |
| B その他Rust/doc：RUST-X1〜4、DOC-X1/X2 | 40package/110binary/3230登録、両run3221pass/1fail/8ignored、warm289.423suite-s。doc46所有/34実名のinclude・compile_fail/no_runまで対応。新最適化採用0 | 非Server DB群219.730suite-sのSubjektiv open_store/Ticket openを代表に準備/実操作を分離。agenの拒否診断render差は導入原因未分類。doc117秒表示/lock/本文の精密分離は残る。[Rust領域](rust.md)参照 |
| C Web/UX/tool：WEB-X1〜3、UX-X1〜3、TOOL-X1/X2、BUILD-X3 | Subject採否：通常4suiteの設定/cache群は現状維持、既存棄却案を再実験しない。最新unit940/UX26/tool27は実名集合一致、component923はfile別件数一致まで | component最新個別実名unknown。全Web・生成Wasm・明示E2Eの改善不要判定ではない。生成辺/明示接続の残りと再調査条件は[Web領域](web.md)へ |
| D runner/内部build：RUNNER-X1〜3、BUILD-X1〜3 | artifact/list→8415選択名→403Rust inventoryRef/terminal集合の欠落重複なし。Subject採否：guest3targetは各1processで過剰guest-shard説不支持。初回26.655秒モデルをwarm予測へ転用しない | 追加解析で旧383曖昧＋子出力重複を解消しW/C各8415名の親case終端status照合、unknown0。新fail0/除去10/保持53（1件mode変更で未分類）。子OS回収/全保証監査は別。 生成TSの直接writeを1辺に特定、出力隔離/canonical formatの所有判断は未決。[Build/runner領域](build-runner.md)参照 |

候補acaf20aebはMR/chatの2fixtureだけList→Details追随、製品変更なし。親のtargeted9case＋Details拒否負例1caseは局所10pass、通常rootは**wall1124.650s / build0.383s / execution1124.171s、408suite中363pass/45fail/timeout・取消0、exit1**。[候補rootの証跡と条件](rust-root-once.md)へ接続する。b079 warm1183.623→1124.650sはsingle前後で、失敗経路から本題への到達差・cache条件差を含む。一般成功経路の速度改善率、独立review/反映、T921全完了を認定しない。

## 現況の全体表（2026-11-29、b0794e9）

対象sourceは`b0794e955ea123e1700667376b77b2af8d9c28fe` / tree `310bec553d8e207bb76e9d2b6224594b39e881a6`。更新中にHEADは`acaf20aeb7a21116cc49761f52e7cff8822aac9a` / tree `1ab9f1da5bdc82921df710b7228ae65b68ff0715`へ進み、MR/chatのList→Details fixture2fileだけのcommitを観測した。この後続sourceの効果・保証検証・review/反映は未確認で、以下のb079実測/採否へ付け替えない。T-921 discussion event0/event10に従い、以下は既存8領域・既存Xの照合更新であって棚卸しのやり直しではない。`S/L/M/J`は観察/実列挙/測定/判断、`I/V/R/P`は採用改善の実装/効果・保証検証/review/反映を指す。領域全体と局所を分け、改善不要・未測定・最新source再確認必要を区別する。

| 領域・対象規模 | 観察・測定・判断済みと残り（S/L/M/J） | 問題・仮説ID／採用・棄却・未決（I/V/R/P） | 次の具体項目 |
|---|---|---|---|
| RUST：通常46 package、134実binary・8,415登録、403 suite/shard。R-G01〜08、明示R-G09はE2Eへ | Sの群分け＋全通常artifact/list・terminal取得。初回8,296pass/64fail/55ignored、warm8,297pass/63fail/55ignored。全名→保証・macro/cfg帰属、case/fixture/cleanup別MとJ全体は残る | RUST-X1は列挙到達、X2/X3は代表保証まで、X4はServer主costまで。stream gateとServiceの局所I/V/R/Pは下記2件。List旧契約9caseは追随候補、passing Server主costは未決。R-G01/02/04/07/08も全監査済みではない | X4：passing通常API2case＋connected1caseの準備/本体/cleanupを分離（計測中の値は未採用）。X2/X3：失敗群と主担当保証を照合。X1：旧登録との差の全名帰属 |
| DOC：通常46所有crate、1 top-level suite。warm13pass/0fail/21ignored | 初回はcompile/lock中181.006s timeoutで本文未到達。warmは138.542sで終了、46 `Doc-tests`出力と結果を確認。DOC-Lのinclude/compile_fail/全名対応、Mのcompile/実行/競合分離、Jは残る | DOC-X1/X2。timeout延長・opt-out・結果cacheは不採用。warm終了はsource改善ではなく準備差。I/V/R/Pに採用最適化なし、改善不要の確定ではない | warmの13成功/21ignoredを所有README/include/compile_failへ対応し、Cargo表示117sと残余を正確なphaseと誤認しない |
| WEB：通常unit104file/940pass、component70file/923pass（b079の両rootでも成功） | 通常名は既存1916登録索引の内訳へ接続。warm root unit7.764s/component7.494s、過去transform/body/schema診断あり。全helper/import帰属・明示入口・Wasm単独・生成元一致/phase/J全体は残る | WEB-X1〜3、BUILD-X3。fixture4file整合は計測経路修復で速度最適化ではない。maxWorkers4/8・threads・fsModuleCacheは棄却（効果不足/環境未対応/外部transform false green）。速度I/V/R/P採用0 | cache案を再提案せず、まず現manifest/生成schema変更辺とsaved Wasm/TSの検査担当を照合。必要接続はAPI/protocolと受信unitへ分ける |
| UX：通常5file/26pass、明示browser15file＋manual script（静的snapshot） | 通常名/結果は取得、warm root4.355s。明示browser/manualの実登録・build/fixture/teardownは未測定。UX全体L/M/J未完 | UX-X1〜3。速度I/V/R/P採用なし。通常unit成功はbrowser/目視成功ではない。UI操作シナリオE2Eは採用しない方針で、改善不要の実測判定とは別 | 既存15入口/review scriptの保証をAPI/protocol・表示目視・syntheticへ分類し、未実行の範囲を返す。新browser基盤を作らない |
| TOOL：通常2file/27pass、明示命名CLI/WIP/systemd/CI | 通常実名・wallは再確認済み、warm root7.906s。typecheck/起動/負例待機/回収の内訳、明示入口/CI接続のJは残る | TOOL-X1/X2。速度I/V/R/P採用なし。4s/2s timeout/KILL負例を削減候補と決めない。命名helper成功≠全repo CLI/CI成功 | 既存27名を再利用し、支配性が必要な時だけphaseを分離。CI定義/明示systemd前提の所在を読取で返す |
| E2E：1明示package、9 integration targets＋lib/example、71 lexical地点（初回snapshot） | Sは入口/保証境界まで。b079通常rootはpackage除外、実binary/list/時間は未測定。L/M/J未完 | E2E-X1〜4。速度I/V/R/P採用なし。実Server接続を持つ通常RustをE2Eへ数え替えない。browser固有保証の扱いは未決 | configuration_cliのBackend-only1場面→featureless製品provider/署名・DB/restart/cleanupの範囲・前提を返す。restore fixture取得やSubject割当を開始しない |
| BUILD：通常外側134binary、compiler-artifact890（warm889fresh）。B-G01〜08、workspace外manifest5等は横断費用 | 初回外側447.378s、warm0.971s。内部trybuild/guest/schema/docも一部実行到達。compile/link/cache/全内部build反復のphase分離、全生成checkの到達は残る | BUILD-X1〜3。Service固定compile準備を局所採用（RUSTと同一成果、二重計上なし）。初回外側fresh build高速化は主目的外、未測定≠不要。T-920移行整理の速度効果を混ぜない | X2：trybuild診断失敗と内部build/lockを分離。X3：R-G01生成feature→現出力→checkの1系統を照合。全generatorを再起動しない |
| RUNNER：通常408 suite＝Rust403＋doc1＋JS/tool4、jobs8 | mainのbuild→134list→shards→terminal/summaryに到達。旧有限root取消/queue/保存と現root終了を別証拠で保持。全名/欠落重複照合は下記証跡、全fault/異常transportや並列数別M/Jは残る | RUNNER-X1〜3。初回duration固定モデルの順序変更余地は最大約26.7s、主因でなく今回は採用しない。これは全jobs最適値や改善不要の確定ではない。速度I/V/R/P採用なし | warm8179suite-sのServer本体を先に分解。順序モデルの26.7sをwarm改善予測に転用せず、取消/SIGKILL/保存不能の未実証境界を保持 |

**現時点の判定は、分析の初回成果・計測経路復旧・局所2改善・全体改善未確定の4つに分かれる。** 固定64セル/24問いは索引の形を保持するが、下の10checked/54未完・24未知は各旧source時点のsnapshotであり、現在値として流用しない。現在の領域全体にはいずれも残りがあり、局所I/V/R/Pや不採用Jを全域完了チェックへ繰り上げない。新ID・新台帳・新たな分母は作らず、上表の具体到達と残りを返す。改善不要と断定できた**領域全体はない**。

### 採用した2局所改善と再確認の境界

| 既存ID／反映source・MR | 実装・効果/保証検証・review/反映 | b079での意味・残り |
|---|---|---|
| R-G06 / RUST-X3/X4：stream gate `10a40928ebfd388cb16950d01d96b28ed007a230`、MR `01a2249b-3c9a-7b22-af37-70f944c6db44` | [ready＋Running実観測後のgate解放](rust.md#t921次有限区間-r-g06の実測とstreaming待機の置換)。同条件3対でcase中央値約0.222→0.021s、約0.20s短縮。配信停止対照は期待fail、取消500ms陰性保証維持。独立approve＋published | b079の祖先、gateは残る。ただしWorkdir command start/transport/scope/cleanupは後続変更、旧8binary210名に対し現222名。旧局所比較を最新source再比較/critical-path効果とはしない |
| R-G07 / RUST-X4・BUILD-X2：Service fixture `2402cce1ea0165ff550d8a2cf3441023a077b12f`、MR `01a224bb-69a6-7613-9ef6-bf4b98a75c5a` | [固定Engine/CompiledService pairだけprocess内共有](rust-service-fixture.md)。通常並列9caseの中央値約0.095s、user CPU約7.95s削減。逐次約77%は診断値。fresh Host/取消回復と誤共有負例、独立approve＋published | b079の祖先、service file不変・現rootでも9pass。crate build込み17.570→17.812sで正味短縮未確認。後続依存実装の変更とroot競合があるため旧比較を現root効果へ外挿しない |

MRのpublishedは当時の承認sourceの反映証拠。現在のTicket digestは更新されており、その旧承認を新しい候補/要求のapprovalとして扱わない。

### 現通常warm基点・失敗群と次の分担

[通常rootの追照合](rust-root-once.md#b079統合後の通常rootとwarm基点2026-11-29)にraw・source差分・失敗群・診断の対応を保持する。初回はwall1671.270/build447.378/execution1223.794s、353pass/54fail/1docTimeout。未変更sourceのwarmはwall1183.623/build0.971/execution1182.555s、355pass/53fail/0timeout。**準備差であって速度改善成果ではない**。target/Cargo/sccacheを保持、jobs8である。warmでもServer143shardは8179.342suite-s、うちpassing5232.713suite-sで主cost未分解。List旧契約9caseの750suite-sは失敗後の設定待機量であり、成功経路の削減実測値ではない。

主担当がpassing2case＋connected1caseを一時instrument中だが、未commit printの途中値・採否は本索引へ採用しない。独立に切り出せる未知は以下の**範囲/問いだけ**であり、分担の採用・Subject割当変更は行わない。

- **RUST-X2/X3（失敗fixture）**：MR/chatの2helperだけ、現List→exact targetのDetails→live binding選択→claim→submitへ対応するか。9失敗caseの本題未到達/親への失敗伝播と必要な拒否負例を返す。passing startup測定や製品認可修理と分離する。
- **BUILD-X3 / R-G01（生成）**：現artifact featureからprotocol/typescriptとprofile schema→saved Wasm/TS検査担当を1系統照合。現manifest変更で再確認が必要な辺と未配線/未取得を返す。新build/全生成/書換えはこの更新では行わない。
- **RUST-X2/X3 / R-G04（保存）**：Session/retentionの既存失敗signatureをproduction reader→reopen/rollback/current ownerの主担当へ読取対応し、共通文言だけの統合を避ける。最小比較が必要なcaseを返すだけで全面修理しない。
- **UX-X1〜3・E2E-X1〜4 / R-G08/09（明示境界）**：CLIのBackend-only場面とbrowser固有/目視保証の境界・前提を既存入口から返す。通常runnerの全体時間へ未測定の明示suiteを加えない。

この照合更新自体は文書と既存rawの読取だけであり、新test/build・コード編集・commit/pushを含まない。

---

以下はsourceごとの歴史的snapshot。未実行・チェック数・次の提案はその時点のもので、現在の到達は上表を優先する。

## 基点と読み方

- remote `main` repositoryの`refs/heads/hare/develop`を観測し、`2b911594178df147b228dc158b8e297cdc445605` / tree `52bbaf1d6cb22c692baad71dac3c19f95a8ad04d`へ固定した。作成時ref/treeと一致。専用Workdir `001a224201521000002`、branch `work/t922-test-landscape`。T-920の`develop`とは別で、そちらの移行方針・dirty/cacheは採用していない。
- [証拠と再現条件](evidence.md)、[静的抽出方法](extract-inventory.mjs)、[集計](inventory/summary.json)を併読する。抽出物はこの基点の歴史的snapshotで、将来の正本は各Cargo/deno設定・ソース・実binaryの列挙である。件数を製品assertionや速度gateにしない。
- `S`は静的入口・所属の限定観察、`L`は実選択後の全名列挙、`M`は測定、`J`は改善要否の根拠付き判断。`I/V/R/P`は**将来の最適化**の実装/効果と故障保証検証/独立review/公開反映で、この文書MRのreview/公開とは別。未実行は`[ ]`のまま。
- case名一覧は[lexical Rust宣言](inventory/rust-declarations.tsv)、[JS登録地点](inventory/js-registration-sites.tsv)からソースへ辿る。これらはmacro展開・cfg・module到達・動的loop/stepsを解決しない。**8,742宣言や1,902登録地点を選択済み・成功case数とは呼ばない。** 全binary列挙の未完は下の`L`に残す。

## 全域の地図と規模

| ID・領域 | 静的に確認した規模/入口 | 実列挙・新規実行 | 分析・所属一覧 |
|---|---|---|---|
| RUST | 46通常package。全47 packageで180 Cargo targets、うち通常169（test flag 134、integration target 84）。通常対象の実binary数は未取得 | build/列挙/通常Rust実行は未実施 | [Rust領域](rust.md)、[targets](inventory/rust-targets.tsv)、[全Rustファイル](inventory/rust-files.tsv) |
| DOC | 通常46 library系targetがdoctest flag true。全workspaceのfence候補44（README/言語混在、実caseではない） | rustdoc未起動、実数・ignored不明 | [Rust/doctest](rust.md)、[fence候補](inventory/doc-fences.tsv) |
| WEB | 通常unitの明示104ファイル、Vitest globに70ファイル | 実登録/steps/実行時間未取得 | [Web等](web.md)、[JSファイル](inventory/js-files.tsv) |
| UX | 通常unit directory内5ファイル。明示synthetic browserのtask選択15ファイル | 今回未実行、実case不明 | [Web等](web.md)、[全task](inventory/entrypoints.tsv) |
| TOOL | 通常runner＋命名toolの2 testファイル、ほか明示検査script | **22＋5=27成功/失敗0**、実登録名は[結果](inventory/tools-observed.tsv)。8.483秒（Deno表示7秒） | [runner/生成](build-runner.md)、[証拠](evidence.md) |
| E2E | 1明示package、9 integration targets＋lib＋example、全71 lexical test属性（tests38/src32/example1） | build/実binary列挙/製品起動は未実施 | [E2E領域](e2e.md) |
| BUILD | root workspace外Cargo manifest 5、build.rs 2、Cargo examples33。これらを追加suite数に足さない | metadataのみ0.031秒、compile時間未測定 | [runner/生成](build-runner.md)、[内部manifest](inventory/auxiliary-manifests.tsv)、[依存候補地点](inventory/build-sites.tsv) |
| RUNNER | 通常`deno task test`の選択・分割・並列・隔離・回収・結果の保存 | production helperを通すtoolテスト実行済。ただしroot main全工程・全Rustでの照合ではない | [runner/生成](build-runner.md) |

全Cargo targetの内訳はlib43、proc-macro3、cdylib/rlib1、bin5、integration-test93、example33、custom-build2。これは**180 build単位の定義**であって180 test executableではない。93 integration targetsは通常84＋明示E2E9。通常runnerはmetadata件数で固定せず、Cargo artifactから実binaryを選ぶ。

## 固定チェック（初回の到達と完了条件）

下表の各セルは独立した固定ID。`S`完了条件は「入口と静的所属一覧、誤差・未把握、次の問いを記録する」であって「全意味論を監査した」ではない。その他の完了条件は以下の通り。

- `L`: 同source/featuresで実binaryまたはrunner登録名を列挙し、所属・ignored・動的展開・欠落/重複を照合する。TOOLだけは今回の2ファイル27名の実結果に限定。
- `M`: 外側build/内部build/準備/実行/待機/回収と全体wallを、cache/負荷/並列数付きで測る。TOOLだけは今回の2ファイルのcommand wallを限定測定済み、内部phase内訳はTOOL-X1へ残す。
- `J`: Mと保証境界から改善/不要/不明を理由付きで判断する。現時点の「先に測る」は優先順の提案であって改善不要の判定ではない。
- `I`: 選んだ改善だけ実装。`V`: 同条件比較と必要な認可・故障負例/取消/保持を検証。`R`: その改善の独立review。`P`: その承認sourceの通常公開/target反映証拠。効果のない案はJへ戻し、不採用を改善済みにしない。

| 領域 | 静的観察 | 実列挙 | 測定 | 改善判断 | 将来実装 | 効果/保証検証 | 将来review | 将来反映 |
|---|---|---|---|---|---|---|---|---|
| Rust | [x] RUST-S | [ ] RUST-L | [ ] RUST-M | [ ] RUST-J | [ ] RUST-I | [ ] RUST-V | [ ] RUST-R | [ ] RUST-P |
| doctest | [x] DOC-S | [ ] DOC-L | [ ] DOC-M | [ ] DOC-J | [ ] DOC-I | [ ] DOC-V | [ ] DOC-R | [ ] DOC-P |
| Web | [x] WEB-S | [ ] WEB-L | [ ] WEB-M | [ ] WEB-J | [ ] WEB-I | [ ] WEB-V | [ ] WEB-R | [ ] WEB-P |
| UX | [x] UX-S | [ ] UX-L | [ ] UX-M | [ ] UX-J | [ ] UX-I | [ ] UX-V | [ ] UX-R | [ ] UX-P |
| tool | [x] TOOL-S | [x] TOOL-L | [x] TOOL-M | [ ] TOOL-J | [ ] TOOL-I | [ ] TOOL-V | [ ] TOOL-R | [ ] TOOL-P |
| E2E | [x] E2E-S | [ ] E2E-L | [ ] E2E-M | [ ] E2E-J | [ ] E2E-I | [ ] E2E-V | [ ] E2E-R | [ ] E2E-P |
| build/生成 | [x] BUILD-S | [ ] BUILD-L | [ ] BUILD-M | [ ] BUILD-J | [ ] BUILD-I | [ ] BUILD-V | [ ] BUILD-R | [ ] BUILD-P |
| runner | [x] RUNNER-S | [ ] RUNNER-L | [ ] RUNNER-M | [ ] RUNNER-J | [ ] RUNNER-I | [ ] RUNNER-V | [ ] RUNNER-R | [ ] RUNNER-P |

64項目中、限定観察/実列挙/測定の10項目だけchecked。実装・改善率の10/64でも、全テスト把握率でもない。領域別ファイルで24個の未把握の箱を`*-Xn`へ分解した。したがって初回8領域→64段階項目＋24具体問い（88項目）、削除・統合0。X項目は全て未完で、親L/M/Jとの階層関係を持つ（別のテストケースとして加算しない）。新たな発見時にはIDを再利用せず理由と差分を追記する。

## 抜け・重複の点検と分担候補

- **所属軸と検証レベル軸を分けた。** 通常Rustのlib/integrationにもDB・HTTP・実子プロセス・Wasmがあり、全部をE2Eへ移して計上しない。E2Eのlib helperテストと製品利用場面も区別する。
- Webのunit104ファイルとcomponent70ファイルは選択設定が異なる。browserのsynthetic shell、実Backend auth browser、目視review scriptは同じ「browser成功」へ合算しない。通常runnerは前二つのうちunit/componentだけを含む。旧UIシナリオの存在の観察は新たな採用判断ではない。
- BUILDは横断コスト、RUNNERは制御契約でありRUST/WEB/E2Eのcaseを再計上しない。例えばWeb unit内のprofile schema生成はWEBのcommand wall内に含まれるが、BUILDでphaseを分離する。共有fixtureの初期化はprocessごと、独立DB/認可はcaseごとであり、OnceLockを全suite共通cacheとみなさない。
- [macro定義79地点](inventory/rust-macros.tsv)、cfg/test-support、ignored、手動entry、workspace外guest、wasm parity adapterを残した。数え漏れがゼロと証明したのではなく、静的抽出で解決できない範囲をL/Xへ分けた。

最初の分担は（1）RUST-L＋RUST-X1～3/DOC-L、（2）RUST-X4＋BUILD-X1～3、（3）WEB/UX-X1～6、（4）E2E-X1～4、（5）RUNNER-X1～3＋TOOL-X1～2。各返却物は領域ファイルの表に指定する。独立Workdirで調査できるが、同Runtime上の重いcompile/DB/ChromiumはCPU・メモリ・I/O競合条件を合わせて順番を調整する（新schedulerは作らない）。

次に有効なのは**一度完了できる有限枠で通常Rust artifact＋全名を得ること**、その後に重い共有fixtureの代表phaseを計ること。全Rust buildを短いtimeoutで繰り返して「ほぼlinkだけ」と推測しない。Web/UX静的照合はそのbuildと別scopeで並行可能だが、時間比較はT-920等の負荷を分離する。T-898の600秒超経路は配置済みと仮定せず、短い観察のgateにも使わない。

T-871等の旧成功や特殊leaf LLD/opt0診断は[既存report](../test-cost-2026-11.md)に保持する。今回そのprivate Workdir/logは読んでいない。採用済みcommitの祖先確認と現ソースの構造観察だけを再利用し、現targetの成功・改善率へ付け替えない。T-922の初回記録をT-921全最適化完了とはしない。

## T921の追観測（2026-11-28、source 252410ea）

上記はT922の初回snapshotである。次の有限区間で製品/testを変更せず、通常JS3taskを既存隔離/回収helperで測った。全体表の初回未実行記述を遡って書き換えず、追観測の到達を分離する。

| 対応固定ID | 追観測の実結果 | 全項目として残る範囲 |
|---|---|---|
| WEB-X1/X2 | Web unitはschema生成後TS2322で本文未到達。componentは70files/923登録、921pass/2fail＋2errors、実名を保存。初回20.787s、通常reporter warm6.931/7.144s | unit実名/steps、初回compile内訳、全helper帰属・根拠付き改善判断は未完 |
| UX-X1 | 通常unit5files/26pass、4.960s（warm4.140s） | 明示browser15/manual未実行・実登録未取得 |
| RUST-X1/BUILD-X1 | 既存exportによるbuild→list限定driverと条件/保存方法を具体化（未実行） | 全Rust compile/artifact/list/cache測定なし。配置済み長時間経路は未確認 |
| BUILD-X2/X3/RUNNER-X3/TOOL-X1/X2 | 既知8build群と生成/OnceLock/shard/報告の[共有図](shared-cost-map.md)を読取具体化 | 内部build/実root全工程・外側timeoutの新規実測なし。tool27は既存証拠再利用 |

[JS追観測の条件・失敗・再現と固定ID](js-observation.md)、[9 invocation](inventory/js-runs.json)、[949観測登録](inventory/js-observed.tsv)、[資産hash](inventory/js-assets.sha256)、[Rust preflight](rust-preflight.md)へ辿る。949はcomponent923＋UX26の登録数で、実行反復を加算しない。component同名4入力は出現番号で保持し、unit未到達を0件成功にしない。

64段階チェックは限定checked10/未完54のまま、24Xも全体完了には至らず未完。新固定ID追加0・分母増分0。WEB/UXの限定実列挙を、その全入口L/M完了や改善I/V/R/Pへ付け替えない。R-G01/02/04/07/08の全保証/cost監査は未完であり、24Xで全域の深掘りが終わったとも主張しない。

## 次の有限区間（基点bbe8989e、試験code660414d04）

[fixture履歴・新実測・棄却理由](js-observation.md#次の有限区間-fixture追随と棄却実験2026-11-28)、[R-G01〜09の保証/fixture/内部build/次実験](rust.md)、[32run](inventory/js-next-runs.json)、[1916実名](inventory/js-next-observed.tsv)、[cache実反証](inventory/fs-cache-negative.json)へ進む。古いfixture4fileだけを現契約に整合し、通常unit940/component923/UX26/tool27が新規pass。baselineの未到達/失敗は上書きしない。maxWorkers/threads/cache案は効果不足・環境未対応・誤成功反証により全て不採用、速度最適化の採用と効果は0である。

| 既存ID | 今回減った未知 | 残る範囲・判定 |
|---|---|---|
| WEB-X1/X2 | 通常104unit/940名・70component/923名、失敗の導入履歴、warm/準備診断、局所棄却比較 | helper/import全帰属・明示入口・初回内訳/Wasm単独/root同時条件は未完。計測経路修復≠最適化 |
| RUST-X2/X3/X4・RUST-J | R-G01〜09の主担当保証/代替/共有単位/内部build・規模と代表assertを読取で対応 | 全実名未列挙、全名への保証対応と現在phase費用/J全体は未完。R-G01/02/04/07/08をその他へ統合せず個別保持 |
| 他のL/M/J/I/V/R/P・24X | 通常JS/toolの1916登録はこの4suiteだけの実到達 | Rust/doc/root/E2E/browser/manual未実行。固定64項目10checked/54未完、24X未完、追加ID/分母増分0。今回fixture修復MRのreview/反映は将来最適化R/Pの達成ではない |

## 次のRust小対象（基点ed8aab32、code2c814f350）

[R-G06 workdirの実測・待機置換と保証](rust.md#t921次有限区間-r-g06の実測とstreaming待機の置換)、[全実行記録と除外](inventory/rust-workdir-runs.json)、[210登録/8 binary](inventory/rust-workdir-observed.tsv)を追加した。package204pass/6既存ignored、doc0、選択crate check/全Rust fmt成功。streaming1caseはconsumerがprefixとRunningを観測した後でproducerを解放し、同条件3対で約0.222→0.021秒。ただしlib全体/root全体wallの安定改善は未証明で、取消500msの陰性保証は維持する。全標準suite/workspace root checkは未実行。局所1caseをRUST-L/M/J/I/V/R/P全体の完了へ繰り上げず、固定64項目10checked/54未完＋24X未完/分母増分0を維持する。
