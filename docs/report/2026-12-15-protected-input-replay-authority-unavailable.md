# 保護入力の再認可がリプレイ防止記録の保存失敗で停止

直接原因は、ServerがRuntime要求の署名・要求内容を照合した後、リプレイ防止のJTI消費処理がエラーとなり503を返したことである。ProducerとCompanionの保存された実行失敗を、時刻だけでなく既知Worker IDの診断hashでもServerログに対応付けた。リプレイを検出した拒否や、操作権限の不足とは別である。同時間帯のSQLite書込み競合が下位原因として有力だが、対象要求の元SQLiteエラーとロック保持者は保存診断から特定できなかった。

## 対象と照合した証拠

調査checkoutは `51d998a99`。以下は2026-12-15 UTC。tmuxのServerは `%0`、Runtimeは `%1`。観測時の実プロセスはServer PID 656977、Runtime PID 657057で、実行ファイルは当該checkoutの `target/debug/` を指す。ただし、稼働binaryとsource commitの完全な同一性を証明したものではない。

Workspaceは `0197a949-4b6b-7f2a-9d9a-1f87e3a4c5b6`。保存先の接頭辞は `yoi.local/server/workspaces/<Workspace>/embedded-runtime/workers/`。

| 対象 | 保存された失敗 | 対応するServer要求 |
| --- | --- | --- |
| Producer `01a20c90-6de1-72b0-bbcc-3c4be26bdf9f` | segment `01a2717e-896e-7591-94e1-ae0a618f14e5` の320行、02:59:09.116、entry `01a277a3-bcbc-7e50-b7a0-1488a053d7f0` | 02:59:09.086457、POST authorization/bound-check、request `01a277a3-bc9e-7ad0-ac0d-ee30b7bf538c` |
| Companion `01a20e6d-0ec3-7ef3-933c-ccc80d10f03a` | segment `01a274b6-54cb-7b90-8858-831f19e46a34` の719行、03:07:07.654、entry `01a277ab-0a06-7c32-9392-1b7ece354441` | 03:07:07.625228、同bound-check、request `01a277ab-09e9-7f13-9998-d6e6e23466e6` |

両保存記録は `run_errored`、failure=engine、interrupted=trueで、利用者提示の `pre_llm_request interceptor failed: dependency: protected input supply rejected: workspace Host authorization failed: replay_authority_unavailable` と一致する。Serverはいずれも503、reason=replay_authority_unavailable、proof_verification=request_verified、store_cause=other。

Producerには同じsegmentの418行、03:03:20.554にresident behavior更新hookのFailClosed拒否もある。対応するbound-checkは03:03:20.518490、request `01a277a7-92c6-73b3-a7b6-6a849aae6528`で、同じ503分類だった。

Serverのclaimed runtime/worker診断hashを、実装のdomain-separated SHA-256に既知の `embedded-worker-runtime` と上記Worker IDを入力して照合した。proof・token・鍵・依頼本文は読み出し・転載していない。保存上のWorker statusは実行完了や現在の受付可否の証拠にしていない。

## 失敗の境界

[Runtime要求の検証](../../crates/workspace-server/src/worker_source/runtime_request.rs) の299–335行では、署名・対象・method・path/query・body digest・時刻の照合後、JTI消費のエラーをreplay_authority_unavailableにする。重複JTIを正常に観測した場合のreasonは別のreplayであり、今回のログとは異なる。request_verifiedはここまでの照合段階であって、JTI・catalog・現在の権限の全検査を通過した意味ではない。

[JTIの保存](../../crates/workspace-server/src/store.rs) の6477–6514行はDB executorとcatalog接続を使い、同一トランザクションで期限切れ行の削除、新しいJTIの挿入、commitを行う。Workerの保護入力を読むだけの認可要求でも、この書込みが必要になる。元のtyped store errorはruntime_request.rsの53–60行で、executorの3分類以外はotherに集約される。SQLite busy/lockedと他のSQL失敗を対象要求ごとに区別できず、どのSQL段階が失敗したかも残らない。

さらに、[managed storageの前後検査](../../crates/feature-storage/src/lib.rs)の1424–1456行も同じエラー境界に入る。操作後のidentity検査が失敗した場合を含むため、対象DBが必ずcatalog本体であることや、失敗要求のJTIが必ず未消費であることまでは、このreasonだけで確定できない。

[保護入力の供給前検査](../../crates/worker/src/worker.rs) の4321–4424行と[interceptor](../../crates/worker/src/ipc/interceptor.rs)は、保持された入力についてもHostへの再認可を行い、失敗をdependencyとしてLLM要求前に停止する。今回のengine failureはこの拒否の包み方であり、LLMサービスが要求を処理して過負荷を返したという意味ではない。

## SQLite競合の証拠と限界

Server paneには02:56:27の通知scan群、02:58:47・02:58:58・03:00:05・03:00:17の通知failure保存、03:00:39のWorker activity配送scanで `database is locked` がある。対象のJTI保存と同時期にcatalog書込み競合が実在する。[接続設定](../../crates/workspace-server/src/store.rs)の12781–12795行はbusy_timeoutを5秒にする。ただし、この設定と同時期の競合だけで、対象3要求の下位エラーをSQLite busyと実測したことにはしない。

調査時のServer DBはread-only接続で限定照会した。WAL形式、JTI期限索引の存在と利用を確認し、03:41:53までのJTI消費記録が進んでいた。照会時の保持JTIは126件、期限切れは0件で、期限切れ行の無制限な堆積を示す状態ではなかった。これは過去の失敗要求を回復させた証拠でも、対象Workerが正常に再開した証拠でもない。

現在のcatalog DB/SHM/WALを開いているプロセスはlsof上Serverのみで、観測した瞬間の `/proc/locks` にcatalogのwrite lockはなかった。この現在値から、失敗時のロック保持者、長時間トランザクション、どの接続同士が競合したかは逆算できない。Live processへのtrace attachや障害再現は行っていない。

## 対応対象と実施範囲

調査・改善の対象は、共有catalog上のJTI書込みと競合する処理、その保持期間、および下位保存エラーの診断である。安全なSQLite primary/extended code、JTI処理段階、DB待機・実行時間を要求に結び付ければ、raw SQLエラーや秘密を公開せずに今回のotherを絞れる。通知scanの非待機化はscan自身の書込み予約待ちを短くする修正であり、認可用JTIと他のwriterの競合全体をなくすものではない。

JTI消費の省略、認可失敗の成功扱い、保護入力検査の無効化、保存行の手動削除は対応策にしない。ロック保持元が未確定のままtimeout延長やRuntime再起動を根本対処としない。

実施はtmux、限定した保存失敗・metadata、OSの実行ファイル・FD・lock、Server DBのread-only schema/集計/索引計画、ソースの照合と本報告の追加。製品コード・稼働設定・稼働データの変更、対象への入力再送・再開、権限変更、再起動、build/test、commit/pushは行っていない。
