# Producer削除が大量履歴の同期再走査と入力引継ぎで未完了

直近のProducer削除は、保存上の終端失敗ではなく、履歴保全・入力引継ぎの同期処理が長時間続く未完了操作だった。98個のSegmentが直列の祖先系譜を持ち、公開素材のunionを作るたびに各Segmentから祖先を再読取りする。さらに、削除のHTTP応答を返す経路で全固定範囲の記録入力を収集し、小片ごとに同じunionを作り直す。保存操作、freeze、アーカイブ、OSの開いているSegmentを照合し、この重い経路まで到達していることを確認した。ただし、ブラウザの失敗表示に対応するHTTP応答・通信エラーは取得できず、timeoutの発生箇所や秒数は確定していない。

## 対象と保存された進行

調査checkoutは `51d998a99a89c7adaf6958fa2562a7e3919e659f`。以下の時刻は2026-12-15 UTC。Server paneは `%0`、Runtimeは `%1`、Webは `%2`。Server PID 656977の実行ファイルは当該checkoutの `target/debug/yoi-server` を指すが、稼働binaryとsource commitの完全な同一性は証明していない。

- Workspace: `0197a949-4b6b-7f2a-9d9a-1f87e3a4c5b6`
- Runtime / Worker: `embedded-worker-runtime` / `01a20c90-6de1-72b0-bbcc-3c4be26bdf9f`、表示名Producer
- Session: `01a20c90-6f60-7753-873b-4b6b5aa22e92`
- 削除operation: `wro_1d306a7e5005bf3051a66bdf9dc0031e`
- アーカイブ: `wra_1d306a7e5005bf3051a66bdf9dc0031e`

`yoi.local/` は `/home/hare/.local/share/yoi` を指す。Server DBをread-onlyで限定照会し、個別の `worker_removal_operations` を正本として確認した。保存理由はBrowser cleanupによる手動削除で、sessionはarchive、metadataはtombstoneの方針だった。

| 時刻 | 確認した事実 |
| --- | --- |
| 15:46:43.994788 | 同Workerのpublicationが `observation owner is no longer current`、one-shot recoveryも同理由で失敗 |
| 15:46:49.417322851 | 削除operation作成 |
| 15:52:33.881 | Runtimeの同Worker用removal freeze保存。固定範囲は28,278素材、末尾byte offsetは0 |
| 15:52:34.098026859 | Server側にも固定membersを保持。保存phaseは `recording`、causeなし |
| 15:52:48.010 | 同operation・fingerprintに一致するarchive manifest保存 |
| 15:58:40.082774689 | Server側phaseが `released` へ進行。入力引継ぎはpending、original pins未解放 |
| 16:01:30の照会 | operationは `executing`、failure categoryなし |
| 16:05:40.729の最終照会 | `executing` / `released` / input handoff pendingのまま。tombstone・worker_removed監査・Runtime削除receiptなし |

操作作成からfreeze保存まで約344.5秒かかっている。これは保存境界間の経過時間であり、単独関数の実測時間や比較benchmarkではない。

調査時はWorker本体の保存statusがstoppedで、Server registry行は残り、対象のtombstoneと削除監査イベントはなかった。Runtimeの `retention/operations/<operation>.json` もなく、アーカイブ作成を物理削除完了とは扱わない。アーカイブmanifestは733,130,710 bytes・198 files・98 Segmentsを記録する。payload全体の独立した再hash検証は実行していない。

15:58:51と16:01:30のOS観測では、Serverが対象Workerのsource lock、Session lock、および元のSegment JSONLを開いており、読取り対象Segmentも異なった。保存phaseの進行と合わせ、単に失敗して停止した操作とは区別する。現在のFDだけで呼出しstackや各段階のCPU時間を確定したものではない。

## 長時間化する境界

