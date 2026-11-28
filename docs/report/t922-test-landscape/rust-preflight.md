# T921 区間A: Rust build→list の読取preflight（未実行）

## 対象と到達範囲

指定source `252410eae17bfa165d0710492da0adac6a7d0f24` / tree `6018d16e1f48d5c088bcd1ee8c9e2da07b30be93` の読取に基づく単発実行案である。主Coderは開始時と記録前のGitでHEAD/tree一致を確認した。compile、metadata、binary列挙、driverの実行、性能測定は**全て未実行**。codeblockだけは主Coderが一時fileへ抽出しDeno typecheckを行った（末尾参照）。

親からの新環境観測はRust 1.99.1 / Cargo 1.99.0 / Deno 2.9.8、24 CPU / 約62 GiB、`RUSTC_WRAPPER`=sccache 0.19.0。これは親の観測であり、driverの実行環境・cache hit・build成功を示さない。将来の測定ではその時点の値を保存し直す。

適用した規則は `AGENTS.md:9,14,17–18,22–29`、`docs/README.md:9,19,23–25`、`docs/development/validation.md:5–7,29–33`、`docs/development/work-items.md:21–29`、`docs/development/dogfooding.md:3,15–17`、`docs/principle/authority-and-history.md:9–17,37–43`。既存の [README](README.md)、[rust](rust.md)、[build-runner](build-runner.md)、[evidence](evidence.md) は履歴として読み、変更しない。本案は新runner・新gate・新インフラではなく、既存exportを使う未実行の調査用codeblockである。

- [ ] RUST-X1: 未完。build JSON、現binary/hash/cwd、全名・ignored、静的宣言との差分は未取得。
- [ ] BUILD-X1: 未完。effective実環境、compile/link内訳、cache hit/cold/warm、負荷付き時間は未測定。
- RUST-L/M、BUILD-L/M、RUNNER-X1、DOC等の既存チェックも変更しない。build/list成功だけでも通常test本文・doctest・内部build成功にはならない。

## effective条件: sourceから確定する部分と実測待ち

| 条件 | 読取で確定した契約 | 今回の不明・保存すべき値 |
|---|---|---|
| 選択/features | `tools/test.ts:622–664` は `cargo test --workspace --exclude yoi-e2e --no-run --message-format=json`。`--all-features` / `--no-default-features` / `--features` / target指定なし。resolver=2（`Cargo.toml:1–2`）、通常default featureと依存featureのunificationをCargoへ委ねる | package数/静的target数をbinary数にしない。build JSONの各artifactの `features`, `profile`, `target`, `package_id`, `fresh`, `executable` を丸ごと保持。metadata `--no-deps` だけではeffective全feature graphは得られない |
| profile | profile指定なしのCargo test。root `Cargo.toml:106–131`: dev debug=line-tables-only、dev package `*` debug=false、test packageのSQLite=opt2、Server=opt1、sha2:0.11.0/decodal/serde_json=opt2。通常testのassert/overflowを無効にする指定なし | 環境の `CARGO_PROFILE_*` / flags / 外部Cargo設定のoverrideは未確認。特殊opt0・leaf LLD・RUSTC_BOOTSTRAPを追加しない。JSON profileとcheckout内設定hashだけではlink wallや全effective設定を確定できない |
| 外側build isolation | `prepareTestIsolation` (`tools/test.ts:527–619`) → `rustBuildCommand.compilerCache="inherit"` → `execute`。HOME/RUSTC_WRAPPER/RUSTC_WORKSPACE_WRAPPER/SCCACHE_DISABLEは呼出元値（未設定も含む）を戻す。YOI/Git/proxy/TMPは子用に隔離、CARGO_HOME/RUSTUP_HOMEは元値または元HOME配下 | `execute:320–324` の `process.env + task.env` が実子環境。build用wrapped commandとlist用wrapped commandを別々に保存。外部設定の存在/内容/hashはこのdriverから取得しない |
| list isolation | artifactを `rustTestCommands` でexecutable重複除去し、package manifestのdirectoryをcwd、`CARGO_MANIFEST_DIR=cwd`。compile継承なしなのでHOMEは隔離先、wrappers空、SCCACHE_DISABLE=1 | `--list` と `--ignored --list` だけを実行。listもbinaryを起動するが、libtest本文/shard実行はしない。custom harnessの副作用非存在までは保証しない |
| repo cache | `.cargo/config.toml:1–9` はbuild.rustc-wrapper=kache、forceしたKACHE_CONFIG/HOST_CONFIG/CACHE_DIR/RUNTIME_DIR（checkout-local）。`tools/kache.toml:1–21` はlocal-only/1GiB/GC・recovery・clean・seed・share・scheduler等off | 親のsccache観測とrepo kache指定は別。`RUSTC_WRAPPER` がrepo wrapperより優先し得る。hit率・daemon・cache前後・cold/warmは未測定。共有cacheを掃除しない |
| jobs/flags/linker/toolchain | driverのdiscovery jobs=1。これはCargo build jobsではない。通常buildはjobsを追加しない | 関連envの非秘密allowlist、tool version、checkout内4設定とdriverのhashを保存。未設定はnull。Cargo home/checkout祖先/`/.cargo`等の外部設定は不明のまま、別途明示的に許可された範囲でのみ確認する |
| timing/負荷 | build timeout=1,800,000ms、list各180,000ms (`tools/test.ts:9–12,119–133`)。`execute` はlive stdout/stderr/resultを保存、TERM→1秒→KILL、close/drain5秒 | build/list/ignored-list＋再hash/全体wallを区別。fresh artifactもcache hit率ではない。CPU/RSS/I/O/同host負荷、内部build、compile/link個別時間はこの案の対象外で未分類 |

