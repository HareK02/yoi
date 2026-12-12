<script lang="ts">
  // 旧grantは監査履歴であり、共通execution認可の表示や取消しには使わない。
  // catalog readinessは新規操作を止めるが、同じidentityへの送信済み変更を破棄しない。
  // 不明な変更結果は明示的refreshまで操作不可とし、自動再試行しない。
  import { untrack } from 'svelte';
  import type { Worker } from '#lib/workspace/sidebar/types.ts';
  import { DriveGrantError, listDriveGrants, revokeDriveGrant, type DriveGrantResponse } from './api.ts';

  export type GrantWorker = Pick<Worker, 'runtime_id' | 'worker_id' | 'display_name' | 'label'>;
  let { workspaceId, workers, canManage, workersReady = true }: {
    workspaceId: string; workers: GrantWorker[]; canManage: boolean; workersReady?: boolean;
  } = $props();
  let selected = $state('');
  let grants = $state<DriveGrantResponse[]>([]);
  let loading = $state(false);
  let ready = $state(false);
  let busy = $state(false);
  let error = $state<string | null>(null);
  let notice = $state<string | null>(null);
  let unresolved = $state(false);
  let generation = 0;
  let lastWorkspaceId: string | undefined;
  const key = (worker: GrantWorker) => JSON.stringify([worker.runtime_id, worker.worker_id]);
  const selectedWorker = $derived(workers.find((worker) => key(worker) === selected));
  const workerPresent = $derived(workers.some((worker) => key(worker) === selected));
  const identityScope = $derived(JSON.stringify([workspaceId, canManage, selected, workerPresent]));
  const history = $derived(selectedWorker ? grants.filter((grant) => grant.workspace_id === workspaceId && grant.runtime_id === selectedWorker.runtime_id && grant.worker_id === selectedWorker.worker_id) : []);

  function scope() {
    const id = workspaceId, identity = selected, epoch = generation;
    return { id, current: () => generation === epoch && workspaceId === id && selected === identity && canManage && workers.some((worker) => key(worker) === identity) };
  }
  $effect(() => {
    identityScope;
    untrack(() => {
      generation++;
      grants = []; ready = false; busy = false; loading = false;
      error = null; notice = null; unresolved = false;
      if (lastWorkspaceId !== workspaceId) { lastWorkspaceId = workspaceId; selected = ''; }
      if (!workerPresent && selected) selected = '';
      if (workspaceId && canManage && workersReady && workerPresent) void refresh();
    });
    return () => { generation++; };
  });

  $effect(() => {
    const usable = workersReady;
    identityScope;
    untrack(() => {
      if (usable && canManage && workerPresent && !busy && !loading && !ready && !unresolved) void refresh();
    });
  });

  async function refresh() {
    if (!canManage || !workersReady || !selectedWorker || busy || loading) return;
    const request = scope();
    loading = true; ready = false; error = null;
    try {
      const result = await listDriveGrants(request.id);
      if (!request.current()) return;
      grants = result; ready = true; unresolved = false;
    } catch (cause) {
      if (request.current()) error = cause instanceof Error ? cause.message : 'Legacy Drive grants could not be loaded.';
    } finally { if (request.current()) loading = false; }
  }
  async function markRevoked(grant: DriveGrantResponse) {
    if (!selectedWorker || !canManage || !workersReady || !ready || loading || busy || unresolved) return;
    if (grant.revoked || !history.some((item) => item.grant_id === grant.grant_id)) return;
    const request = scope();
    busy = true; error = null; notice = null;
    try {
      const result = await revokeDriveGrant(request.id, grant);
      if (!request.current()) return;
      grants = [...grants.filter((item) => item.grant_id !== result.grant_id), result];
      notice = 'Legacy record marked revoked. Current Drive access is unchanged.';
      busy = false; ready = false;
      await refresh();
    } catch (cause) {
      if (!request.current()) return;
      unresolved = !(cause instanceof DriveGrantError) || cause.outcome === 'unknown';
      if (unresolved) ready = false;
      error = unresolved
        ? 'Legacy record outcome unknown. Refresh grants before deciding on another action; do not blindly retry.'
        : cause instanceof Error ? cause.message : 'Legacy record request failed.';
    } finally { if (request.current()) busy = false; }
  }
</script>

