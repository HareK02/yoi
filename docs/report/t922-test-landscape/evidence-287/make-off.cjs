// Diagnostic only; run from a checkout of 497ea34ff with its published evidence.
const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const evidence = process.argv[2] ?? 'docs/report/t922-test-landscape/evidence-284';
const { classify } = require(path.resolve(evidence, 'classify.cjs'));
const groups = new Set(['Plugin/Service', 'Ticket/Assignment', 'Journal']);
const rows = fs.readFileSync(path.join(evidence, 'server-cases.tsv'), 'utf8').trimEnd()
  .split('\n').slice(1).map(r => r.split('\t'));
const names = rows.map(r => r[4]);
const drop = names.filter(name => groups.has(classify(name).primary));
assert.equal(names.length, 2451);
assert.equal(new Set(names).size, names.length);
assert.equal(drop.length, 694);
const original = fs.readFileSync('tools/test.ts', 'utf8');
const anchor = '  const complete = binaries.every((binary) => !binary.error);';
assert.equal(original.split(anchor).length, 2);
const insertion = `  // #287 only: change exact-name arguments after ordinary shard allocation.
  const server = binaries.filter(b => b.name === "yoi-workspace-server/yoi_workspace_server");
  const all = new Set<string>(${JSON.stringify(names)});
  const omit = new Set<string>(${JSON.stringify(drop)});
  if (server.length !== 1 || server[0].error || server[0].shards.length !== 307) {
    throw new Error("expected the fixed Server lib inventory");
  }
  const listed = server[0].shards.flatMap(s => s.selectedNames);
  if (listed.length !== all.size || new Set(listed).size !== all.size || listed.some(n => !all.has(n))) {
    throw new Error("Server names differ from #284 evidence");
  }
  for (const s of server[0].shards) {
    const argNames = s.task.args.filter(n => all.has(n));
    if (!s.task.args.includes("--exact") || s.task.args[s.task.args.indexOf("--test-threads") + 1] !== "1" ||
      JSON.stringify(argNames) !== JSON.stringify(s.selectedNames)) {
      throw new Error("refusing to change non-exact or unverified arguments");
    }
    s.selectedNames = s.selectedNames.filter(n => !omit.has(n));
    if (s.selectedNames.length === 0) throw new Error("refusing an empty shard");
    s.task.args = s.task.args.filter(n => !omit.has(n));
  }
  server[0].selectedCases = server[0].shards.reduce((total, s) => total + s.selectedNames.length, 0);
  if (server[0].selectedCases !== 1757) throw new Error("unexpected remaining Server names");
`;
fs.writeFileSync('tools/test-p287-off.ts', original.replace(anchor, insertion + anchor), { flag: 'wx' });