## T898: 宣言・実装・source統合・実公開・配置を分ける

**1800秒等を一度完走できる正規経路の利用可能証拠は本読取にはない。** 次の層を一つの「導入済み」へまとめない。

| 層 | このsource内で読めた証拠 | 限界 |
|---|---|---|
| T898を指す既存記録 | `README.md:58` は「T-898の600秒超経路は配置済みと仮定せず」。`build-runner.md:51` は配置/利用可能性を別確認、`evidence.md:28` は利用可能と仮定しない | T898の統合commit・review・稼働binary・公開schema・配置完了を特定していない。読取探索したdocsと実装に、T898由来と同定できる新公開toolの宣言/配置証拠は見つからなかった。別branchや別Ticketの状態まで不存在とは断定しない |
| provider DTO宣言 | `crates/workdir/src/operation.rs:10–35,39–47` のCommandRequest/CommandOutputRequest、`crates/workdir/src/http.rs:107–124,142–159` のCommandStart/Status/Output/Cancel | 内部/provider操作の宣言であり、モデルへstart/observe/cancel toolが公開されている証拠ではない。T898実装との同定もできない |
| provider実装 | `crates/workdir/src/local/command_transport.rs:172–219,377–415,586` はrequest timeoutを使う実行・回収処理 | Local内部が長いtimeoutを表現できても、呼出元toolやtransportの上限を消さない。私的APIを直接呼ぶ経路案にはしない |
| Bash公開実装 | `crates/tools/src/bash.rs:24–40,148–175` はcommand/cwd/timeout等を受け、default120/max600秒へclampしてstart。`crates/worker/src/feature/builtin/bash.rs:29–50,63–99,203–238` の公開operationは同期の `run`、compatibility toolはBash | command-session start/observe/cancelを別々に呼べる公開面ではない。`timeout=1800`を渡してもこのsourceでは600秒。内側BUILD_TIMEOUT_MS=1800000だけでは外側停止を避けられない |
| External境界 | `crates/workdir/src/external.rs:47,283–287` はtimeout 1..600秒を検証 | Bashだけ変更してもこのtransportを通る1800秒requestは通らない。現attachmentのprovider/稼働版は未観測 |
| 現公開toolの観測 | 親の確認ではfunctions.Bashは同期command/timeoutのみ、command-session start/observe/cancel系は未公開 | source内コード≠稼働Runtime/Server/CLIの版≠現公開schema≠grant≠配置済み。これは今回の観測であり製品の一般禁止ではない |
| 1800秒完走の配置 | 稼働artifact hash/version、現公開schemaの長時間操作、transport対応、現grant、正規経路のterminal/cancel保持を結ぶ証拠なし | Subject/運用側が既存の正規経路・権限・有限時間/資源/回収を確認して一回のbuild枠を選ぶ。source統合だけを配置完了にしない |

