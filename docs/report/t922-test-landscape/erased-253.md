# T-921 #253②｜明示消去後の Worker 削除が 503 になった8例

**8例とも削除用の在庫取得が失敗した。うち F16–21 では、その直前に旧 Archive 要求の再実行も失敗した。** T-921 #96・97（`c6ee2522b`、取消前に観測した各例の 503、期待 200）と応答を作る分岐から、ここまでは確定する。消去済みの親 Session に生存を要求する旧実装は両失敗を説明できるが、各呼出しの最初のエラーは保存された応答から復元できない。

## 消去前の状態と失敗点

行番号は旧版。S＝`crates/workspace-server/src/server/tests/subjektiv_journal_tests.rs`、J＝同 `journal_removal_tests.rs`。正式名は[旧55件の対応表](../t921-history55-20261216.md)を参照。

|例|消去直前の状態|消去後の操作と停止点|
|---|---|---|
|F16|`executing`：Archive 公開を妨げ、失敗保存も中断|再オープン → A（S:5316）|
|F17|`executing`：同じ二重中断|同一プロセスで再送 → A（S:5316）|
|F18|`failed`：公開を妨げ、失敗を明示保存|再オープン → A（S:5316）|
|F19|`failed`：同じ失敗保存|同一プロセスで再送 → A（S:5316）|
|F20|`planned`：実行中への更新を中断|再オープン → A（S:5316）|
|F21|`planned`：同じ更新中断|同一プロセスで再送 → A（S:5316）|
|F27|停止済みの `SubjectRemovalFixture`、履歴あり、旧計画なし|同じ消去を再送し、組込み転送で初回 Remove → B（S:4950）|
|F42|実 Controller の `RemovalFixture`、停止後 `seed_active`、旧計画なし|同じ消去を再送し、削除サービスを直接呼出し → B（J:2919）|

**A：旧計画の照合で停止**（#96、083–088）。S:5148–5187,5246–5360 は `SubjectRemovalFixture` で記録・解放を済ませ、対象の登録プロファイルを `builtin:default` に切り替える。`executing`・`failed` では初回 Remove 後、実行失敗の保存境界を `fail_worker_removal` で明示的に作る。公開先の障害や更新中断を解除してから旧状態と Archive を確認し、明示消去する。再オープンは停止済み実行の証拠を保ってストアとカタログを開き直す。`server.rs:2982–3083` は `planned` と `failed` を再準備し、`executing` はそのまま再開する。`erased_removal_outcome_unknown`（同:2575–2635）には、消去確認 `Some(ack)` → 旧入力で `execute_worker_retention` が `Err` → `worker_retention_inventory` も `Err` が必要。旧計画の失効・再計画より前であり、旧要求の未受理や原本削除済みを意味しない。

**B：初回計画の前で停止**（#97、100・125）。S:4933–4955、J:2900–2924 はいずれも消去記録と原本ディレクトリの不在を確認し、再消去も成功した。`retention_inventory_unavailable`（`server.rs:3086–3139`）は停止確認と `prepare_worker_removal` 成功後の在庫 `Err`。消去証明があれば物理消去と解放を再確認して `Some` を返すが、応答だけでは `Ok(None)` と区別できない（`server/subjektiv_journal.rs:2078–2119`）。旧 Archive 再実行も新 Purge 実行もこの失敗には介在しない。

## 旧実装で拒否が必ず起きる条件

1. S:1022–1039,3402–3524 と J:445–467,565–589 は親の ID を `metadata.json` の `active` に保存する。通常の親消去は所有権の記録を保存し、永久消去の印を立ててから `session/` と `external/` を除く。親のメタデータは残る（`worker-runtime/src/runtime/parent_erase.rs:265–315,374–417`、`session-store/src/retention.rs:199–224`）。このため原本がなくても `aggregate_session_id` は `saved.or(active)` で同じ ID を返す（`worker-runtime/src/retention.rs:221–285`）。
2. その ID と消去の印が保たれ、先行検査・ロック取得・状態読取りが成功すれば、`lock_live` は `SessionErased` を返す（`session-store/src/retention.rs:114–119`）。旧 `worker-runtime/src/retention.rs` では、A の Archive 転送（完了済み受領証で戻らない場合、:1868–1931）も、A・B の在庫（:1737–1760）もこのロックを要求し、:541 で `InvalidRequest` に変換する。再公開の拒否は必要だが、削除計画用の在庫まで拒むと復旧できない。
3. **到達条件と実際のエラーは別。** `runtime.rs:6163–6190,6883–6989` の Worker 照合、受領証の検査、`worker.json` 読取り等でも先に失敗し得る。Server は A の両方、B の在庫の原因を `Err(_)` で捨てる。実際に S:5438–5484 は `worker.json` 欠落でも A と同じ応答を要求する別の負例。8例で欠落が起きた証拠ではない。

## 修理と保存結果の射程

- `a11114a93` は `erased_parent_cleanup` で親の所有記録・Workspace／Worker／Session の一致、原本・外部資料の不在、子の消去を検証し、独立した兄弟の消去と保留中の Purge 再開に使用した。永久消去の印だけでは許可せず、旧在庫の生存要求はまだ残る。
- `403bd1b40` は在庫取得時にも公開ロック下で親を再照合し、上の証明と兄弟ごとの検証を経て親 ID、空のセグメント列、残存量を返す。通常読取りや Archive を再許可しない。A では旧指紋と受理不明を監査に残して旧計画を `stale` にし、理由を保った別操作の Purge へ進める。B では生成・Archive なしの Purge、特に F42 では記録引渡し・モデル入力なしと再結合拒否を検査する。
- #110 の MR `01a23e14-2f3d-75e1-bdee-642abe45b326` seq4 の在庫修理前 503 → 修理後成功は別例 F24。#97 の所有記録欠落による 409 も F24 のみ。seq9 の `403bd1b40` 通常実行では旧名照合の49成功に本8例が含まれる（旧失敗は F43・45・47、別に旧名不一致3、全体は6失敗）。旧版から8例の検査本体に変更はない。これは修理後の保証を裏付けるが、各例で一つの変更だけを切り替えた比較ではない。[#251 の照合](accept-251.md)を含め既存結果の再読であり、新規再現ではない。

[今回の通常実行](audit-253.md)では F16–21 順に `070`–`075`、F27 `087`、F42 `112`、上記 `worker.json` 欠落の負例 `080` が成功。旧版の実行を再現したものではない。#253 で示された T-924 の Open、T-925・927 の Completed は、各経路の修理や当日の内因の証明には使わない。
