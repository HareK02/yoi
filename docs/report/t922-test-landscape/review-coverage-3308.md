# T-921 BG：通常論理suiteの効率見直しカバレッジ（2026-12-08）

**BG時点では通常141論理suiteを列挙し、証拠で認定できる全体見直し完了は0、部分7、証拠未確認134となった。** 同sourceの現時点の増分は末尾のBH追補（R7/P8/U126）に示す。これは「実作業が0」でも「全部未着手」でもない。局所改善をsuite全体の完了へ繰り上げない、今回の保守的な証拠カウントである。初回64セルのsnapshotは変更しない。

## 対象・数え方・証拠の回復

- 対象は `3308d05bdeeeb0dc913313c0e163a85ff203c294` / tree `abb44bfed0db5e4b7cc66bfc99c9fe3266d3df76`。main/hare/developと旧completed source branchは同sourceで、変更しない。BGは新専用local branchの文書/集計だけ、MR/pushなし。
- [141対象の機械可読表](inventory/review-coverage-3308.json)の各rowに論理ID、所属、source target、inventory参照、R/P/U、根拠key、残件を保存した。`evidence`に根拠文書・採用ref・一次資料のSHA-256がある。U行のinventory根拠は**所属の証拠であり効率見直しの証拠ではない**。
- Rustは同じCargo test targetを1単位とする。lib/binがともに `yoi/yoi` と表示される2targetをkindで区別する。412shard、再実行、case数を分母へ足さない。doctestは46所有crateを束ねる通常1command、Web/UX/toolも通常command単位。大きさの異なる単位の件数率であり、case率・工数消化率・時間短縮率ではない。
- 同sourceのBC保存inventoryは136binary/8564名/412partition、auditErrors空。build artifactのexecutableと各inventory行を1対1対応した。現46通常manifest、Cargo.lock/root Cargo.toml/.cargo/config.toml/tools/test.tsの保存hash、HEAD/treeを照合した。通常5非Rust commandは現tools/test.tsと保存summaryに一致。新build/list/testを実行していない。
- 現sourceの補助内訳はWeb unit105file、component71file、UX5file、tool2file。これは上記4commandの内側であり別suiteとして加算しない。Rustには登録0のtargetが7あり、空であることを理由に効率見直し完了へ加算しない。
- Rはsuite全体について過大入力・不要反復・固定待機・重複接続・書き方の要否判断を根拠付きで完了したもの。Pは一部case/同型群だけ、Uはその証拠未確認。全件pass・全名列挙・時間測定・設定/cache棄却・共有fixture採用だけでRにしない。S/L/M/Jと改善I/V/R/P、独立MR approvalは別の到達である。

## 排他的集計

| 領域 | N | 全体見直しR | 部分P | 証拠未確認U | R/N |
|---|---:|---:|---:|---:|---:|
| Rust | 136 | 0 | 6 | 130 | 0% |
| doctest | 1 | 0 | 0 | 1 | 0% |
| Web | 2 | 0 | 0 | 2 | 0% |
| UX | 1 | 0 | 0 | 1 | 0% |
| tool | 1 | 0 | 1 | 0 | 0% |
| **通常合計** | **141** | **0** | **7** | **134** | **0/141 = 0%（証拠確認済み完了率）** |

R内訳は変更不要0・修正反映0・要修正残0。ただしR自体が0なので、これは「必要な修正なし」を意味しない。P+Uの**141suiteが全体見直しの残件**で、修正要否は未確定である。部分的な判断まで接続できたのは7/141=4.96%だが、完了率へは足さない。

部分7のうち、**局所縮小の反映を確認したsuiteは5**、負例待機の局所維持判断1、優先保留判断1。少なくとも局所反映に触れた5/141=3.55%は「修正反映を含むsuiteの下限」であり、suite全体の修正完了率ではない。変更不要の全体完了、局所棄却、単なる低優先を区別する。

## 部分7の所在（詳細refは機械可読表）

