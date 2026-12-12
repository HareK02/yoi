# T-921の未作成SubWorker予約が一覧・Stopから到達不能

`ct-independent-review` は停止済みReviewerではなく、初回のscope検査で失敗し、Sessionを作る前の永続名前予約だけが残ったものである。新規起動はその予約に拒否されるが、一覧とStopはSessionの存在を前提にしているため、公開操作から予約を解消できない。session_idを見落としたのではなく、作られていないSessionのIDを要求している不整合である。

## 保存された事実

親は `arcadia/01a22443-ac5c-7d92-aa73-c3312cdf4df2`、MRは `01a26411-2586-7781-ba74-11387e73662f`、公開候補は `ebab75a1dd483d92837d6cddfaee7551f9f910f4`。以下はUTC、日本時間は+9時間。

- 親の `yoi.local/runtime/workers/<親ID>/session/segments/01a26404-2860-7770-9504-791b558147ec.jsonl` の292行に、2026-12-11 07:48:39.221のSubWorkerSpawnがある。名前は `ct-independent-review`、mainへのwrite `.`、callは `call_999e67245ccd49c69be5fdd4f3a883dd`。294行の07:48:42.132に `scoped write path . overlaps an active child scope after provider resolution` を返している。
- 同じ親の `external/builtin.sub-worker/registry.json` に予約ID `01a26413-58c1-7b32-8354-41bd7fc6e271`、元操作ID `01a26413-58b5-7181-8221-60ec691834ea` が残る。registered=false、creation_started=false、stop_requested=false、last_error=null、last_notified_source=null。
- `children/<予約ID>/` とそのmetadata.jsonは存在しない。実行、Session、レビュー登録まで到達した記録はない。
- 初回直後のWorkerList（302行、12-11 07:49:10.216）は203件を返すが、ctは含まれない。
- 12-12 09:40–09:42の保存記録には、他の子41件へのWorkerStopと全41件の `WorkerStop - done` がある。503行、09:42:46.809の一覧は203件すべてstopped。したがって「何も整理していない」「全対象で解放0件」という説明は正確でない。ctの孤立した名前予約が解消できていないことと分ける。
- 次のsegment `01a269a3-2597-7241-a51c-9e5c07bf84d1.jsonl` の102–103行で、12-12 09:46:17.474に同名を起動し、09:46:17.487に `SubWorker name is already reserved; explicit stop is required for reuse` を返す。callは `call_5843a0a9b98b49dcb6c08eef11917437`。
- 同segment144行、09:47:49.333の一覧も203件すべてstopped、ctは含まれない。ctへのStop要求は記録されていない。session_idがなく操作を構築できなかった、という利用者報告と整合する。
- 同segment154行にMRコメント8の保存返却がある。eventは `01a269a7-308d-70a0-8e8d-856db84f6c29`、12-12 09:48:14.228539142。直前の保存ShowMRはreview_attempt=null、review_status=none。これは当時の応答であり、本調査でMRの現在状態を再照会したものではない。

## 予約が残り、対象が見えなくなる経路

照合したcheckoutは `7e0a4fb749384a59fcea8642303f2ab5349d237a`。稼働binaryとの完全なsource同一性を別途証明したものではないが、保存された分岐・拒否・未作成予約と一致する。

1. [`SubWorkerSpawnTool::execute`](../../crates/worker/src/spawn/tool.rs) の1138–1156行は、scope検査より先に永続予約を保存する。1204–1222行でメモリ上の名前予約を取り、Workdir brokerのscope検査を行う。ここで拒否されるとcreation_startedやSession作成へ進まない。
2. [`InternalSpawnReservation::drop`](../../crates/worker/src/spawn/registry.rs) の347–358行は、未commitのメモリ上の名前予約を解放する。しかし永続予約は失敗終端・取消されず残る。
3. [永続予約の重複判定](../../crates/worker/src/feature/builtin/sub_worker/persistence.rs) の609–653行は、同じ操作ID・同じ入力の再送なら元予約を返す。一方、新しい操作IDから同じ名前を使うと、stop_requested=falseの元予約があるため「明示Stopが必要」と拒否する。通常の新しいTool呼出しは元の操作IDの再送ではない。
4. `spawn/tool.rs` の956–959行は、registered=falseかつcreation_started=falseの予約を復元対象から外す。Sessionがないので通常のWorker recordも作らない。
5. `spawn/registry.rs` の1183–1186行で一覧に出るのは実体のあるinternal/retained records。[WorkerStop](../../crates/worker/src/feature/builtin/manage_worker.rs) の411–436行はnameとsession_idが一致するinternal recordを要求する。`remove_internal_exact` もrecordがないと予約のrequest_stopまで到達しない。

永続予約には安定IDがあるが、それはWorkerのsession_idではない。予約IDをsession_idとして捏造しても正式なStop対象にはならない。エラーが要求する「明示Stop」の対象が構成できないことが今回の根因である。

## 元のscope競合と現在の名前競合は別

[`Workdir brokerのscope検査`](../../crates/workdir/src/scope.rs) の1152–1203行は、既存write leaseのvalidityがactive、またはcleanup_pendingのものを競合対象にする。これは現在その子がツール実行中だという意味ではない。providerのpath解決後に重複を確認し、重複があれば新しいwrite leaseを登録する前に拒否する。

従って、ct自身が最初の競合scopeを保持したわけではない。初回は別の既存leaseに拒否され、後にはctの名前予約に拒否されている。初回エラーは競合相手の子IDやlease IDを返さず、保存されたregistryの依頼scopeだけでも、当時のlive validity・cleanup状態を一意に復元できないため、元の競合相手までは特定できなかった。

他の子41件のStop成功は確認したが、その後の同名起動はscope検査より前に止まっている。このため、元のscope競合が今も残っているか、既に解消したかは今回の記録から確定しない。stopped表示で一覧に残るrecordは履歴保持でもあり、名前・scopeの占有が残ることと同義ではない。

## 修正・復旧方針と実施範囲

Session未作成でscope拒否が確定した起動については、その元操作を失敗終端・補償し、名前だけを予約し続けない扱いが必要である。元操作の識別と失敗結果は保持し、単に行を削除して過去の同一操作を別の新規作成へ変えない。作成・登録・入力受付の結果が不明な起動には、この自動解放を適用しない。

既に残った予約も親が観測・取消できる正式な対象にする必要がある。Sessionがない予約にWorkerのsession_idを要求せず、親の所有権、安定した予約/操作ID、期待する現在状態を照合して扱う。名前だけで現在の別identityまで解除するAPIにはしない。scope競合の診断には、認可範囲内で競合leaseの所有者と保持理由を対応付けられる観測が必要であり、並列排他を外す修正ではない。

調査は限定した保存registry・操作結果・ファイル存在・ソースの照合とこの報告の追加。再起動、子の起動/停止、予約取消、稼働データ直接編集、MR/Ticket操作、製品コード変更、build/test、commit/pushは行っていない。利用者提示のRust 62件・Web 63件は今回再実行・独立検証しておらず、T-921全体の検証・コスト評価の完了も主張しない。
