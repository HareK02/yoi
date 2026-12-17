# Job応答と停止証明の観測順、DB二重保存の通常対照

T-921 #275/#277。基点 `53be69dd3` は #273–274 の公開済みsource。前半は #275の対照・修理、後半は #277の再レビュー用検証。公開の判定にはMRの保存記録と実remoteを用いる。

## 失敗の切り分けと修理

- **第118分割のJob**：`target/p273/verified.id` の `122-…shard-118-of-307.stdout` では、所有側のRunningを一度照会でき、HTTP結果は `Finalizing` で返った後、再照会の `worker_state.is_some_and(Running)` で失敗した。旧ログには再照会の値はない。`worker_detail` は別の状態照会が同じWorker操作ロックを持つ間、応答のためのコピーで観測を未確認にする。`67c4520ff` が確認したのは、実cleanup側の照会を保持して、同じWorkerで投影の状態欠落と所有側の `Running` が併存することまで。第2の共通照会フックはStop事前照会でも消費でき、その時点のStop未記録・永続行 `Executing` だけでは待機継続の証拠にならない。テスト側が投影欠落を読んでも実cleanupが欠落で待つことは証明できず、元のSubmit fixtureが既に終了マーカーを保存し得た。旧表明を説明し得る順序だが、当時の欠落値を取得したものではない。実cleanup自身の観測と待機の証明は下記 #277 の修正版・負例を参照（旧MR `01a285a9-4578-70c3-8922-de91c56b5ee9` seq5・seq8）。
- **第256分割のStop**：`target/p273/final.id` の `260-…shard-256-of-307.stdout` では保留評価を挟んでGET前後の系列は同じで、`ordinary-stop` 後は評価drop済み・終了証明なし、内側409 `execution_rejected`、Subject側 `unknown`。評価の取消はController終了・Feature回収・joinを証明しない。旧ログだけではShutdown受付・報告・join・証明採取のどこだったかを特定できない。
- **Stopの最小対照**：実Controllerの報告・join後、無効化境界でだけ同じShutdown受付記録の読み手を保持すると、旧実装は実行登録を外してから証明を取ろうとして `WorkerExecutionRejected` / 証明なしになる（`target/p275/stop-negative`、終了101、期待した表明の失敗）。`36acc17ec` は無効化前に同一Worker／停止操作／実行の証明を採取し、採取できなければ実行所有者を残す。無効化・登録確定で別エラーが起きても既に採取した証明は添付する。報告、Feature失敗の扱い、全task join、期限、HTTP変換を緩めていない。修理後の同検査・報告/未join対照など5件成功（`target/p275/stop-fixed`）。過去の自然発生409とこの再現機構が同一とは未証明。低競合の基点で当時の2検査だけ再実行した `target/p275/isolated-base` は両方成功で、原因判定には使わない。

## 通常16並列：B→A、A→B

B は `36acc17ecc33cb1cf7a0a1ef800191330e8452f6` / tree `d7fff309c76325a1606f2d77ae97e9367f90360e`。A は B に `15afc1e169fe21107be229c62947e549bf365bba` を積んだ実験専用。差は `WorkspaceDatabasePreparation::open_store` の新規fixture設定接続1式だけ。A は独立した管理器で設定接続を開き、別の管理器の権限接続も初回のHostロック確立を要する。B は管理器を共用する。両側の修理・実DB接続・認可・トランザクションと再起動経路は同じ。Aを採用候補にしない。

Linux、rustc 1.99.1、Deno 2.9.8、標準feature、通常の隔離を使用。`env -u LD_LIBRARY_PATH deno task test --jobs 16`。各測定のbuildはRust試験実行ファイル140/140 fresh。下表は通常runner内のwall/本体と分離した準備。外側のRust/doc準備はキャッシュ切替費用で、通常実行差へ加えない。外部rustcは別cgroupを約2秒毎に標本化した結果で、CPU使用時間ではない。

|順|wall / 本体（秒）|内側 build / doc準備（秒）|外側 Rust / doc準備（秒）|外部rustcあり|成功|
|---|---:|---:|---:|---:|---:|
|B1|571.950 / 569.641|0.841 / 0.709|320.708 / 144.112|1/284|588/588|
|A1|585.320 / 582.990|0.849 / 0.719|296.345 / 123.824|1/291|588/588|
|A2|583.145 / 580.834|0.859 / 0.705|A1の準備を再利用|1/290|588/588|
|B2|586.514 / 584.193|0.850 / 0.708|290.253 / 123.847|0/291|588/588|

B−Aは先行ペアで −13.369秒、逆順で +3.369秒。低競合でも方向が一致しない。#272の局所短縮は既存証拠として区別し、全体短縮・順序や競合への帰属を確定しない。競合のあった #273 の値との単純な差分も改善量にしない。

