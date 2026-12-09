# T-921 BH：非空Rust targetの効率見直しpilot

**固定8対象のうち7対象（登録64名）の全case群を読み、Rを0→7へ増やした。** 残るMR storeは一部の意味レビューまででP。通常全体はN141 / R7 / P8 / U126、証拠確認済み全体見直し率は7/141＝4.96%。Rの内訳は静的な改善候補あり4、現範囲では変更不要3、今回の修正反映0である。これは修理完了率・速度改善率ではない。

## 固定範囲と判断の方法

基点は `3308d05bdeeeb0dc913313c0e163a85ff203c294`、文書のみの比較点は `815d0dbcbae3f46706bf3b5b6c4f58d91a062a1a`。BGの全141行・旧R0/P7/U134はこのGit snapshotで追跡できる。[現表](inventory/review-coverage-3308.json)は同じ母数/IDを保持して8行だけ更新した。空7targetは選んでいない。

19:52:18Zに下記8ID・入口file hash・計120登録名を固定し、入替なし。既保存のsuite時間約3–21秒、実DB準備や内部Cargoの兆候から選んだ。時間の大小だけでRを認定せず、登録case群、本体と関連helper、製品のcaller→結果を読み、故障/接続層・入力/反復・不変準備と隔離・待機・重複を判断した。表の全体Rはこの静的意味レビューの終了であり、新規実行/効果確認ではない。

| 固定ID | 登録名 | 到達 | 判断 |
|---|---:|---|---|
| `merge-request/store[test]` | 56 | P | 14caseとfixtureまで。残りを読んだことにしない |
| `ticket/migration[test]` | 6 | R | 不変なfresh比較schemaを反復構築する箇所を縮小候補へ |
| `yoi-plugin-runtime/executor[test]` | 24 | R | 同じ生成Componentをlimit軸ごとに再構築する箇所を縮小候補へ |
| `ticket/posts[test]` | 9 | R | schema破損verifier専用caseの不要なTicket作成を分離候補へ |
| `yoi-plugin-pdk/template[test]` | 5 | R | 変更不要。2種類の実Rust buildは別の契約を守る |
| `workspace-drive/catalog_authority[test]` | 5 | R | 変更不要。3種の物理置換とcommit/rollbackは別故障 |
| `workspace-drive/storage[test]` | 13 | R | 変更不要。小入力・最小競合・実restart/blob接続を維持 |
| `yoi-plugin-runtime/ticket_component[test]` | 2 | R | 同一artifactの不変Executor/compiled pair重複準備を共有候補へ |

## 具体的な判断と必要な検証

以下の参照行は3308の位置。改善候補は未実装・効果未測定で、採用判断前に比較が必要。製品の不具合を発見・再現したという報告ではない。

### Ticket migration：R、改善候補あり

`crates/ticket/tests/migration.rs` 全352行を読んだ。6群は保持世代15/16/17の値/receipt/制約/reopen、拒否世代/壊れた履歴、最終receipt失敗時の二段rollbackとhost work、historical境界、旧receipt prefix、host FKである。製品 `sqlite_schema.rs:300-500,833-978,1071-1107` のsavepoint・現shape検証と対応する。`seed`は大量無関係データではなく、各永続tableの保持を守る最小1行群。世代やprefix行を間引かず、移行対応範囲を変えない。

`retained_upgrades_preserve_rows_constraints_receipts_retry_and_reopen` のfresh in-memory DB生成・現schema移行・正規化（124行付近）はversionループ内で同じ比較先を3回作る。**比較先の正規化schemaだけをループ前で1回作り3回再利用**できる候補。移行される3DB、全table値照合、制約負例、再open/replay/reopenは独立のまま残す。固定sleep/compileなし。最小検証は本target全6名、3世代それぞれの比較とrollback/receipt負例、変更前後同条件反復。新schemaや移行省略への置換は不可。

### Ticket posts：R、改善候補あり

`posts.rs` 全213行と `posts/content_changes.rs` 全486行を読んだ。9群は初期/議論postのidentity/author/body CAS、編集不可/他Ticket、dispatchの原子的snapshot、実変更field/actor、初期と議論のfact区別、noopの検証維持、host capture失敗のrollback、保存制約/foreign Workspace、schema verifierである。`lib.rs:3091-3131,3300-3359` → `content_changes.rs` → 実SQL fact/outboxに接続した。文字列/target順序は最小、初期/議論の2反復とnoop表は別分岐で削らない。sleepなし。編集/trigger効果の群は実DB・独立fixtureが必要。