`docs/report/2026-11-24-workdir-command-oom-isolation.md:9,21–45,49–68` もsource実装と運用配置を分けているが、T879の履歴であってT898の1800秒経路の証明ではない。source統合の肯定には対象commit/祖先の証拠が別途必要で、今回は取得していない。私的HTTP、内部provider操作直呼出し、background process、nohup/tmux/setsidへの逃がし、短いtimeoutでの反復buildを代替案にしない。

## 未実行の単発driver案

**以下はdriverとして未実行。今回は起動しない。** 主Coderがcodeblockを検証用に一時展開しDeno checkだけ成功した。将来、正規経路と有限枠が確認された所有checkoutでのみ `target/t921-rust-preflight-driver.ts` として使う案。既存exportのbuild→全list→ignored listだけを使い、独自の85分timerや汎用実行基盤は作らない。外側枠にはbuild上限1800秒だけでなくmetadata/list/hash/保存/回収を含める。時間不足/取消/失敗ならpartialを保持し、自動再compileしない。

**source固定は意図的な停止条件である。** 下の定数は読取基点のままなので、本報告をcommitした後のHEADでは一致せずbuild前に停止する。採用時には測定対象commit/treeを明示して両定数と記録を更新し、変更した依存・features・設定・export契約を再確認する。報告だけの差分でも新しいsource/treeとして記録し、黙って別sourceへ追従しない。

設定の実読/hashはcheckout内の `Cargo.toml`、`Cargo.lock`、`.cargo/config.toml`、`tools/kache.toml` の4ファイルとdriverだけ。Cargo home、checkout祖先、`/.cargo`へ走査しない。実行時のCargo/toolchain自体の外部参照・cache利用は別の実行権限であり、ファイル読取scopeからは推定しない。外部設定の不明を残したままeffective条件の完全確定を主張しない。

