// Standalone warm-up only. Place a temporary copy in tools/ beside test.ts.
import {
  execute,
  installCancellationHandlers,
  prepareTestIsolation,
  rustDocTestCommand,
} from './test.ts';

const root = Deno.cwd();
const id = `p284-doc-warm-${crypto.randomUUID()}`;
const output = `${root}/target/${id}`;
Deno.mkdirSync(output);
const signal = installCancellationHandlers();
try {
  const label = '000-rust-doctests';
  const isolation = await prepareTestIsolation(root, id);
  const result = await execute(await isolation.wrapCommand(rustDocTestCommand(root), label), {
    output,
    label,
    timeoutMs: 180_000,
    signal: signal.signal,
    cargoPreparation: { timeoutMs: 1_800_000, onComplete: (seconds) => console.log('Cargo prep', seconds) },
  });
  console.log(result, output);
  Deno.exitCode = result.code;
} finally {
  signal.dispose?.();
}
