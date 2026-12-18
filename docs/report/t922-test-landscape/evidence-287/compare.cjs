// Recalculate #287 from four saved standard-runner output directories.
const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const [on, off, offReverse, onReverse] = process.argv.slice(2);
assert(on && off && offReverse && onReverse, 'need ON OFF OFF-reverse ON-reverse run directories');
const evidence = fs.existsSync(path.join(__dirname, '../evidence-284'))
  ? path.join(__dirname, '../evidence-284') : path.resolve('docs/report/t922-test-landscape/evidence-284');
const { classify } = require(path.join(evidence, 'classify.cjs'));
const groups = new Set(['Plugin/Service', 'Ticket/Assignment', 'Journal']);
const json = (d, file) => JSON.parse(fs.readFileSync(path.join(d, `${file}.json`), 'utf8'));
const text = (d, file) => fs.readFileSync(path.join(d, file), 'utf8');
const fmt = x => x.toFixed(3);
const dirs = [on, off, offReverse, onReverse];
const flags = [false, true, true, false];
const inventory = dirs.map(d => json(d, 'inventory'));
const s = dirs.map(d => json(d, 'summary'));
const serverName = 'yoi-workspace-server/yoi_workspace_server';
const readEnds = (d, log, names) => {
  const raw = text(d, log + '.stdout').replaceAll(' - should panic ...', ' ...');
  const lines = raw.split(/^test (?=[^\n]+ \.\.\.)/m).slice(1);
  const wanted = new Set(names);
  const ends = lines.flatMap(block => {
    const pos = block.indexOf(' ...');
    const name = block.slice(0, pos);
    if (!wanted.has(name)) return [];
    const body = block.slice(pos + 4).split(/^failures:|^test result:/m)[0];
    const status = /^ ignored(?=,|\s|$)/.test(body) ? 'ignored'
      : (/(?:^|\n)\s*(ok|FAILED)\s*(?:\n|$)/.exec(body)?.[1]);
    assert(status, `${log}: ${name} no status`);
    return [[name, status]];
  });
  // standalone/subjektiv runs subject_process_child again in child harnesses.
  const unique = new Map();
  for (const [name, status] of ends) {
    if (unique.has(name)) {
      assert.equal(name, 'subject_process_child');
      assert.equal(unique.get(name), status);
    }
    unique.set(name, status);
  }
  assert.equal(unique.size, names.length, `${log}: test results`);
  const footer = [...raw.matchAll(/^test result: (?:ok|FAILED)\. (\d+) passed; (\d+) failed; (\d+) ignored; (\d+) measured;/mg)].at(-1);
  assert(footer, log);
  assert.deepEqual(footer.slice(1).map(Number), ['ok', 'FAILED', 'ignored', 'measured'].map(k => [...unique.values()].filter(s => s === k).length));
  return Object.fromEntries(unique);
};
const removed = new Map();
const observed = dirs.map(() => ({}));
const nonRust = dirs.map(() => ({}));
const rows = [];
const serverCases284 = text(evidence, 'server-cases.tsv').trimEnd().split('\n').slice(1).map(line => line.split('\t'));
const shard284 = new Map(serverCases284.map(([id, , , , name]) => [name, id]));
assert.equal(shard284.size, 2451);
let artifactSettings;
const projectArtifact = ({ target, features, profile, executable, package_id }) =>
  ({ target, features, profile, executable, package_id });
