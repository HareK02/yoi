<script lang="ts">
  import { cleanupNotice, type WorkerCleanups } from './cleanup.ts';

  let { cleanups }: { cleanups: WorkerCleanups } = $props();
</script>

{#if $cleanups.length}
  <section aria-label="Worker deletion results" class="receipts">
    {#each $cleanups as entry (entry.intent.request.batch_id)}
      {@const { intent, result } = entry}
      <div class="receipt">
        <div role="status">
          <strong>{intent.key ?? 'Worker'} · {intent.runtime}</strong>
          {#if result}
            {cleanupNotice(entry).message}
          {:else if entry.busy === 'sending'}
            Sending deletion…
          {:else}
            Deletion unconfirmed.
            {#if entry.batchError}Batch: {entry.batchError}.{/if}
            {#if entry.planError}Post-cleanup plan unavailable: {entry.planError}.{/if}
          {/if}
          {#if entry.error}<p>{entry.error}</p>{/if}
        </div>
        <button type="button" disabled={!!entry.busy} onclick={() => cleanups.lookup(entry)}>
          {entry.busy === 'checking' ? 'Checking…' : 'Check deletion result'}
        </button>
        <details>
          <summary>Original cleanup request</summary>
          <div>Batch <code>{intent.request.batch_id}</code></div>
          <div>Target <code>{intent.request.worker_target_ids[0]}</code></div>
          <div>Plan <code>{intent.request.expected_plan_digest}</code></div>
          {#if result?.operation_id}<div>Operation <code>{result.operation_id}</code></div>{/if}
          {#if result?.removal || intent.removal}
            <div>Removal <code>{result?.removal?.operation_id ?? intent.removal}</code></div>
          {/if}
        </details>
      </div>
    {/each}
  </section>
{/if}

<style>
  .receipts, .receipt {
    display: grid;
    min-width: 0;
    overflow-wrap: anywhere;
    gap: var(--space-3);
  }
  .receipt {
    gap: var(--space-1) var(--space-3);
    grid-template-columns: minmax(0, 1fr) auto;
    align-items: start;
  }
  strong { color: var(--text-strong); margin-right: var(--space-2); }
  p { color: var(--warning); margin: 0; }
  details { grid-column: 1 / -1; color: var(--text-muted); }
  summary { cursor: pointer; width: fit-content; }
  code { font-family: var(--font-mono); }
  button {
    justify-self: start;
    padding: var(--space-1) var(--space-2);
    border: 1px solid var(--line-strong);
    border-radius: var(--radius-soft);
    color: var(--text);
    background: var(--bg);
    cursor: pointer;
  }
  button:hover { background: var(--interactive-hover); }
  button:active { background: var(--interactive-selected); }
  button:disabled { color: var(--text-muted); cursor: default; }
  :is(button, summary):focus-visible { outline: 2px solid var(--accent); }
  @media (max-width: 48rem) {
    .receipt { grid-template-columns: minmax(0, 1fr); }
  }
</style>
