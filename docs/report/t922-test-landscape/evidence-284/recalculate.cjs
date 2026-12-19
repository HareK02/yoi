// Offline check of the committed extracts (no build, network, or target/).
const assert = require('node:assert/strict');
const { readFileSync } = require('node:fs');
const { join } = require('node:path');
const { classify } = require('./classify.cjs');
const rows = (file) => readFileSync(join(__dirname, `${file}.tsv`), 'utf8').trimEnd()
  .split('\n').slice(1).map((row) => row.split('\t'));
const sum = (items, value) => items.reduce((s, item) => s + value(item), 0);
const sec = (value) => value.toFixed(3);
const near = (a, b) => assert(Math.abs(a - b) < 0.0005, `${a} != ${b}`);
const cases = rows('server-cases').map(([id, line, status, clock, name]) => {
  assert(status === 'ok' ? clock !== '' && Number.isFinite(+clock) && +clock >= 0
    : status === 'ignored' && clock === '');
  assert.match(name, /^[\w:]+$/);
  return { id, coord: `${id}:${line}`, status, seconds: +clock, name, ...classify(name) };
});
const suites = new Map(rows('suites').map(([id, name, ...metrics]) => [id, { name, metrics: metrics.map(Number) }]));
assert.equal(suites.size, 588);
assert.equal(new Set(cases.map(c => c.name)).size, 2451);
assert.equal(new Set(cases.map(c => c.coord)).size, 2451);
assert.equal(cases.length, 2451);
assert.equal(cases.filter(c => c.status === 'ignored').length, 47);
const server = [...suites].filter(([, s]) => s.name.startsWith('yoi-workspace-server/yoi_workspace_server/shard-'));
assert.equal(server.length, 307);
assert.equal(new Set(cases.map(c => c.id)).size, 307);
for (const c of cases) assert(suites.get(c.id).name.startsWith('yoi-workspace-server/yoi_workspace_server/'));
for (const [, { metrics: m }] of suites) for (let i = 0; i < 9; i += 3) near(m[i + 1] - m[i], m[i + 2]);
const totals = (key) => {
  const groups = new Map();
  for (const c of cases) {
    const name = key(c);
    if (!groups.has(name)) groups.set(name, []);
    groups.get(name).push(c);
  }
  return [...groups].map(([name, cs]) => {
    const n = cs.filter(c => c.status === 'ok').length;
    return [name, n, cs.length - n, sum(cs, c => c.seconds), new Set(cs.map(c => c.id)).size];
  }).sort((a, b) => b[3] - a[3]);
};
const print = (table) => {
  console.log('group\tok\tignored\tseconds\tshards');
  for (const [name, ok, ignored, seconds, shards] of table) console.log([name, ok, ignored, sec(seconds), shards].join('\t'));
};
console.log('#284 primary (one case → one group)');
const original = totals(c => c.primary);
print(original);
const multi = cases.filter(c => c.hits.length > 1);
console.log('multiple token matches (not additive):', multi.length, sec(sum(multi, c => c.seconds)));
assert.equal(multi.length, 1077);
near(sum(multi, c => c.seconds), 4800.179);
const mixed = server.filter(([id]) => new Set(cases.filter(c => c.id === id).map(c => c.primary)).size > 1);
assert.equal(mixed.length, 307);
const individual = sum(cases, c => c.seconds);
const runner = sum(server, ([, s]) => s.metrics[8]);
const libtest = sum(server, ([, s]) => s.metrics[9]);
const normal = sum(server, ([, s]) => s.metrics[2]);
near(individual, 7650.596);
near(runner, 7658.817);
near(libtest, 7652.365);
near(normal, 7858.577);
console.log('mixed', mixed.length, 'normal B / D runner / libtest / case:', [normal, runner, libtest, individual].map(sec).join(' / '));
console.log('D residual (runner − libtest / libtest − cases / total):', [runner - libtest, libtest - individual, runner - individual].map(sec).join(' / '));
for (const [mode, duration, idx, expected] of [['B', 574.206, 2, 9079.521], ['reverse', 575.546, 5, 9094.420], ['D', 581.902, 8, 8934.637]]) {
  const occupied = sum([...suites.values()], s => s.metrics[idx]);
  near(occupied, expected);
  console.log(mode, 'slots', sec(occupied), 'unoccupied equivalent', sec(duration - occupied / 16));
}
const review = rows('classification-audit');
const unknown = cases.filter(c => c.primary === '未分類').sort((a, b) => b.seconds - a.seconds);
assert.equal(unknown.length, 112);
assert.equal(review.length, 17);
assert.deepEqual(review.map(([id, line]) => `${id}:${line}`), unknown.slice(0, 17).map(c => c.coord));
const overlay = new Map(review.map(([id, line, category]) => [`${id}:${line}`, category]));
const changed = sum(unknown.filter(c => overlay.has(c.coord)), c => c.seconds);
const remaining = sum(unknown.filter(c => !overlay.has(c.coord)), c => c.seconds);
console.log('#285 audit overlay (same clocks, no new timings):', sec(changed), 'reviewed,', sec(remaining), 'unclassified');
print(totals(c => overlay.get(c.coord) ?? c.primary));
const marks = rows('stages');
const reps = rows('stage-cases');
assert.equal(marks.length, 118);
assert.equal(reps.length, 3);
for (const [id, clock, , name] of reps) {
  assert(cases.some(c => c.id === id && c.name === name));
  const all = marks.filter(m => m[0] === id);
  const byBoundary = new Map();
  for (const [, matrix, boundary, label, nanos] of all) {
    const k = `${matrix}/${boundary}`;
    if (!byBoundary.has(k)) byBoundary.set(k, []);
    byBoundary.get(k).push([label, Number(nanos)]);
  }
  assert.equal(byBoundary.size, id === '191' ? 9 : 1);
  const intervals = new Map();
  for (const steps of byBoundary.values()) {
    assert.equal(steps[0][0], 'begin');
    assert.equal(steps.at(-1)[0], 'end');
    for (let i = 1; i < steps.length; i++) {
      const [before, start] = steps[i - 1];
      const [after, end] = steps[i];
      assert(end >= start && Number.isSafeInteger(end));
      const k = `${before}→${after}`;
      intervals.set(k, (intervals.get(k) ?? 0) + (end - start) / 1e9);
    }
  }
  const residual = Number(clock) - sum([...intervals.values()], x => x);
  assert(residual >= 0);
  console.log(id, `case=${sec(+clock)} residual=${sec(residual)}`, [...intervals].map(([k, v]) => `${k}=${sec(v)}`).join(' '));
}