ログは `target/p275/{B1,A1,A2,B2}.id` をキーとする `target/normal-tests/<id>/`、条件と外部標本は同じキーの `.meta`／`.load`、棚卸しは `target/p275/inventory.out`。全4走で選択名・コマンド・既存ignored集合一致。Rust 583分割・8,870成功＋既存58 ignored（基点比はStop回帰1件追加）、旧担当78/78、doc 13成功＋既存21 ignored、Web/UX/tools成功。欠落、重複、失敗、timeout、取消なし。B2後のroot check（警告あり）、format、状態名・差分検査成功。明示E2E、他OS、CIは未実施。

## #277：待機の実観測とStopの復旧・部分失敗

- **Jobの待機**：初回の再レビュー候補 `a52037f22` は通常587/588で第118の強化試験が失敗し、単独でも再現した（`target/p275/{final277.id,verify277-old-job-shard,job277-trace}`）。診断では、照会が `Running`／投影欠落でも同じrunの終了マーカーは保存済みだった。決定的fixtureの通常のSubmit receiptが先に終了を通知し、後から発行したRunningではRuntimeの保持するマーカーを消せないため。試験だけで当該Submitを未終了のまま開始し、実cleanupが投影欠落を見て待機分岐を2回通ること、所有者はRunning・処理行はExecuting、Stop入口には実際にfinishを発行した後に同じrun IDが届くことを確認した。製品の待機条件・期限は不変。投影欠落で待機を抜ける対照は2回目の観測で失敗した（`job277-final-negative`、101）。旧 #275当時の再照会値をこの結果で確定しない。
- **Stopの証明欠落と復旧**：実Controllerのjoin後・証明取得前にShutdown受付の読取を保持し、内外両方の読取が証明なし、`ExecutionRejected`、未無効化、同一実行の登録が残ることを確認。解除後は新しいStop操作で元の実行・Shutdown commandのController証明を取得し回収する。登録を先に消す対照では登録保持で失敗した。
- **Stopの部分失敗**：証明採取後に無効化を失敗させ、同時に証明再読も妨げる。`StopTerminatedCleanupFailed` でも同一操作の証明とStoppedを保持し、次回はShutdown再発行ではなく後処理だけを再試行する。証明を添付しない対照は `ExecutionRejected` になって失敗した。Stopの2対照は `stop277-negative`（101）、影響6件は `stop277-selected`（成功）；未join拒否、別操作への証明流用拒否、同じ操作のreceipt replayとも区別した。

## #277：固定版の通常検証（追加の性能比較ではない）

`75c5d894af2d722aa7fdaf8c3bb52f1615bb23ff` / tree `91f6fce7713a39387bc39308ab4460d0818b7c9f`。上と同じLinux/toolchain/標準feature、準備済み、通常16並列で **588/588、失敗・取消・timeout・未到達なし**。内側wall 583.548秒（本体581.212、build 0.854、列挙0.708、doc準備0.704）、外側監視込み584.851秒。外側Rust/doc準備は別測294.281/127.908秒。通常実行中に外部rustcを検出した標本は0/290。Rust 140 binary/583分割、8,872成功・既存58 ignored、旧失敗の現担当78/78、doc 13成功・既存21 ignored、Web unit/component/UX/検証tool 990/975/29/35成功。B2比のRust追加はStopの2名のみで欠落・重複なし。root `cargo check`（警告あり）、format、状態名・差分検査成功。任意の明示Server/Runtime E2E、他OS、CIは未実行。

一次証拠は `target/p275/verify277.id` → `target/normal-tests/` の `summary.json`、`inventory.json`、個別ログ。同名 `.meta/.load`、`verify277-{build,doc,inventory}.*`、`root-check277.*`。対照の実験差分と個別ログは `target/p275/` の `job277-final-early-break.patch`、`stop277-regressions.patch` と各対照ディレクトリ。診断marker・負例差分は採用版に含めない。

## 受入範囲

1–2. 既採用の局所改善と通常計測は維持。今回のDB対照の全体差は未確定とし、局所短縮を全体へ換算しない。#18の第122は[分解済みの記録](followup-273.md)を参照。最後の確定後の試験側検出は2–4msで、poll短縮の根拠はない。Ticket全体で短縮を主張する主要時間要因には、実測と要否・故障検出の対応が引き続き必要。第122の子起動・cleanup確定からHost再観測への追加分解と最適化は任意。DB再比較を反復しない。

3・6. 固定版の通常範囲・内訳・失敗0は上記。旧失敗の意図・対処・現担当とは[行別台帳](../t921-history55-20261216.md)で対応し、[旧ログで区別できない原因](audit-253.md)や #273の自然発生409の同因を、現行の成功で埋めない。旧原因の未確定部分はTicket全体の行別説明の証拠不足であり、新しい現行失敗を意味しない。

4. Jobは実HTTP handler・DB・cleanup lane・Runtime照会の順序、Stopは実Controllerのjoin・証明・後処理の境界を担当。runner・本番認可・隔離・DB移行範囲に変更なし。5. 独立正式再レビュー・target反映は同MRの後続証拠で判断し、上記の実行を承認・公開の代用にしない。