| 論理suite | 局所の過大/反復/待機と到達 | 採用/判断の根拠 | 全体で残るもの |
|---|---|---|---|
| workspace-server lib（2338名） | transactionの独立template、owner-only seed、Service transport×条件92→72、Journal入力/待機、Chat通知反復 | [transaction](../t921-structure-accounting-20261201.md)、[seed](../t921-seed-matrix-20261201.md)、[Service](../t921-service-transport-factor-20261201.md)、053f0e83/ed2eae3b/6210459d/bb11d093/c6ee2522/0a683769 | 各局所を除くcase群・接続責務/準備の判断。AL製品overlayの高速化だけでは全体を見直し済みにしない |
| worker-runtime lib（893名） | 大archive seed準備、cleanup到達後のtest-local待機、lost-Submit-ACK群 | [archive](../t921-archive-seed-20261201.md)、[cleanup](../t921-runtime-cleanup-wait-20261201.md)、c4d51b1f/fdd3a0b1/bba73898 | Runtime全体の入力/反復/待機。AC製品batchingとテストの書き方の見直しを混同しない |
| standalone lib（202名） | 実Busyと長い実待機を分離、fixtureだけZERO timeout/paused時計へ | [旧採用記録](../test-cost-2026-11.md)、現 `crates/standalone/src/subjektiv/tests.rs:381-424` | 他のJob/Journal/Host準備等の全体判断。旧局所時間を現source性能値へ付け替えない |
| workdir lib（190名） | streamのprefix/Running実観測後gate解放、固定待機を除去。取消の陰性期限は維持 | [R-G06](rust.md)、code2c814f350、現local.rs | 他command/transport/scope/cleanup群の効率判断 |
| plugin-runtime service_component（9名） | 固定guestの6反復compileを1pairへ。異常入力は個別準備、取消後fresh Hostを維持 | [固定Service fixture](rust-service-fixture.md)、codecd0d58bf。現fileは当時から差0 | 全9名passや共有compile改善を全ての書き方/入力判断済みとはしない |
| config-source lib（60名） | 旧全60名0.189秒/最長0.0424秒を踏まえ、parser入力表縮小を初手にしない | [旧source分析](../test-cost-2026-11.md)、現crate sourceは114249f1以後差0 | 低優先判断であり、全体変更不要の完了判定ではない |
| tools/unit（35名、2file） | 実timeout4秒とTERM→KILL2秒の故障/回収負例を根拠なく削らない | [TOOL-X1](build-runner.md)、現 `tools/test.test.ts:1020-1120` | 現35名全体の反復/入力判断。新8名も含み旧27成功で全体完了としない |

上の5局所反映のうちJSONに列挙した採用commitは全て3308の祖先と確認した。Standaloneは既存の採用状態記録と現fixtureへの静的接続を根拠とし、今回新しく採用/実行したものではない。今回の新確認は**141行の対象対応・集計、config-source不変、Service file不変、toolの該当caller→timeout/KILL/回収assertへの静的再接続**で、suite全体の新規効率レビュー完了は0。

Webのfixture追随とcache/worker設定案、UXのowned process回収方針、doctestのinclude/compile_fail/no_run対応、runnerのjobs/分割改善にも既存成果がある。しかし今回要求されたテストの書き方の効率見直しの全体完了や、局所反映5の追加分子にはしない。Uは実際の未着手の断定ではなく、有限照合で十分な根拠を接続できなかった対象である。

## 任意範囲と残件の有限な処理案

通常範囲の未列挙は0。任意Server/Runtime E2Eは現Cargo定義の**10 integration target**を別表へ列挙した（旧snapshotの9を流用しない）。全10の効率見直し根拠は今回U、実binary/実登録名は未取得。lib/exampleや全feature構成を10へ丸めない。全任意browser/manual/live/systemd/feature/platform構成の分母は未列挙で、141へ含めず、全テスト宇宙の0%とは呼ばない。

次の作業案は今回開始していない。見直し100%と修正・効果検証・独立review・反映100%を別に追えるよう、同じ141行に根拠と要否判断を追加する。新しい実行許可gate/順序台帳を作るものではない。