```ts
// 未実行。配置: target/t921-rust-preflight-driver.ts、cwd: checkout root。
import process from "node:process";
import { createHash } from "node:crypto";
import {
  BUILD_TIMEOUT_MS, SUITE_TIMEOUT_MS, discoverRustCommands, execute,
  installCancellationHandlers, parseRustListing, prepareTestIsolation,
  resultSummary, rustBuildCommand, rustTestCommands,
  type CargoArtifact, type TestCommand,
} from "../tools/test.ts";
const source = "252410eae17bfa165d0710492da0adac6a7d0f24"; // 採用時に更新。
const tree = "6018d16e1f48d5c088bcd1ee8c9e2da07b30be93"; // 採用時に更新。
const root = Deno.cwd();
const start = performance.now();
const isolation = await prepareTestIsolation(root, `t921-${crypto.randomUUID()}`);
const output = `${isolation.root}/preflight`;
await Deno.mkdir(output, { mode: 0o700 });
console.log(`Evidence: ${output}`);
const cancellation = installCancellationHandlers();
const summary: Record<string, unknown> = {
  source, tree, failed: true, phase: "preflight", testBodiesExecuted: false,
  cacheHitRate: null, coldWarm: "unclassified", compileLinkSplit: null,
  externalConfig: "unknown; not read", discoveryJobs: 1,
};
const save = (file: string, value: unknown) => Deno.writeTextFile(
  `${output}/${file}`, JSON.stringify(value, null, 2) + "\n");
async function hash(path: string) {
  const resolved = await Deno.realPath(path);
  if (!resolved.startsWith(`${root}/`)) throw new Error("hash outside checkout");
  const h = createHash("sha256"), file = await Deno.open(resolved, { read: true });
  try {
    const buffer = new Uint8Array(1024 * 1024);
    for (;;) { const n = await file.read(buffer); if (n === null) break;
      h.update(buffer.subarray(0, n)); }
  } finally { file.close(); }
  return h.digest("hex");
}
async function run(task: TestCommand, label: string, timeoutMs = SUITE_TIMEOUT_MS) {
  const wrapped = await isolation.wrapCommand(task, label);
  const env = { ...process.env, ...wrapped.env };
  const keys = ["HOME", "CARGO_HOME", "RUSTUP_HOME", "RUSTUP_TOOLCHAIN", "PATH",
    "RUSTC_WRAPPER", "RUSTC_WORKSPACE_WRAPPER", "SCCACHE_DISABLE",
    "RUSTFLAGS", "CARGO_ENCODED_RUSTFLAGS", "RUSTC_BOOTSTRAP", "CARGO_INCREMENTAL",
    "CARGO_BUILD_JOBS", "CARGO_BUILD_TARGET", "CARGO_TARGET_DIR",
    "CARGO_BUILD_RUSTC_WRAPPER", "CARGO_BUILD_RUSTC_WORKSPACE_WRAPPER",
    "CARGO_BUILD_RUSTFLAGS", "LD_LIBRARY_PATH", "CARGO_MANIFEST_DIR",
    ...Object.keys(env).filter(k => /^CARGO_PROFILE_/.test(k) ||
      /^CARGO_TARGET_.*_(LINKER|RUSTFLAGS)$/.test(k))];
  await save(`${label}.command.json`, { ...wrapped,
    env: Object.fromEntries(keys.map(k => [k, env[k] ?? null])),
    envNote: "allowlist only; Cargo config [env] applies later" });
  return await execute(wrapped, { output, label, timeoutMs, signal: cancellation.signal });
}
const task = (command: string, args: string[]): TestCommand =>
  ({ name: command, command, args, cwd: root });
async function required(command: TestCommand, label: string) {
  const result = await run(command, label);
  if (result.code !== 0) throw new Error(`${label}: code ${result.code}`);
  return result.stdout;
}
try {
  const identity = (await required(task("git", ["rev-parse", "HEAD", "HEAD^{tree}"]),
    "identity")).trim().split("\n");
  if (identity[0] !== source || identity[1] !== tree) throw new Error("source/tree mismatch");
  const dirty = await required(task("git", ["status", "--porcelain=v1", "--untracked-files=all"]), "dirty");
  if (dirty.split("\n").filter(Boolean).some(line =>
    line.slice(3) !== "docs/report/t922-test-landscape/rust-preflight.md")) {
    throw new Error("unexpected dirty source; reconcile before build");
  }
  for (const [exe, args] of [["rustc", ["-vV"]], ["cargo", ["-Vv"]],
    [Deno.execPath(), ["--version"]]] as [string, string[]][]) {
    await required(task(exe, args), `version-${exe === Deno.execPath() ? "deno" : exe}`);
  }
  const configs = [];
  for (const relative of ["Cargo.toml", "Cargo.lock", ".cargo/config.toml",
    "tools/kache.toml", "target/t921-rust-preflight-driver.ts"]) {
    configs.push({ relative, sha256: await hash(`${root}/${relative}`) });
  }
  await save("config-hashes.json", configs);
  summary.phase = "metadata";
  const metadata: { workspace_root: string; target_directory: string;
    packages: { id: string; name: string; manifest_path: string }[] } = JSON.parse(
      await required(task("cargo", ["metadata", "--no-deps", "--format-version", "1"]), "metadata"));
  if (metadata.workspace_root !== root || metadata.target_directory !== `${root}/target`) {
    throw new Error("nonlocal workspace/target; stop before build");
  }
  summary.phase = "build";
  const build = await run(rustBuildCommand(root), "build", BUILD_TIMEOUT_MS);
  summary.build = resultSummary(build);
  if (build.code !== 0) throw new Error("build incomplete; no partial-artifact listing");
  const artifacts: CargoArtifact[] = build.stdout.split("\n")
    .filter(line => line.startsWith("{")).map(line => JSON.parse(line));
  const binaries = rustTestCommands(artifacts, metadata.packages);
  const fingerprints = [];
  for (const [binaryIndex, binary] of binaries.entries()) {
    let sha256: string | null = null, error: string | null = null;
    try { sha256 = await hash(binary.command); } catch (cause) { error = String(cause); }
    fingerprints.push({ binaryIndex, ...binary, sha256, error,
      artifacts: artifacts.filter(a => a.executable === binary.command) });
    await save("binaries.json", fingerprints);
  }
  summary.phase = "list";
  const listStart = performance.now();
  const discovery = await discoverRustCommands(binaries, 1, {
    output, signal: cancellation.signal, run });
  summary.listSeconds = (performance.now() - listStart) / 1000;
  // inventory.jsonのshard計画/discovery.tasksは実行しない。
  const ignored = [], ignoredStart = performance.now();
  for (const [binaryIndex, binary] of binaries.entries()) {
    const result = await run({ ...binary, args: ["--ignored", "--list", "--format", "terse"] },
      `ignored-${String(binaryIndex).padStart(3, "0")}`);
    let names: string[] | null = null, error: string | null = null;
    try {
      if (result.code !== 0) throw new Error(`ignored-list code ${result.code}`);
      names = parseRustListing(result.stdout);
      const full = discovery.inventory.binaries[binaryIndex];
      if (full.error) throw new Error("full list failed; subset unverified");
      const all = new Set(full.shards.flatMap(shard => shard.selectedNames));
      if (names.some(name => !all.has(name))) throw new Error("ignored not subset");
      if (await hash(binary.command) !== fingerprints[binaryIndex].sha256) {
        throw new Error("binary hash changed during list");
      }
    } catch (cause) { error = String(cause); }
    ignored.push({ binaryIndex, names, error, result: resultSummary(result) });
    await save("ignored.json", ignored);
  }
  summary.ignoredListAndRehashSeconds = (performance.now() - ignoredStart) / 1000;
  summary.phase = "listed";
  summary.failed = !discovery.inventory.complete ||
    fingerprints.some(row => row.error !== null) || ignored.some(row => row.error !== null);
} catch (error) { summary.error = String(error); summary.failed = true; }
finally {
  summary.totalSeconds = (performance.now() - start) / 1000;
  summary.cancelled = cancellation.signal.aborted;
  summary.failed = Boolean(summary.failed) || cancellation.signal.aborted;
  try { await save("preflight-summary.json", summary); } finally { cancellation.dispose(); }
}
Deno.exitCode = summary.failed ? 1 : 0;
```

