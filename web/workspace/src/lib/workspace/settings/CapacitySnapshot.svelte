<script lang="ts">
  import { formatCapacityBytes } from './capacity-format.ts';

  let { path, observedAt, total, free, available, inodeTotal = null, inodeFree = null }: {
    path: string;
    observedAt: number;
    total: bigint;
    free: bigint;
    available: bigint;
    inodeTotal?: bigint | null;
    inodeFree?: bigint | null;
  } = $props();
  let observed = $derived(observedAt <= 8640000000000000 ? new Date(observedAt).toISOString() : null);
</script>

<dl class="capacity-values">
  <div><dt>Logical directory</dt><dd><code>{path}</code></dd></div>
  <div><dt>Observed at</dt><dd>{#if observed}<time datetime={observed}>{observed}</time>{:else}{observedAt} ms since Unix epoch (outside calendar range){/if}</dd></div>
  <div><dt>Total</dt><dd>{formatCapacityBytes(total)}</dd></div>
  <div><dt>Available to provider user</dt><dd>{formatCapacityBytes(available)}</dd></div>
</dl>
<details>
  <summary>Free space, inodes and exact values</summary>
  <p>Free includes blocks reserved by the filesystem. Available is what the OS reports for the Workdir provider’s execution user, excluding reserved blocks. The difference is not Workdir usage.</p>
  <dl class="capacity-values exact">
    <div><dt>Total bytes</dt><dd>{total.toString()}</dd></div>
    <div><dt>Free bytes</dt><dd>{free.toString()} ({formatCapacityBytes(free)})</dd></div>
    <div><dt>Available bytes</dt><dd>{available.toString()}</dd></div>
    {#if inodeTotal !== null && inodeFree !== null}
      <div><dt>Total inodes</dt><dd>{inodeTotal.toString()}</dd></div>
      <div><dt>Free inodes</dt><dd>{inodeFree.toString()}{#if inodeFree === 0n} — No free inodes observed{/if}</dd></div>
    {:else}
      <div><dt>Inodes</dt><dd>Not provided by this filesystem</dd></div>
    {/if}
  </dl>
  <p>Binary units (1 KiB = 1024 bytes), rounded to at most two decimal places. Exact counts are shown above.</p>
</details>

<style>
  .capacity-values { display: grid; grid-template-columns: repeat(2, minmax(0, 1fr)); gap: var(--space-4); margin-block: var(--space-4); }
  .capacity-values > div { display: block; min-width: 0; }
  dt { color: var(--text-muted); margin-bottom: var(--space-1); font-size: var(--font-size-body); text-transform: none; letter-spacing: normal; }
  dd { margin: 0; font-family: var(--font-mono); overflow-wrap: anywhere; }
  summary { cursor: pointer; width: fit-content; }
  summary:focus-visible { outline: 2px solid var(--accent); outline-offset: 3px; }
  details p { margin-block: var(--space-3); }
  @media (max-width: 600px) { .capacity-values { grid-template-columns: minmax(0, 1fr); } }
</style>
