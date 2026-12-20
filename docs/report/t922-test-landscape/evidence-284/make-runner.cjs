// Materialize an opt-in copy next to tools/test.ts (for that runner's root detection).
const { readFileSync, writeFileSync } = require('node:fs');
const anchor = '      const result = index === 0 ? await doctest! : await run(task, label);';
const runner = readFileSync('tools/test.ts', 'utf8');
if (runner.split(anchor).length !== 2) throw new Error('Expected the fixed runner at 05b8b2918');
writeFileSync('tools/test-p284.ts', runner.replace(anchor, `      const measured = task.inventoryRef
        ? {
          ...task,
          args: [...task.args, "-Z", "unstable-options", "--format", "json", "--report-time"],
          env: { ...task.env, RUSTC_BOOTSTRAP: "1" },
        }
        : task;
      const result = index === 0 ? await doctest! : await run(measured, label);`), { flag: 'wx' });
