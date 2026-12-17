# Job応答と停止証明の観測順、DB二重保存の通常対照

T-921 #275。基点 `53be69dd3` は #273–274 の公開済みsource。以下は #275 の未公開候補であり、#273–274の公開証拠とは別である。

## 失敗の切り分けと修理

- **第118分割のJob**：`target/p273/verified.id` の `122-…shard-118-of-307.stdout` では、所有側のRunningを一度照会でき、HTTP結果は `Finalizing` で返った後、再照会の `worker_state.is_some_and(Running)` で失敗した。旧ログには再照会の値はない。`worker_detail` は別の状態照会が同じWorker操作ロックを持つ間、応答のためのコピーで観測を未確認にする。`67c4520ff` は実cleanup側の照会を境界で保持し、同じWorkerで投影の状態欠落と所有側のRunningを再現する。cleanup側が終了マーカーなしで次の照会まで進んでもStop未発行・永続状態は `Executing` のまま。正しい tracked run ID の終了マーカーを発行した後だけcleanup完了・Worker消失を確認する。製品のJob状態、照会の意味、待機期限は変更していない。これは旧表明の失敗を再現する具体的な順序だが、当時の欠落値を取得したものではない。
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

ログは `target/p275/{B1,A1,A2,B2}.id` をキーとする `target/normal-tests/<id>/`、条件と外部標本は同じキーの `.meta`／`.load`、棚卸しは `target/p275/inventory.out`。全4走で選択名・コマンド・既存ignored集合一致。Rust 583分割・8,870成功＋既存58 ignored（基点比はStop回帰1件追加）、旧担当78/78、doc 13成功＋既存21 ignored、Web/UX/tools成功。欠落、重複、失敗、timeout、取消なし。B2後のroot check（警告あり）、format、状態名・差分検査成功。明示E2E、他OS、CI、候補の正式レビュー・公開は未実施。