将来の起動argv例はcheckout rootで `env -u LD_LIBRARY_PATH deno run --allow-read --allow-write=target --allow-run --allow-env --allow-sys=uid target/t921-rust-preflight-driver.ts`。**現在のfunctions.Bashで呼ぶ指示でも、新しいWorkdir権限の付与でもない。** 既存の `prepareTestIsolation` はcheckoutの祖先directoryのlstat/realPathも行う（`tools/test.ts:477–505`）ので、Denoのread権限を単純に `.` だけへ狭めたargvでは動作しない。このdirectory同一性検査と外部Cargo設定の実読/hashは別で、後者の処理はdriverから削除した。必要な実行権限を満たす正規環境でのみ使い、Deno permission指定をHost/Workdir authorityや子process全体のfilesystem sandboxの代わりにしない。LD_LIBRARY_PATH除去は既存E-T1との比較条件として明示した選択で、通常taskは変更しない。allowlist内flags等の値に秘密を載せない。

## 保存物・突合・残件

出力は `prepareTestIsolation` が所有確認して作る `target/restore-test-environment/runner-<digest>-<uuid>/preflight/`。`target` は `.gitignore:1` の対象で、生ログ・絶対path・ホスト環境値をreportへコピーしない。将来返却時は測定source/treeと各result/logの参照・可用性を示す。同じartifactを後段分析へ渡し、記録のために再buildしない。