[削除入口](../../crates/workspace-server/src/server.rs) の3186–3190・3325–3329行では、Journal input handoffを進めてから物理削除へ進む。[input handoff](../../crates/workspace-server/src/server/worker_input_handoff.rs) の405–432行はfreeze、483–502行はアーカイブ公開・引継ぎ記録、521–540行はwriter解放と保存phase更新後の `recover_input_handoffs` を行う。後者も同じ呼出し経路内で同期的に実行する。

[有限入力の収集](../../crates/workspace-server/src/server/backend_recording_job.rs) の54–134行は全固定範囲を小片にしてメモリへ集め、その後にJobをadmitする。[引継ぎ側](../../crates/workspace-server/src/server/worker_input_handoff.rs) の589–642行は各memberの `[0,end)` 全量を渡し、[capture adapter](../../crates/workspace-server/src/server/retained_input_source.rs) の81–125行がRuntimeへ各小片を要求する。

[Runtimeの固定範囲読取り](../../crates/worker-runtime/src/runtime/removal.rs) の1324–1446行は、元Workerが存在すればlive sourceを使い、operation/source/Sessionのlockを保持してcaptureする。[公開素材capture](../../crates/session-store/src/capture/recording.rs) の516–542行は小片ごとにreplayを開き、全unionを作り直し、固定descriptorsとの一致を検証してから要求された小片を返す。

[union実装](../../crates/session-store/src/committed_replay.rs) の350–394行は保持Segmentごとに `Self::open` し、420行以降のopenは指定Segmentの祖先系譜を再構成する。対象のSegment先頭レコードから親IDだけを集計した結果、98 Segments・最長98段・全Segmentの祖先延べ4,851段だった。これはソースの走査構造とmetadataから求めた量であり、実I/O回数・総読取りbytes・profileの実測値ではない。元canonical JSONLの合計は422,397,004 bytesで、trace等を含むarchive全体のbytesとは区別する。

## 入力全量が既存上限を超える問題

対象freezeのdescriptorが示す公開本文は合計69,871,051 bytesある。[記録入力の上限](../../crates/workspace-server/src/backend_job_recording_input.rs) の57–59行は一件64 MiB（67,108,864 bytes）。本文だけで上限を超え、JSON等の付帯bytesも必要なので、現行の全範囲を一件へ集めるadmissionは上限内に収まらない。

これは保存されたfailureではなく、固定入力量と現行コードから分かる後続の制約である。16:01以降の限定照会では、このSessionに以前の記録入力は存在するが、今回の固定範囲 `[0,28278)` 全量に一致する入力の受付記録はなかった。古い小範囲のJobを今回の引継ぎ完了証拠にしない。

`recover_input_handoffs` のエラーは削除入口側で警告にして保持するため、入力admissionの失敗を削除operation全体の終端失敗と同一視しない。アーカイブと責務移管が確定した後の物理削除と、未受付の記録入力の復旧は別の到達状態である。

## 確定していないことと対応対象

直前のpublication ownerエラーは同Workerの独立した失敗記録であり、今回の長時間走査の原因だとは確定していない。tmuxに残る03:36:05のarcadia `cleanup-executions` / `worker_removal_authority_unavailable` も別要求で、直近Producer操作へ結び付けない。前件の `replay_authority_unavailable` を今回の原因とする証拠もない。

修正対象は、固定した履歴を小片ごと・祖先ごとに再走査する読取りと、保全済み入力の全量admissionを削除要求内で同期実行する境界である。固定scope・消去fence・所有者・受付receiptを維持しつつ、再利用できる検証済み読取りと、上限内の有限入力を明示的に所有する引継ぎへ改める必要がある。記録を飛ばす、pinを手動で外す、DB行や元履歴を削除する、単にtimeoutやサイズ上限を延ばすことを対処にしない。

調査はtmux、限定したmetadata・freeze・manifest・Segment親ID、Server DBのread-only照会、OSのexe・FD・wait channel、ソース照合と本報告の追加に限定した。元履歴本文・非公開prompt・認証情報は出力していない。対象Workerへの削除再試行・停止・再開・再送、稼働設定・データ・製品コードの変更、再起動、build/test、commit/pushは行っていない。
