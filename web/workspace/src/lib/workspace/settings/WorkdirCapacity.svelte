<script lang="ts">
  import { untrack } from 'svelte';
  import FailureNotice from '#lib/workspace/failure/FailureNotice.svelte';
  import { failureNotice } from '#lib/workspace/failure/model.ts';
  import CapacitySnapshot from './CapacitySnapshot.svelte';
  import { previousCapacity, type CapacityPanelState, type CapacityReadResult } from './capacity-view.ts';

  let { targetKey, read }: { targetKey: string; read: () => Promise<CapacityReadResult> } = $props();
  let state = $state<CapacityPanelState>({ status: 'unobserved' });
  let snapshot = $derived(previousCapacity(state));
  let request = 0;

  $effect(() => {
    targetKey;
    untrack(() => {
      state = { status: 'unobserved' };
      void refresh();
    });
    return () => { request++; };
  });

  async function refresh(): Promise<void> {
    if (state.status === 'loading') return;
    const current = ++request;
    const previous = previousCapacity(state);
    state = { status: 'loading', previous };
    try {
      const result = await read();
      if (current !== request) return;
      if ('failure' in result) {
        state = { status: 'error', previous, failure: result.failure };
      } else if (previous && result.snapshot.observedAt < previous.observedAt) {
        // 新しい要求でも、古い観測を最新値へ巻き戻さない。
        state = { status: 'error', previous, failure: { availability: 'failure', notice: failureNotice({ kind: 'invalid' }) } };
      } else {
        state = { status: 'success', snapshot: result.snapshot };
      }
    } catch {
      if (current === request) state = { status: 'error', previous, failure: { availability: 'failure', notice: failureNotice({ kind: 'transport' }) } };
    }
  }

</script>

<div class="capacity-observation">
  <button type="button" class="secondary" onclick={refresh} disabled={state.status === 'loading'}>
    {state.status === 'loading' ? 'Reading capacity…' : 'Refresh capacity'}
  </button>
  <p role="status" aria-live="polite" aria-atomic="true">
    {#if state.status === 'unobserved'}Capacity not yet observed.
    {:else if state.status === 'loading'}{snapshot ? 'Refreshing capacity. Previous observation remains below.' : 'Reading filesystem capacity…'}
    {:else if state.status === 'success'}Filesystem capacity observed.
    {:else}
      {#if snapshot}Refresh failed. Previous observation — not a current reading.
      {:else if state.failure.availability === 'unsupported'}Filesystem capacity is not supported for this Workdir.
      {:else if state.failure.availability === 'denied'}Permission denied for capacity observation.
      {:else if state.failure.availability === 'disconnected'}Capacity unavailable: provider disconnected.
      {:else}Filesystem capacity could not be observed.{/if}
    {/if}
  </p>
  {#if state.status === 'error'}
    <FailureNotice failure={state.failure.notice} />
  {/if}
  {#if snapshot}
    <CapacitySnapshot {...snapshot} />
  {/if}
</div>

<style>
  .capacity-observation { min-width: 0; overflow-wrap: anywhere; }
  button { margin-block-start: var(--space-3); }
  p { margin-block: var(--space-3); }
</style>