| 保存物 | 内容と読み方 |
|---|---|
| `identity`, `dirty`, `version-*`, `metadata` の `.stdout/.stderr/.result.json/.command.json` | 実source/tree/dirty、toolchain、package_id→manifestのcwd対応。wrapped commandはallowlist環境のみ。failure/timeout/cancel/spawn失敗はresultのcode/signal等で区別 |
| `build.stdout` / `.stderr` / `.result.json` / `.command.json` | 元Cargo JSONL、diagnostics、1回の外側build wall/timeout、wrapped argv/cwd/env。非zeroなら後段列挙なし。`--no-run`でもbuild.rs/compile/linkは実行されるので今回は起動しない |
| `binaries.json` | executable重複除去後の全binaryIndex/path/hash/cwd/envと対応する元artifact reports。JSONLとともにfeatures/profile/fresh/targetを保持。hash失敗はnull/error。size計測やproductionのsize sortは省略し、選択は同じhelperを使う |
| `list-NNN.*`, `inventory.json` | helperによる全名、raw test/benchmark行、空target、unknown/duplicate/nonzero失敗とshard計画。complete=falseなら選択数null。計画は一切実行しない |
| `ignored-NNN.*`, `ignored.json` | terse全名にはignored属性がないため `--ignored --list` でsubset取得。全名から削除しない。binaryIndexでbinaries/inventoryへ結び、hash安定とsubsetを確認。失敗/未検証はignored0にしない |
| `config-hashes.json`, `preflight-summary.json` | checkout内4設定とdriverのhash、build/list/ignored-list＋再hash/全体wall。外部設定・cache前後/hit/cold/warm・compile/link個別時間・内部buildは不明/未測定 |

RUST-X1完了には実走に加え、同sourceの静的宣言とのmodule/cfg/macro/重複include/required-feature/ignored/benchmark/0件/列挙失敗の差分分類が必要。旧inventoryは `2b9115…` 時点なので現sourceとの差分をゼロとしない。artifact `features` はtarget単位で全unified graphの代替ではない。BUILD-X1のcold/warm比較、effective外部設定、負荷とcompile/link内訳は明示許可された別観測が必要で、本案の1回build/list成功だけではチェックできない。内部trybuild/guest/template、doctest/Web/UX/TOOL/E2Eは対象外。

静的照合では `tools/test.ts` の `TestCommand:460–471`、`CargoArtifact:452–458`、`ExecutionResult:212–226` と各exportを読んだ。`run` は第三引数default付きで `discoverRustCommands:110–118` の `(task, label) => Promise<ExecutionResult>` callbackと互換。timeout単位はexecuteがms、Bashが秒。`rustTestCommands` へはJSON配列と `{id,name,manifest_path}[]`、`parseRustListing` へはstdout文字列を渡す。privateな `jsonLines` / `ownedTestDirectory` / `main` はimportしない。`if (import.meta.main)` (`tools/test.ts:923`) によりimportだけでroot全suiteを開始しない。

補助Workerの確認は型/引数/呼出経路・文書参照の読取照合のみ。主Coderはcodeblockを抽出し `timeout 30s env -u LD_LIBRARY_PATH deno check target/t921-rust-preflight-driver.ts target/t921/reproduce-js.ts` を新規実行、exit0・wall0.542秒（2block合計）。これはDenoの型検査であり、driver起動/metadata/Cargo compile/listの成功ではない。Session ToolOutput `/bash-output/01a2245c-c1f1-7b42-8ca4-b12cb5c84e1c/{stdout,stderr}`。主Coderの命名/diff/記録照合は[証拠](evidence.md)へ別記。既存チェック、他Workdir、他Ticket、共有cacheは変更していない。