1. **部分7の証拠回復を20分1batch**：既存case群の範囲/残りを明記し、全体Rへ上げられる証拠がある場合だけ上げる。なければP維持、必要対処を未確定のまま隠さない。
2. **Uの小target/空target119を最大20targetずつ6batch**：現在Rustの非空72名以下114からPの2を除く112＋空7。最初の30分は10targetを上限に、case群ごとの書き方/必要な接続/入力境界を読むpilotとし、新R数と未完数を必ず返す。既存証拠の所属を付ける速度と意味レビュー完了の速度を分ける。
3. **大Rust U11とdoc/Web/UX U4は別batch**：Worker1593名等を小target1個と同工数にはしない。主担当module単位で有限に読んでも、全case群が閉じるまで論理suiteはPのまま。Server/Runtime等のPも同じ原則。過大な箇所が確定したら、要求を変えずに修理/対照/負例を有限化して別実行枠へ戻す。

**所要見通しは読取と修理を分ける。** 今回は約11分で141行の所属・既存根拠の一次対応まで到達したが、新しい全体Rは0なので、この速度から全意味レビューの完了日を計算できない。小target119の読取は10–20target/30分というpilot前の仮予算なら約3–6時間で、保証された消化率ではない。部分7・大Rust11・非Rust4はこの見積に含めず、最初のpilot実績で補正する。これは全体を3–6時間で完了すると約束する数字ではない。

修理以後はさらに別費用になる。既知の通常unit準備だけでもBC1167秒/AL1234秒、局所ABAB・故障負例と通常root約745–953秒の旧実績がある。同じ準備を利用できる範囲で再利用できるが、未知の修正数・再build数は今回確定していない。根拠のない全完了日や、141件を同工数とした日程は出さない。次のpilotを時限返却して実際のR増分を得ることが、残件を見えないまま追わないための次の計測点になる。

## BH追補：非空8target固定の意味レビューpilot

**現時点の同じ141行はR7/P8/U126、全体見直し率7/141＝4.96%となった（BG比R+7/P+1/U−8）。** R7の内訳は現範囲で変更不要3、静的改善候補を残す4、今回の修正反映0。修理・速度効果の完了率ではない。上のBG集計は比較点 `815d0dbc` の歴史snapshotとして残し、[BHのcase群・helper・保証・必要検証](efficiency-pilot-bh-3308.md)と[更新141行](inventory/review-coverage-3308.json)を追補する。

| 領域 | N | R | P | U |
|---|---:|---:|---:|---:|
| Rust | 136 | 7 | 7 | 122 |
| doctest | 1 | 0 | 0 | 1 |
| Web | 2 | 0 | 0 | 2 |
| UX | 1 | 0 | 0 | 1 |
| tool | 1 | 0 | 1 | 0 |
| **合計** | **141** | **7** | **8** | **126** |

固定した非空8はMR store、Ticket migration/posts、Plugin executor/ticket_component、PDK template、Drive storage/catalog_authority。7target全64登録名の意味レビューを終了し、MR storeは14/56caseとfixtureの部分に留めてPとした。空targetを加算せず、既P7はPを維持。全体レビュー残は134。具体的縮小候補は不変fresh比較schema3→1、schema verifier専用fixture、同6種Component生成12→6、同一Engine/compiled pair2→1。すべて静的候補で新実行・製品/テスト変更なし。詳細の保証を削らず、改善の実装/比較/採用は別の有限枠で選ぶ。

## この集計の検証と未実行

集計driverは同Workdir `target/t921-bg-20261208/aggregate.cjs`、結果は同directoryのcounts.json。実行は保存JSON/現設定の読取とGit祖先/差分照合だけ。JSONの141論理IDの重複0、R/P/U排他・領域合計・各artifact対応・設定hashを検査し、文書リンクとdiff-checkを確認した。新build/test/root/性能測定・製品/テスト変更・cache操作・子spawn・MR/push・Ticket case/handling変更は0。旧rawはWorkdir限定で、任意cloneからの可読を約束しない。