`verifier_rejects_weakened_fact_constraints_trigger_and_migration_history`（content_changes:447-485）は各破損ごとに `Fixture::new` でTicket作成/initial post/resource key/outboxまで準備するが、結果はschemaと履歴の拒否だけを読む。`sqlite_schema.rs:480-829,908-978` は構造/DDL/履歴/FK検証で、このcaseはTicketの値保持や編集をassertしていない。**このcaseだけをschema+receiptを持つ専用実DB fixtureへ狭め、Ticketの作成を省く**候補。8 DDL破損＋3履歴破損を全部独立DBで維持し、正常schema対照と各mutationが実際に適用されたことを確認する。編集/capture/データ保持を調べる他caseへこの縮小を広げない。最小検証はposts全9名＋同crateのmigration/schema関連負例、同条件比較。新fixtureが別理由で常に失敗する退行を防ぐ必要がある。

### Plugin executor：R、改善候補あり

`tests/executor.rs` 全1031行、`tests/guest/src/lib.rs` 全138行、製品 `src/executor.rs:114-330` とsandboxの検査を読んだ。全24群はtyped出力/admission、HTTPS binding/drop、fresh memory/log、入力/出力、trap/fuel/memory/resource、stale/foreign、取消/共通deadline/遅延結果、同時identity、ABI/digest、start時import、context不一致、initial各limit、CPU期限、grant/op ceiling、payload/config、HTTP独自期限/応答上限、drop lifetime、複数memory/tableのaggregate、上限、private/nested resource拒否である。Wasmtime/Component/adapter接続が検出対象で、全面mock化しない。

`private_and_nested_component_resources_fail_closed_before_instantiation:984-1031` はresources軸2 × depth3 × allocate2の12回で、**同じ6種のbytes/packageを2回生成**する。`private_resource_component` とpackの不変結果6組をresourcesループ前に構築する候補。12拒否は残し、両Executor・各compileによるpolicy拒否・admission0・両fresh正常呼出しを維持する。新しいEngineへ別EngineのCompiledToolを流用してはいけない（製品runはEngine同一性を検査する）。guest Cargoは既にprocess内OnceLockで1回なので、それを再度「削減」と数えない。

過大入力の70,000/40,000は実出力上限/JSON escapeを越える負例、64 resource.newは既定32を越える再現であり、単に小さくしない。2回のfresh Store呼出し、2同時呼出し、枯渇後のfresh確認は各故障の観測に必要。deadlineはpaused clock、取消はentered semaphoreで同期済みで、5秒は成功時固定待ちでなく異常時上限。最小検証はexecutor全24名、12表行の拒否型/admission0とfresh結果、順序/並列条件、時間とfixture構築回数の比較。

### Plugin Ticket Component：R、改善候補あり

`ticket_component.rs` 全345行、ticket guest全95行、製品executorのfresh State/Store生成とticket adapterのschema/grant/resource照合を読んだ。正常1群はput/delete/recreate/replay・list/lookup、負例1群は6つの異なる拒否を実WIT経由で検証する。Ownerは決定的代替であり、本番DB/認可競合を証明しない。正常の3receipt/4mutateと6行の「書込前拒否」を維持する。入力1cell、3遷移は意味的に必要、60秒は期限上限で固定待ちではない。

両caseは同じmanifest/bytes/default Limitsで別々にExecutor/Wasmtime compileを準備する。Cargo bytes生成は既OnceLock。**このtarget内だけ、不変なExecutorとそのEngineでcompileしたtoolのpairを1回準備する**候補。Owner/State/receipt/cancellation/InvocationContext/Storeは毎回freshを維持し、成功結果や認可をcacheしない。Engine epoch共有による並列/paused時計への影響は未検証で、この2caseの範囲を越えた共有へ拡張しない。最小検証は両caseの全7scenario、順序逆転/通常並列、Ownerの交差汚染なし、同条件の時間比較。不成立ならbytes/packageの共有だけへ狭める選択肢がある。

### PDK template：R、現範囲で変更不要

`template.rs` 全206行と両starterの実sourceを読んだ。5群はWIT copies、manifest/world/schema、pure build、HTTPS build、guest依存境界。2実Cargoは異なるworld/import契約を守り、各一回である。inert fixtureへ置換すると「配布starterが実Rust→core→Componentとしてbuildできる」を失う。copy対象はtarget/lockを除き、dependency targetは既共有。WIT2file×2template照合は必要な包含、巨大入力/固定sleep/不要反復は認めなかった。新buildは実行していない。変更する場合も実2build・正確なimport/export/invoke・package出力を保持して全5名を確認する必要がある。

### Drive storage：R、現範囲で変更不要

