# T-889・T-890・T-893・T-934のWorkdir拒否と認可HTTPタイムアウト

## 判断

理由詳細のない `denied` だけを根拠に、4件を権限不足とは判定できない。T-889では実際の認可HTTPタイムアウトが保存され、同時間帯の独立Runtimeでも約10秒の通信タイムアウトが集中している。現行実装には、この通信失敗をWorkdirの認可拒否へ一律変換する経路がある。

4件に共通する障害候補は認可HTTP経路の利用不能だが、個々のWorkdir拒否と認可要求の一対一相関、応答を遅らせた下位原因は未確定である。T-934の子WorkerのEdit拒否は、command_output拒否とは別操作として記録する。

## 対象と観測範囲

利用者から、4件とも未完の変更を保持し、認可と元操作の状態確認を待っているとの報告を受けた。調査では稼働DBを読取り専用で参照し、保存Workerセッション、tmuxのServer/Runtimeログ、現行ソースを照合した。以下の時刻は2026-12-04のUTCであり、Workdir失敗の時刻は保存Tool結果の記録時刻である。

対象Runtimeは `arcadia`、Workspaceは `0197a949-4b6b-7f2a-9d9a-1f87e3a4c5b6`。

| Ticket | 親Worker ID |
| --- | --- |
| T-889 | `01a23fa3-7ae2-7fc1-8336-f2dd85b02465` |
| T-890 | `01a23fa1-368b-76f2-b00f-051676fd63f9` |
| T-893 | `01a23fa6-f651-7811-ab5d-207ca62455fb` |
| T-934 | `01a23fa3-7ac5-7dc0-a76a-63cd818a43fa` |

T-934の対象子Workerは `diagnostic-http-wiring`（`01a23fa7-27a4-7662-aedb-5fc1674a9e01`）と `serial-validation`（`01a23fac-4a31-7c63-864e-b3d6ff5681c6`）。親の保存セッションは `yoi.local/runtime/workers/<親Worker ID>/session/segments/`、子は同じ親の `external/builtin.sub-worker/children/<子ID>/session/segments/` にある。これらは当時のローカル観測資料であり、現行権限の正本を代替しない。

## 保存結果で確認した失敗

| 時刻 | 対象 | 操作 | 保存entry_id |
| --- | --- | --- | --- |
| 06:27:50.360 | T-934 / serial-validation | command_output | `01a23fbc-d7d8-7693-9384-3a48b134981a` |
| 06:27:50.376 | T-889 | command_output | `01a23fbc-d7e5-7e10-b642-9c9855f14151` |
| 06:27:50.376 | T-934 / diagnostic-http-wiring | edit | `01a23fbc-d7e8-7290-bf4c-6940eceac5b4` |
| 06:27:51.195 | T-889 | command_output | `01a23fbc-db1b-75d2-a70d-dd3343d543a7` |
| 06:27:51.727 | T-893 | command_output | `01a23fbc-dd2f-7183-a6d4-037ecd38b883` |
| 06:27:52.729 | T-890 | command_output | `01a23fbc-e119-7751-ace6-0a85449a472f` |
| 06:28:00.396 | T-934 / diagnostic-http-wiring | edit | `01a23fbc-ff0c-7203-a5e6-b94d46d5cebe` |

これらのfailureは `classification=denied`、`denial_reason=null`、`failure_reason=null` で、causesとdiagnosticsも空だった。操作相関も `correlation=null`、`operation_ref=null` のため、この結果だけから拒否元や元コマンドの終了状態を復元できない。

06:28:21.575のT-889の別Tool結果（entry_id `01a23fbd-51c7-7762-adff-3bbd215b66b4`）には、`POST /api/w/<workspace_id>/authorization/check` の送信が `operation timed out` で失敗したことが保存されている。宛先はローカルServerの8787ポート。これは認可要求のHTTP失敗を直接確認できる証拠だが、先行する2件のcommand_outputと同じ要求ではない。

## 同時間帯のRuntimeログと権限記録

tmux `0:0.1` の独立Runtimeログでは、06:27:35–06:28:40の区間に `Runtime Workspace request failed`、`stage=text_request`、`kind=timeout` が18件あった。所要時間は10,017–10,067ms。06:27:51.195、51.727、52.729付近のログは上表のTool失敗時刻と整合するが、このWARNにはWorker ID・要求パス・要求IDがなく、一対一の因果関係は証明できない。

