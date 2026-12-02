# T-921 Serviceのtransport×条件反復を縮めた局所結果（2026-12-01）

## 成果と比較範囲

**別々のprotected ownerを併合せず、共有する本番認可経路のtransport×条件の直積だけを因子化し、固定heavy4case群で平均34.352892秒の局所短縮を得た。** これは全体wallの短縮率でも6748.698case秒の説明完了でもない。BのF04/F54 fixture追随とは別の変更である。比較基点はB反映済み `1d12173f129d11d21ff3edaf26049855b5c6e6d4` / tree `03b6ea552304b2acc277ff4b9c4dcc42f22d0177`。そのService matrixは旧 `ed2eae3b` と同一。変更は `server_plugin_service_runtime_tests.rs` 内のprivate試験のみで、実行sourceは `A-final.patch` と各closureのsource hashで識別する。新規依存、features、lockfile、生成物、製品処理、migration、共通fixture、runner並列数/束幅/timeoutを変えない。

| 非診断・固定4名・libtest1 | command wall秒 | 結果 |
| --- | ---: | --- |
| A1（56 fresh rows） | 110.073033304 | 4P/0F/0I |
| B1（36 fresh rows） | 79.845667193 | 4P/0F/0I |
| A2（同A） | 111.707111022 | 4P/0F/0I |
| B2（同B） | 73.228693380 | 4P/0F/0I |

平均110.890072163→76.537180286秒、差34.352891876秒/30.979231%。各側n=2でBにも6.617秒の幅があり、等負荷や将来同率を保証しない。4名は `service_{consume_revoked,body_released,delegation_source_replaced,feature_disabled}_in_queue_*` の実登録名を `A-fixed-group.json` に固定した。各processは同じ4exact filters、同じ順序、通常の隔離とwarm外側cache、diagnosticなし。個々の4case秒は分離していない。4invocation上限を使い切り、比較を追加しない。性能比較後の通常artifact復元確認1caseは検証であり第5trialではない。

## 故障責務と削減した反復

**署名の接続と条件の意味を分担し、7種類の実結線gateをすべて保持する。** source challengeは `target/t921-dominant-20261201/A-map/REPORT.md` §6。Remoteは実loopback HTTP/生成clientで署名/contextを抽出し、Embeddedも実署名/検証を経て、どちらも `execute_with_transport` → Service/Data本番ownerへ入る。その後のcurrent binding/policy/body/lineage ownerにtransport別の分岐はない。同じDTOだから同じ境界とは扱わない。今後別の認可状態/経路がtransport別に導入された場合は、この分担を再評価する。

| 条件 | Embedded | Remote | fresh fixture数 |
| --- | --- | --- | ---: |
| Unchanged / same-key ABA | それぞれ全7gate | それぞれ全7gate | 14+14 |
| consume失効 / body解放 / delegation source置換 / Feature無効 | それぞれ全7gate | それぞれdisclose・mutate | 4×9 |
| key rotation / same-key reactivation | 従来どおりdisclose・mutate | 従来どおりdisclose・mutate | 4+4 |
| 合計 | 46 | 26 | **92→72** |

削減は4非trust条件×Remoteの5gate（acquire/poll/complete/consumer/data）=20 schedules。全8case・7gate・8条件を保持する。各残存rowは独立したfresh DB/plan/consumer/sourceで、実際の待機点へ到達してから実正本を変更する。共有mutable fixture、失効後の早期拒否を後段試験とする回避、成功cacheはない。

- acquireは現在のconsumeがなければconsumerを作らない。pollは後のdisclose拒否だけで済ませず、**invocation staging0**を確認する。discloseはstaging後の別executor/current read ownerである。
- completeは古い認可でcursor/ackを進めない。consumerとData readは別待機点、Data mutateはさらに別のwrite permission/CAS/receipt owner。negativeではcursor/last_ack/HTTP・Data receipt/cell/peer接続の不発生を維持する。
- 正例は全gateを両署名transportから通す。trust変更は古いbinding拒否に加え、現在bindingで同じ操作を再署名して成功し、mutateの1cell/1receiptを確認する。rotation/reactivationの既存範囲を縮めない。
- 純粋なSet/Feature/凍結grant/parent ceilingの判断表は `feature-permissions/tests/resolution.rs` が所有する。実current body/legacy lineage/現在policy/独立接続再読取りは既存subject authorization・authority storage試験が所有し、Serviceへの実結線は残したmatrixが所有する。署名/本文改ざん/失効/foreign WorkspaceとHTTP公開エラーも実router側のownerを別に確認した。

## consumer oracleの補強と実際の故障注入

**既存92rowにもあった「consumer check欠落を後段DataのDeniedが隠す」弱点を補強した。** 既存observerでconsumerの独立待機後に権限を変えたnegativeでは、後段Data ownerまで進んでいないことも確認する。単なるDTO一致や最終Deniedだけを各owner検出の根拠にしない。