{#if canManage}
  <section class="drive-grants" aria-label="Legacy Worker Drive grant history">
    <header><h2>Legacy Drive grant history</h2></header>
    <p class="hint">Historical records only: these grants no longer authorize Drive access. Current access uses common execution permissions; a Subject delegates selected permissions through the normal Worker launch authorization. Profile tool enablement does not grant permission.</p>
    {#if !workersReady}
      <p role="status">Waiting for the current Worker catalog…</p>
    {:else if workers.length === 0}
      <p>No Workers are available to inspect legacy grant history.</p>
    {:else}
      <label class="worker-select">Worker
        <select value={selected} onchange={(event) => { selected = event.currentTarget.value; }}>
          <option value="">Select a Worker</option>
          {#each workers as worker (key(worker))}
            <option value={key(worker)}>{worker.display_name || worker.label} · {worker.runtime_id} / {worker.worker_id}</option>
          {/each}
        </select>
      </label>
      {#if selectedWorker}
        {#key identityScope}
          <details class="identity">
            <summary>Worker identity</summary>
            <dl>
              <dt>Runtime</dt><dd><code>{selectedWorker.runtime_id}</code></dd>
              <dt>Worker</dt><dd><code>{selectedWorker.worker_id}</code></dd>
            </dl>
          </details>
        {/key}
        <div class="grant-toolbar">
          <button type="button" disabled={loading || busy} onclick={() => refresh()}>Refresh grants</button>
        </div>
        {#if loading}<p role="status">Loading all grant pages…</p>{/if}
        {#if error}<p class="error" role="alert">{error}</p>{/if}
        {#if notice}<p role="status">{notice}</p>{/if}
        {#if ready && history.length === 0}<p>No legacy Drive grant records for this Worker. This does not describe current access.</p>{/if}
        {#if ready && history.length > 0}
          <p class="hint">Marking a legacy record revoked changes audit history only. To remove current access, revoke the common execution grant or change its authorization policy.</p>
          <ul class="grant-list" aria-label="Legacy Drive grant records">
            {#each history as grant (grant.grant_id)}
              <li>
                <span><strong>Historical: {grant.access === 'read_only' ? 'Read only' : 'Read and write'}</strong> <span class="hint">Grant {grant.grant_id} · {grant.revoked ? 'Marked revoked' : 'Not marked revoked'} · No effective access</span></span>
                {#if !grant.revoked}
                  <button class="revoke" type="button" disabled={busy || loading || unresolved} aria-label={`Mark legacy grant ${grant.grant_id} revoked`} onclick={() => markRevoked(grant)}>Mark revoked</button>
                {/if}
              </li>
            {/each}
          </ul>
        {/if}
      {/if}
    {/if}
  </section>
{/if}

<style>
  .drive-grants { display: grid; gap: var(--space-3); margin-top: var(--space-6); min-width: 0; }
  h2, p { margin: 0; }
  h2 { font-size: var(--font-size-body); line-height: var(--line-height-body); }
  .hint { color: var(--text-muted); }
  .worker-select { display: grid; gap: var(--space-2); min-width: 0; }
  select { max-width: 100%; width: 100%; min-width: 0; }
  button, select { padding: var(--space-2) var(--space-3); border: 1px solid var(--line); border-radius: var(--radius-soft); background: var(--bg-raised); color: var(--text); font: inherit; }
  button { cursor: pointer; }
  button:hover:not(:disabled) { background: var(--interactive-hover); }
  button:focus-visible, select:focus-visible { outline: 2px solid var(--accent); outline-offset: 2px; }
  button:disabled { opacity: 0.5; cursor: not-allowed; }
  .grant-toolbar { display: flex; flex-wrap: wrap; align-items: end; gap: var(--space-2); }
  .grant-list { list-style: none; margin: 0; padding: 0; }
  li { display: flex; justify-content: space-between; align-items: center; gap: var(--space-3); padding-block: var(--space-2); border-bottom: 1px solid var(--line); }
  li span { overflow-wrap: anywhere; }
  .identity summary { cursor: pointer; }
  .identity summary:focus-visible { outline: 2px solid var(--accent); outline-offset: 2px; }
  .identity dl { display: grid; grid-template-columns: auto minmax(0, 1fr); gap: var(--space-2); margin: var(--space-2) 0 0; }
  .identity dd { margin: 0; overflow-wrap: anywhere; }
  .error { overflow-wrap: anywhere; }
  .revoke { flex-shrink: 0; }
  .error, .revoke { color: var(--danger); }
</style>