`storage.rs` 全682行と製品Drive open/transaction/mutate/read/search/CAS、blob put/size/readの実装を読んだ。13群はrestart/identity、blob欠落時metadataとpagination、CAS/name競合、cycle/delete-create競合、receipt/restart/replay、delete-recreate、path/size/parent/search境界、fence/purge/workspace、stopped backup、NodeId wire、UTF-8/size破損、同一request並行/empty-only delete、同一bytes/move ABAである。

競合は各2接続/2参加者＋Barrierで、ランダム反復/sleepではない。データは数byte/最小ノード数。16MiB+1だけ大きいが公開 `MAX_FILE_BYTES` 境界の実owner拒否を守り、単なる縮小では同じ保証にならない。MAX_READ_BYTES+1は長さだけで実大ファイルを作っていない。NodeId wireは既にDB不要の純粋テスト。backup/restart/GCは別故障で接続を残す。異なるcaseでDB/receipt/blobを共有すると隔離と永続性を失うため、共有するなら不変schemaの独立コピーに限るが、このtargetで新方式を必要とするほどの不要準備は特定しなかった。

### Drive catalog authority：R、現範囲で変更不要

`catalog_authority.rs` 全347行と `Drive::open_with_managed_workspace_authority` → transaction外側catalog lease → authorize → SQL commit/rollbackの実経路を読んだ。5群は現grant/revocation、missing/別DB/同UUIDコピーの3物理置換、commit/rollback/idle leaseである。同path同UUIDでもinode置換を拒否する行はmissingや別DBで代替できない。5test中leaseの2分岐を合わせ6独立fixtureは異なる状態の準備。seedはworkspace/grant各1、効果folder1、callback拒否前観測と未採用/未再作成は必要。try_lock/hookによる決定的観測で固定待ちなし（backupの1msはretry間隔で、試験の完了推測sleepではない）。catalog再openでstale状態を隠す共有化やmock leaseへの置換は不可。将来変更時の最小確認は全5名・両lease分岐・callback0増加とDB効果/receiptである。

### MR store：P、全体判断は未完

`store.rs:1-177` のfixture/最初のconcurrent_openと、`store/comments.rs`・`query.rs`・`lifecycle.rs`・`integration.rs` の全case（計14）を読んだ。owner fencing、full shapeとSQL CHECKの独立性、phase/readiness分離、rollback/二重review、query cursor/現ownerの保証を確認。lifecycle同shape表をSerdeと実SQLへ二度通すのは異なる外部境界で、重複として消さない。`concurrent_open...` の20反復には新DB/再open費用があるが、Barrierはtransaction前のadmission同期であり、競合windowを常に再現する証明ではない。**20→1の機械的縮小は採らない**。残るstore本体case、migrations/ownership/publicationと関連helperの全体判断が未完で、要否未確定。次に残42caseを読む場合も56全体が閉じるまでPとする。

## 工数・残件・未実行

固定19:52:18Zから意味レビュー終了20:01台まで約10分、正本/現況の確認開始19:51台を含めると約11分。これは登録64名の全体判断＋MR14case部分と製品接続の静的読取りを含む経過時間であり、個別targetの専有工数/CPU時間は測っていない。保存/軽量整合確認・返却時間は別に最終結果へ記す。過去sourceのpass/時間は選択の参考で、新sourceで再実行した検証へ読み替えない。

残134論理suite（P8/U126）、うち今回固定した残1はMR store。7件/約10分を残り全件へ線形外挿しない。このpilotは小targetでも約1,000行＋guest/共有helperを必要とするものがあり、Server/Runtime/Worker等の大targetと非Rustを含む全完了日は未確定。小targetの次の有限読取枠は同じ上限30分で5–10非空targetを目安にできるが、保証された消化率ではない。

次の実装修理を選ぶなら、最初はmigrationの**不変比較先3→1**を推奨する。4候補の中でEngine共有/新DBコピー/製品APIを導入せず最も狭く保証を保てるためで、最大速度効果を立証した順位ではない。低効果なら採用しない。必要なbuild準備・局所反復/負例・独立review・反映は読取とは別費用、今回未許可/未実行である。

新build/test/root/性能測定、製品・テスト変更、cache操作、子/MR/pushは0。検証は141行の排他集計、固定ID/登録数/source hash、差分8行、文書リンク、`git diff --check HEAD`のみ。旧BG snapshotは815d0dbcに保持し、製品差分なし・remote3308不変を確認する。develop取り込みはこのBHと別の後続枠であり、3308への判断をそのまま取り込み後の保証へ付け替えない。