tmux `0:0.0` のServerログの保持範囲も確認した。06:27–06:29に、4親Workerの診断用ハッシュと相関できる拒否ログは確認できなかった。成功要求や処理途中の全要求がこのログに残る保証はないため、これは要求の未到達やServer正常の証拠ではない。DB容量不足、接続確立待ち、Server処理待ちなどのどこで遅れたかは特定できていない。

調査時点の `core_worker_execution_grants` は4親とも `revoked=0` で、発行上限 `issuance_ceiling` に `bash.execute` と `filesystem.write` が含まれていた。固定上限の操作キー欠落は確認されなかったが、発生時の現行policy・対象資源・子の委譲scopeまで許可されたことを意味しない。以前調査したT-921の操作キー欠落やT-454の認可503とも、同一原因とは断定しない。

## 確認したエラー変換経路

現行ソースでは、通信タイムアウトでもWorkdir failureの分類が `denied` になり得る。

1. [worker.rs](../../crates/worker/src/worker.rs) の `authorize_operation_scope` は認可POSTを10秒制限で実行する。通信失敗はエラーで返り、非成功HTTP応答も `AuthorizationRejected` になる。
2. [workspace_request.rs](../../crates/worker-runtime/src/workspace_request.rs) のblocking HTTP送信は指定timeoutを適用し、reqwestのtimeoutをtransportエラーとして識別する。[worker_source.rs](../../crates/worker-runtime/src/worker_source.rs) は `kind=timeout` をWARNに残してから `WorkspaceClientError::Request` に変換する。
3. [authorized_workdir.rs](../../crates/worker/src/authorized_workdir.rs) の `authorization_error` は `WorkspaceClientError` の種別を分けず `WorkdirError::Denied` にする。command_outputの認可とEditの事前認可はいずれもこのadapterを通る。
4. [failure.rs](../../crates/workdir/src/failure.rs) の公開分類には、詳細理由のないDenied用の説明文がある。今回の保存結果はその説明と一致し、元の通信原因を示す構造化理由は残っていない。

したがって、アクセスを許可せず安全側で止めることと、停止理由を権限不足と分類することは分ける必要がある。修正する場合は認可の実際の拒否と通信・依存先利用不能を型付きで区別し、秘密を含む生エラー本文の転載ではなく安全な診断理由と相関情報を保持するのが妥当である。今回、実装変更や隔離再現試験は行っていないため、この経路を各失敗の発生経路として確定したわけではない。稼働binaryと調査sourceの同一性も確認していない。

## 元操作の状態と安全な再開条件

出力回収の失敗はコマンドの未開始・終了・成功・停止のいずれも保証しない。同時間帯のRuntimeログにはBashの既存Drop cleanupがあり、取消が `Acknowledged` でも、drainが再びdeniedで失敗する例と `TerminalConfirmed` になる例が混在していた。これらのcleanupのoutput_idと上表の個別Tool呼出しとの対応は未確定であり、特定Ticketの停止・成功とは扱わない。取消受付と停止確認も区別する。

T-934のEditも、保存結果が `mutation=not_reported` であり、個々のファイル変更の有無は未確認である。仮に事前認可のtimeoutならprovider Editは未dispatchだが、今回の情報だけでその経路を断定しない。

再開には、対象Workerの現行認可が正規経路で応答することと、元操作の状態・副作用を所有側の正規記録で照合できることが必要である。health応答や現在のgrantだけで復旧済みとはしない。元操作が実行中または結果不明なら、同じコマンド・変更を重ねて再実行しない。既存ハンドルによる正規の状態照会が使えなければ、その不足を明示して変更と記録を保持する。

調査では対象コマンドの再実行、拒否された出力の別経路取得、Workerの入力・停止・Restore、権限変更、DB・保存metadataの変更、未完変更の削除・commit・統合、Server/Runtimeの再起動を行っていない。報告文書の追加のみ行った。

## 検証範囲

ソース照合時のHEADは `27eaae08172f585c77b2f114123831340f1db641`。作業開始時には別調査の報告文書が未追跡で存在しており、本調査では変更していない。本報告は未commitの文書追加であり、MRは作成していない。

文書向けに `git diff --check HEAD`、新規文書の空白・相対リンク確認、状態契約命名検査を行い、実行結果は本セッションの検証記録に残す。製品コードを変更していないため、製品テスト、標準スイート全体、baseline比較、修正後試験は未実行であり、障害の再現成功や復旧確認を主張しない。