一時faultは製品 `check_consumer` の本来wait後の現在認可をwait前へ移し、その古いadmissionを返すTOCTOUにした。実署名/実store変更/本番Data拒否はそのまま。consume失効のexact1caseは9.947752秒/exit101で**新しい `stale consumer escaped into the independent Data owner` assertion**が実際に失敗した。期待した故障検出であって通常passや製品の新規失敗ではない。faultのpatch/closure/binary/rawを保存し、製品sourceをpreimageとbyte一致に復元した。復元後の通常workspace build成功と、同negative1case14.451164秒/1Pも確認した。faultもclockも最終sourceには入らない。

## 実行した検証と再利用

**69 normal passing invocations/56名はbaselineとcandidateを区別する。** 内訳はABABのbaseline8P + candidate8P、残るService18名とbinding4/auth proof1のcandidate23P、変更されない下位owner29P（10 Server名+pure resolution全19名）、復元通常artifact1P。下位29Pは比較基点の保存binaryで今回新実行し、同source/依存/profileのためcandidateへ再利用した。B修復の15Pはここへ混ぜない。通常F/I/timeout/cancelは0、一時fault1Fを別記した。

- Serviceの全22登録名はcandidateのheavy4名の比較証拠を再利用し、残る18名を新実行して照合した。全22を一つのprocessで再実行したのではない。実Ticket commit→outbox→HostReady→Component→署名owner→read/Data/HTTPS→ack、Complete応答喪失/restore、Release応答喪失/回収、lifecycle proof/再開、artifact/Ticket revoke、plan unavailable、子だけのexpiry、deleted Ticketまで保持した。残る23名のdriver wall215.355206秒、下位29Pのdriver wall41.246834秒。各case180秒上限。
- `cargo check` 5.362559秒、`cargo fmt --all -- --check` 6.190894秒、命名検査0.286208秒、diff-check pass。Server全2291登録名は基点/candidateで一致（Bで増えた1名を含む）、skip/ignore/登録case削除なし。matrix内scheduleの削減と登録名保持を混同しない。
- `cargo test --workspace --exclude yoi-e2e --no-run --message-format=json` はcandidate128.317039秒、fault147.476312秒、通常復元151.441274秒、各exit0。合計427.234625秒は準備/検証費でありABAB実行短縮へ混ぜない。基点はBの既存通常buildを再利用しA用の再build0。最初のcandidate準備費だけなら局所差の約3.74群反復分だが、これは同条件が続く仮定の費用換算で、全体runnerやclean buildの改善ではない。fault/復元を含む実費も上記のとおり示す。
- candidate Server binary SHA `b79199397184db251511a64f5158b8d2c24dc77fdc6337c337ea8ccf49ee5b34`、通常復元 `45d25e9eb3ffb207d70365c20ab5a01471c7edb4805fadb809fd290628de43cc`。両者は同Rust patch/source hashes/profile/features/環境だが**binary byteは異なり原因未分類**。同binaryと偽らず、復元前証拠は同source closureとして再利用し、復元後の該当negativeを新実行した。最終通常artifactは復元側である。
- Linux x86_64/rustc1.99.1/Deno2.9.8、既存Server opt1/features[]/assertions+overflow/line-tables-onlyを維持。外側sccache/KACHE継承、実caseは現行 `tools/test.ts` の `prepareTestIsolation/execute` によりHOME/Git/temp隔離・wrapper無効。ABAB各trialで外部compiler観測0、shared/reparented0、terminal survivors空。疎なsampleは等負荷/全host過程/peakRSSの証明ではない。

## 診断の説明限界と残件

**診断は改善量の因果配賦ではない。** 旧残差map/14rowの包絡を再利用し、少数の追加clockで通常比較とは別に1case53.178761秒/1Pを実行した。準備build250.954731秒。6524span/14row/662DBjob、同一clockのrow内unionでactual-through-drop37.081974秒、submit-hold合計0.008006秒、lifetime Drop0.000051秒。actualには認可/SQLite/observer待機/cleanupを含み純SQLではない。registry等はactual/requestへ内包され、加算しない。全非row観測union37.984852秒、row53.146192秒との差15.161340秒も未分類。これを全ケース/6748.698case秒へ外挿しない。Mandatory current readsを「無駄」とせず、明確な不要待機支配とも断定しなかった。構造上重複する仕事量を減らす候補を選び、その効果は上の通常ABABだけで評価した。

全command/result/source/dirty snapshot/env/monitor/rawのindexは同Workdir `target/t921-dominant-20261201/A-validation.json`（SHA256 `bbe7eae8982081a23de78a403361b2d17c59b7ac0bc4c4e08a7af36a160316ff`、289file hashes）。`summarize-A.cjs` はexit0で照合した。最初のoffline照合はdriver保存patchの末尾改行trimを考慮せずexit1、trim仕様へ訂正後に成功し、製品試験は繰り返していない。rawはこのWorkdirでアクセス可能であり任意cloneでの可用性を約束しない。

**追加root0。標準 `deno task test` / Server・Runtime・standalone・Worker全crate / 明示E2E / ignored body / UIは未実行。** 有限scope/5400秒・15:47:50Z期限/root禁止のためであり、全体検証の代替成功ではない。旧48nonzero suites/54failed cases/unknown signatures・全時間説明と最終全体受入は未達。scope外製品修理、T924/T925、次実験、close/cleanupは開始していない。独立reviewと保存publicationはこの報告自体とは別のMR証拠で判断する。
