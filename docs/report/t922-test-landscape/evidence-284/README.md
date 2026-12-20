# #284–285 索引・再計算・計測の再現

[通常走と機能表](../followup-284.md) · [3代表の内部段階と判断](../followup-285.md)

## 生ログに依存せず数字を辿る

- [suites.tsv](suites.tsv)：全588タスクの番号、suite名、各走内の相対開始・終了・経過。B・B-reverse は無計装、D は #284 の時計診断。区間は結果書込み時刻と経過からの**推定**で、実dispatch時刻ではない。最後の列はDのlibtest suite時計、`-` は非Rust。docの経過はCargo準備を除く。
- [server-cases.tsv](server-cases.tsv)：Serverの2,451名すべて。`id` で分割、`line` で元のD stdout終端行、`name` でソースのケースに対応。`ignored` の時計は空欄。ケース名・状態・経過だけを抽出。[other-examples.tsv](other-examples.tsv) は報告中のServer外代表のみ。
- [classify.cjs](classify.cjs)：モジュール／ケース名のトークンに順序を定め、特記の契約は上書きで主分類を1件1群にする。複数トークン命中は別に数える。テストの責務分類であって関数別プロファイルではない。[classification-audit.tsv](classification-audit.tsv) は #285 でソースのassertを確認した旧未分類上位17件だけの上書き。`id:line` から同じケースに結合し、#284表とは別に集計する。
- [stage-cases.tsv](stage-cases.tsv) / [stages.tsv](stages.tsv)：#285 の別走。`id` とケース名で同じ分割へ辿れるが、ケース時計はDでない。markerはケース内の単調時計（ns）。Serviceは同一ケースの9行を `matrix` (=Remoteか) と `boundary` で区切る。Ticketは `subject_begin→subject_ready` が2回。

```sh
node docs/report/t922-test-landscape/evidence-284/recalculate.cjs
# 例：DのServer第187分割に対応するB/reverse/Dの区間と各ケース
D=docs/report/t922-test-landscape/evidence-284
awk -F '\t' '$1==191' "$D/suites.tsv" "$D/server-cases.tsv"
```

DのServer分割残差は `D_seconds − sum(D_case_seconds)`、うち libtest内は `D_libtest_seconds − sum(D_case_seconds)`。未分類も時計和に入れる。3代表の残差は `#285 case_seconds − Σ(同一境界内の連続marker差)`。合計してから丸める。異なる走の値を引いて計装費としない。表と計算は標準出力・命令行・個々の履歴原文を含まない。

## 一次証拠への照合キー

`inventory.json`・`summary.json` と `<id>-*.result.json/stdout/stderr` は、採取側の通常runner出力ディレクトリ `target/normal-tests/<run id>/` にある。以下はログの出力IDであり、共有表・再計算にはログへのアクセスを要しない。

|記録|実測source / tree|run id (UTC)|
|---|---|---|
|B|`b5c451f0958e31f22eaed0cce8ab4e3c22a07e88` / `6b3f07a4f6ac0f27e279d0b097ba6d9f24d6ee3f`|`2026-12-17T23-23-31.233Z-9788e1d3-964c-4f71-9b71-0b450eb274af`|
|B-reverse|Bと同じ|`2026-12-17T23-33-07.990Z-2be3ed13-06a2-4148-81e8-ffa72851b122`|
|D / #284|`05b8b29180f3f7c57c3711e9358129cf06f31149` / `fc031725b7dbcd3e923a0c5c40b563623c472d12`、runner複製のみ|`2026-12-18T00-18-06.925Z-0a193baa-54a2-436f-a40d-226a1e6cb797`|
|#285|`91f4f5fea4fa7e60f6fee82c3f9ad886324e9988` / `836d44ce5e69e791e48ad30943540cf5684ebcc2` に [3ケースの時計差分](stages.diff) と同じrunner複製|`2026-12-18T00-47-30.699Z-c7763c74-2bf4-4400-a006-ed30c1d3d7ed`|

#285のmarkerは `133/191/260-*.stderr` の `P285` 行、ケース総秒は同じ分割の `.stdout` のJSON終端行。全3+1走のinventoryは列挙所要秒を除いて一致し、全結果に分割・コマンドおよび選択名と終端状態の一致を確認。B/B-reverse→05b8b2918は報告Markdown3件のみ、05b8b2918→本採用候補は `docs/report/t922-test-landscape/` のみ。Cargo/deno定義、runner、feature、lockfile、fixture・製品コード、生成元、rustdoc include、通常テスト入力は変更なし。通常成績の再利用はこの等価範囲のみで、診断と作業完了時の別成績には付け替えない。

## 実行の再現（履歴の再計算とは別）

Linux x86_64、rustc 1.99.1、Deno 2.9.8、NodeとGit、通常runnerの同じ依存・コマンドが使えること。Cargo/Deno依存は事前に用意（offline / cached-only）。最初から別の検証checkoutで行い、作業中・稼働中のcheckoutには上書きしない。以下は**この資料のあるリポジトリのルート**から。warmの所要と本体は別に記録する。

```sh
set -eu
src=$(git rev-parse --show-toplevel)
evidence="$src/docs/report/t922-test-landscape/evidence-284"
isolation=$(mktemp -d)
git worktree add --detach "$isolation/checkout" 05b8b29180f3f7c57c3711e9358129cf06f31149
cd "$isolation/checkout"
# #285 を再現する時だけ次の1行を実行。#284 は適用しない。
# git apply --check --unidiff-zero "$evidence/stages.diff" && git apply --unidiff-zero "$evidence/stages.diff"
export RUSTC_WRAPPER='' CARGO_INCREMENTAL=0 CARGO_BUILD_JOBS=8
export CARGO_PROFILE_TEST_DEBUG=0 CARGO_PROFILE_TEST_STRIP=symbols CARGO_PROFILE_DEV_DEBUG=0 CARGO_NET_OFFLINE=true
mkdir -p "$PWD/target/t"
export TMPDIR="$PWD/target/t"
node "$evidence/make-runner.cjs"
test ! -e tools/warm-doc-p284.ts
cp "$evidence/warm-doc.ts" tools/warm-doc-p284.ts
trap 'rm -f tools/test-p284.ts tools/warm-doc-p284.ts' EXIT
time env -u LD_LIBRARY_PATH cargo test --workspace --exclude yoi-e2e --no-run --message-format=json > "$isolation/build.jsonl"
# doc準備をwarmにしてから測る場合。#285実測では以前のdoc cacheを使用。
time env -u LD_LIBRARY_PATH deno run --cached-only --allow-read --allow-write=target --allow-run --allow-env --allow-sys=uid tools/warm-doc-p284.ts
# #284/#285の計装別走：通常runnerの選択・並列・timeoutを保つ
(time env -u LD_LIBRARY_PATH deno run --cached-only --allow-read --allow-write=target --allow-run --allow-env --allow-sys=uid tools/test-p284.ts --jobs 16) > "$isolation/diag.log" 2>&1
# 通常を測る場合は stage 差分を適用しない別checkoutで、同じ準備の後：
# env -u LD_LIBRARY_PATH deno task test --jobs 16
```

`$isolation/checkout/target/normal-tests/` に新規runの結果。標準の `tools/test.ts` と `deno task test` は変更しない。履歴のキャッシュ・並走負荷は移植できず、元の秒数を期待値にしない。診断用bootstrapは子へ継承され得る。別sourceに差分を流用せず、確認後は実験checkoutのみを整理する。
