# T-921 #241：小規模な未確認18対象の効率判断

**11対象（選択名51）を U → R、選択名0の7対象は U のまま。** [旧表](inventory/review-coverage-fc9a1488a.json)の `rows[].n` にこの差分だけを適用すると R/P/U は 93/9/43 → **104/9/32**。[Rの基準](review-coverage-fc9a1488a.md)は対象全体の検出責務と準備・入力・待機・重複を評価できたこと。成功や保証の十分性を意味しない。

`1a0eb9c70` の本文・補助処理を選択名と照合した。対象18クレートと `resources/profiles` は旧判断基点 BI `5e4b4510b` から差分なし。以下の履歴は試験に関わる変更、0件では `src/lib.rs` の最終変更。場所は `crates/<ディレクトリ>/src/` 以下、ファイル省略時は `lib.rs`。

時間は[保存済みの通常実行 B1/B2](build-runner.md)（`4a5e93641`、2026-12-16 UTC 09:25:01 / 09:36:18、Linux、準備済み、各16並列）。判定版との差は報告2文書のみ。`target/normal-tests/` の各 `inventory.json` で旧表の `binaryIndex`・対象名と旧06:40実行の選択名を照合し、`summary.json` の `inventoryRef` で各1 shard の `seconds` を取得。単位は **ms、起動込み、列挙・外側build別**。個別処理の時間でも全体短縮量でもない。新規実行・候補の効果測定なし。

## U → R

| n・対象（選択名数） | B1 / B2 | 履歴・検出する故障と処置 |
|---|---:|---|
| 66 `mcp` (5) | 184.5 / 185.7 | `stdio/deadline_tests.rs:69–` は `11dd53f73` で3件を仮想時計化。制御writerでロック前の未送信、書込・flush中断時の閉鎖、送信後の再送・遅着混入を期限と取消で分ける。`520a898bd` の256 KiB応答IDによる実pipe詰まりと `stdio.rs:1830`（`a77453338`）の停止取消後の同一PID回収は別。**実子を維持**。TERM無視・強制終了・`ECHILD` を確認するため、待ちを一律に削らない。 |
| 69 `session-metrics` (5) | 128.1 / 119.4 | `:260–`（`70c4f1930`）はJSON往復・省略、別domainと不正値の除外。**負例補強が先**。別domainの値も `Metric` に復号不能で、domain条件の消失を検出できない。有効な値を置く。`f40714efc` の `FsStore` 1個・前後2区間・3記録は同時刻の順序、系譜、通常投影への非露出、明示JSONLと再openの一致を分担し、維持。 |
| 78 `api-macros` (3) | 46.6 / 49.1 | `237ab0e59` の `axum.rs:192` と `reqwest.rs:781` は不正ヘッダの未挿入と304の残存本文拒否・値非露出をメモリ内で確認。`31b3a8786` の `reqwest.rs:760` は期限解除・cloneと再指定の2経路。通信・実待機なし。**低優先候補**：独立builderを保ち、後者に前者の内部Clientをcloneして渡せば既定Client構築を1回減らせる。 |
| 87 `merge-request` (1) | 901.8 / 2235.3 | `bdf1864d3` の `migration_tests.rs:26–`。実SQLiteで `migrate_with` → `next_step` の非冪等DDL・転記後に版更新を失敗させ、schema・元行・receiptの巻戻し、再openで再試行、再々openで非再適用と削除拒否を確認。**比較優先**：`migrate` 後のMR挿入・保護trigger解除・receipt投入・復元を一取引にまとめ、失敗注入前に確定する案。3接続は削らない。ばらつきの原因は未分離。 |
| 109 `session-analytics` (12) | 6.7 / 5.1 | `:1680–`。`c1809b37b` の再読と変更・圧縮相関、失敗とturn、Bash分類、大入力・切詰め・不正行に `963db29d9` が応答単位の集計、同一ファイル編集・連続・中断・編集なしを追加。`write_fixture` の一時JSONLを毎回 `analyze_session` で読むが、系列結合は行位置・集計を変える。Bashは文字列のみ。8 KiB・201行の境界入力も**維持**。 |
| 112 `agen-macros` (5) | 11.8 / 16.5 | `d69c36728`、`:391–`。小さな `parse_quote!` → `expand_tool_registry` で引数、tool重複、description不正・重複の診断と正常な生成パスを分離。内部compileなし。**判定補強が先**：`:460` の `serde` 部分一致は `serde_json` でも成立するため、パス要素で区別する。 |
| 113 `config-schema-derive` (2) | 8.3 / 4.5 | `9e0dde575`、`:189–`。`expand` に非対応のserde形7種を個別入力し、黙って欠落せず拒否するか確認。正常1型でDecodal・renameとalias・Option・default非生成を見る。先頭の拒否で他の形を隠さないよう**維持**。外部生成なし。 |
| 120 `plugin-pdk` (4) | 13.6 / 12.7 | `06287aca4` → `2d195f405`、`:296–`。`context` と `run_json_tool` で構造化出力の分離、不正設定・型・余分な項目でhandler未実行、業務エラーとUTF-8切詰めを確認。入出力・設定の64 KiB超過は引用符のエスケープと多バイトで長さが異なる。**境界量を維持**。guest起動なし。 |
| 124 `builtin-source` (1) | 6.0 / 3.8 | `761de69e1`、`:214–`。埋込資源から実snapshotを一度作り、ticket-worker → default → base の辺と到達集合・各sourceの存在を照合。**維持**。3件だけの模造入力では余分な到達先を拾えない。Runtime起動なし。 |
| 125 `lint-common` (8) | 5.8 / 4.3 | `frontmatter.rs:58`（`cf822dbc5`）は通常・空本文と開始／終端欠落の別エラー。`slug.rs:110`（`f2e47629d`）は正常・不正表、最大長と超過、serde。短い同一文字列でも述語と `Slug::parse` の一致を検査するので**維持**。ファイル不要。 |
| 127 `project-record` (5) | 6.3 / 6.3 | `4203988d7`、`:131–`。固定幅・復号・辞書順・不正値に加え、`allocate_record_id` にクロージャを渡し1衝突で1 ms繰上げ、全衝突で上限エラー。実時計待ちなし。**判定補強が先**：上限1000回を縮めず、返却値の `attempts` だけでなく実呼出数も数える。 |