for (let k = 0; k < dirs.length; k++) {
  const d = dirs[k], sum = s[k], inv = inventory[k];
  assert(inv.complete && sum.discoveryComplete);
  assert.equal(sum.jobs, 16);
  assert.equal(sum.results.length, 588);
  assert.equal(inv.binaries.length, 140);
  assert.equal(inv.selectedCases, flags[k] ? 8236 : 8930);
  const prep = text(d, 'build.stdout').trim().split('\n').map(JSON.parse);
  const artifacts = prep.filter(x => x.reason === 'compiler-artifact' && x.profile.test && x.executable);
  assert.equal(artifacts.length, 140);
  assert(artifacts.every(x => x.fresh));
  const settings = artifacts.map(projectArtifact).sort((a, b) => a.executable.localeCompare(b.executable));
  if (k === 0) artifactSettings = settings;
  else assert.deepEqual(settings, artifactSettings);
  const doc = [0, 0, 0];
  for (const m of text(d, sum.results[0].log + '.stdout').matchAll(/test result: ok. (\d+) passed; (\d+) failed; (\d+) ignored/g)) {
    doc.forEach((_, i) => doc[i] += +m[i + 1]);
  }
  const js = sum.results.slice(1, 5).map(r => +text(d, r.log + '.stdout').replace(/\x1b\[\d+(;\d+)*m/g, '')
    .match(/(\d+) passed(?: \(\d+\)| \| \d+ failed)/g).at(-1).split(' ')[0]);
  assert.deepEqual(doc, [13, 0, 21]); assert.deepEqual(js, [990, 975, 29, 35]);
  nonRust[k] = { doc, js };
  for (let i = 0; i < sum.results.length; i++) {
    const r = sum.results[i], base = s[0].results[i];
    assert.deepEqual([r.name, r.log, r.inventoryRef], [base.name, base.log, base.inventoryRef]);
    assert(!r.timedOut && !r.cancelled && !r.signal);
    const resultFile = path.join(d, `${r.log}.result.json`);
    assert.deepEqual(JSON.parse(fs.readFileSync(resultFile)), r);
    const finish = sum.wallSeconds + (fs.statSync(resultFile).mtimeMs - fs.statSync(path.join(d, 'summary.json')).mtimeMs) / 1000;
    const seconds = r.executionSeconds ?? r.seconds;
    const id = r.log.slice(0, 3);
    let type = r.name, changed = 0, n = 0, kept = 0;
    if (r.inventoryRef) {
      const { binaryIndex: b, shardIndex: j } = r.inventoryRef;
      const b0 = inventory[0].binaries[b], bi = inv.binaries[b];
      assert.equal(bi.name, b0.name);
      assert.equal(bi.shards.length, b0.shards.length);
      const src = b0.shards[j], actual = bi.shards[j];
      type = bi.name;
      const excluded = type === serverName ? src.selectedNames.filter(x => groups.has(classify(x).primary)) : [];
      const omit = new Set(excluded);
      changed = omit.size;
      n = src.selectedNames.length;
      kept = n - changed;
      assert(type !== serverName || kept > 0);
      if (k === 0 && type === serverName) {
        assert(src.selectedNames.every(name => shard284.get(name) === id), r.log);
      }
      if (k === 0) for (const name of excluded) {
        const key = `${type}:${name}`;
        assert(!removed.has(key), `duplicate removed case: ${key}`);
        removed.set(key, classify(name).primary);
      }
      const omitValue = x => !flags[k] || !omit.has(x);
      assert.deepEqual(actual.selectedNames, src.selectedNames.filter(omitValue), r.log);
      assert.deepEqual(actual.task, { ...src.task, args: src.task.args.filter(omitValue) }, r.log);
      const ends = readEnds(d, r.log, actual.selectedNames);
      assert.equal(r.code !== 0, Object.values(ends).includes('FAILED'));
      for (const [name, status] of Object.entries(ends)) {
        const key = `${type}:${name}`;
        assert(!(key in observed[k]), key);
        observed[k][key] = { id, type, name, status };
      }
    }
    if (k === 0) rows.push({ id, name: r.name, type, n, kept, changed, units: [] });
    rows[i].units.push({ start: finish - seconds, finish, seconds, code: r.code });
  }
}
assert.equal(removed.size, 694);
assert.equal(rows.filter(r => r.type === serverName).length, 307);
assert.equal(rows.filter(r => r.changed > 0).length, 306);
assert.deepEqual(Object.keys(observed[0]).sort(), Object.keys(observed[3]).sort());
const expectReduced = Object.keys(observed[0]).filter(x => !removed.has(x)).sort();
for (const k of [1, 2]) assert.deepEqual(expectReduced, Object.keys(observed[k]).sort());
const deltas = observed.map((cases, k) => Object.entries(cases).filter(([key, x]) => k && x.status !== observed[0][key].status).map(([, x]) => x));
assert.deepEqual(deltas.map(x => x.length), [0, 1, 0, 0]);
assert.equal(deltas[1][0].status, 'FAILED');
const counts = cases => Object.groupBy(cases, x => x.status);
const totals = Object.fromEntries(Object.entries(counts([...removed.keys()].map(k => observed[0][k]))).map(([k, v]) => [k, v.length]));
assert.deepEqual(totals, { ok: 683, ignored: 11 });
const keys = ['id','suite','target','N_full','N_off','N_omit',...['A','B','Br','Ar'].flatMap(m=>['start','end','seconds','exit'].map(k=>`${m}_${k}`))];
console.log(keys.join('\t'));
for (const r of rows) console.log([r.id,r.name,r.type,r.n,r.kept,r.changed,...r.units.flatMap(u=>[fmt(u.start),fmt(u.finish),fmt(u.seconds),u.code])].join('\t'));
console.error(JSON.stringify({ counts: observed.map(v => Object.fromEntries(Object.entries(counts(Object.values(v))).map(([k, a]) => [k,a.length]))),
  deltas, nonRust, reps: Object.values(observed[0]).filter(x => /::(?:new_job_and_same_session_restore_bind_locally_then_authorize_model_supply|restored_job_with_revoked_policy_or_terminal_attempt_refuses_model_supply|signed_job_host_policy_origin_and_attempt_fences_stop_frozen_input_model_supply)$/.test(x.name)) }, null, 2));