## U 継続：選択名0

`tools/test.ts:80–86` は0名でも1 shard を返す。両回とも列挙結果は空、実行ログも0件。下表は起動を伴う実行時間で、外部試験の時間ではない。**起動省略は採らない**。単独harnessのcompile・リンク費と省略時の検出差は未評価で、別IDの保証を移せない。

| n・対象 | B1 / B2 | 入口履歴・別の検出担当（旧表のn） |
|---|---:|---|
| 130 `content-history-adapters` | 4.5 / 3.8 | `223aa125d`：固定rootと設定復元時の過不足は102 `contracts`。 |
| 131 `content-history-store` | 4.7 / 6.2 | `29cb24a87`：再open・古いhead・一括rollbackは107 `transactions`。 |
| 132 `feature-permissions` | 4.8 / 8.7 | `2998f53de`：wire・権限解決・保存TSとの照合は93・99・114。 |
| 133 `content-history` | 6.0 / 6.1 | `223aa125d`：固定ベクトル・切詰め拒否は116 `contracts`。 |
| 134 `error-contract` | 4.1 / 5.2 | `c22233220`：108 `contracts` が `src/test_support.rs` を直接取り込み、可視性と投影を検査。 |
| 135 `job` | 4.0 / 4.3 | `eeea282f1`：入力同一性・未知項目拒否・状態往復は73 `contract`。 |
| 136 `api-macros-impl` | 3.3 / 3.3 | `31b3a8786`：proc-macroの不正宣言診断と展開後の型接続は利用側100・129。 |
