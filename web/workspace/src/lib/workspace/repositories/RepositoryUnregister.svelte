<script lang="ts">
  import { onDestroy, onMount, tick, untrack } from 'svelte';
  import type { RepositoryDetailResponse, UnregisterWorkspaceRepositoryResponse } from '#lib/generated/repository-api.ts';
  import { loadWorkspaceRepositoryDetail, unregisterWorkspaceRepository } from '#lib/workspace/api/repositories.ts';
  import { clearPendingUnregister, loadPendingUnregister, savePendingUnregister, unregisterBlockerAction, unregisterResponseMatches, type PendingUnregister } from './unregister.ts';

  let { workspaceId, canManage, selectedKey = $bindable(null), locked = $bindable(true), onUnregistered, onClose }: {
    workspaceId: string;
    canManage: boolean;
    selectedKey: string | null;
    locked: boolean;
    onUnregistered: (repositoryKey: string) => Promise<void>;
    onClose: (repositoryKey: string) => void;
  } = $props();

  let restored = $state(false);
  let storageError = $state<string | null>(null);
  let detail = $state.raw<RepositoryDetailResponse | null>(null);
  let detailError = $state<string | null>(null);
  let inspecting = $state(false);
  let inspectionVersion = $state(0);
  let operation = $state.raw<PendingUnregister | null>(null);
  let outcome = $state.raw<UnregisterWorkspaceRepositoryResponse | null>(null);
  let phase = $state<'ready' | 'pending' | 'unknown' | 'denied' | 'rejected'>('ready');
  let requestError = $state<string | null>(null);
  let replayRejection = $state<'denied' | 'rejected' | null>(null);
  let panel = $state<HTMLElement | undefined>(undefined);
  let alive = true;
  onDestroy(() => { alive = false; });

  onMount(() => {
    try {
      operation = loadPendingUnregister(sessionStorage, workspaceId);
      if (operation) {
        selectedKey = operation.repositoryKey;
        phase = 'unknown';
      }
      locked = operation !== null;
      restored = true;
    } catch (error) {
      storageError = error instanceof Error ? error.message : 'Saved unregister request could not be read. Reconcile the earlier request before submitting another.';
      locked = true;
    }
  });

  $effect(() => {
    const key = selectedKey;
    const workspace = workspaceId;
    void inspectionVersion;
    if (!restored || !key || untrack(() => operation)) return;
    let current = true;
    detail = null;
    detailError = null;
    outcome = null;
    phase = 'ready';
    requestError = null;
    inspecting = true;
    void tick().then(() => { if (current) panel?.focus(); });
    void loadWorkspaceRepositoryDetail(fetch, workspace, key).then(result => {
      if (!current) return;
      inspecting = false;
      if (result.data?.workspace_id !== workspace || result.data?.item.repository_key !== key) {
        detailError = result.error ?? 'The current registration could not be verified. Refresh before unregistering.';
        return;
      }
      detail = result.data;
    });
    return () => { current = false; };
  });

  function close() {
    if (locked || !selectedKey) return;
    const key = selectedKey;
    selectedKey = null;
    detail = null;
    outcome = null;
    onClose(key);
  }

  async function unregister() {
    if (!restored || !canManage || storageError || phase === 'pending') return;
    // Only an explicit confirmation of freshly loaded registration creates a key.
    // Unknown (including remount/reload) reuses the complete retained request.
    const isReplay = operation !== null;
    const captured = operation ?? (detail ? {
      workspaceId,
      repositoryKey: detail.item.repository_key,
      request: { expected_registration_id: detail.registration_id, operation_key: crypto.randomUUID() },
    } : null);
    if (!captured) return;
    try { savePendingUnregister(sessionStorage, captured); }
    catch {
      storageError = 'The request could not be saved for safe replay. Nothing was sent. Restore session storage before unregistering.';
      locked = true;
      return;
    }
    operation = captured;
    locked = true;
    phase = 'pending';
    requestError = null;
    replayRejection = null;
    outcome = null;
    const result = await unregisterWorkspaceRepository(fetch, captured.workspaceId, captured.repositoryKey, captured.request);
    if (result.kind === 'unknown' || (result.kind === 'result' && !unregisterResponseMatches(captured, result.data))) {
      if (!alive) return;
      phase = 'unknown';
      requestError = result.kind === 'unknown' ? result.error : 'The response did not match the saved request.';
      return;
    }
    // A rejection settles this attempt, not an earlier unknown attempt. Only a
    // matching typed result can release a previously retained request.
    if (isReplay && result.kind !== 'result') {
      if (!alive) return;
      phase = 'unknown';
      replayRejection = result.kind;
      requestError = result.error;
      return;
    }
    try { clearPendingUnregister(sessionStorage, captured.workspaceId); }
    catch {
      if (!alive) return;
      phase = 'unknown';
      storageError = 'The saved request could not be cleared. Reconcile this same request before starting another unregister operation.';
      return;
    }
    if (!alive) return;
    operation = null;
    locked = false;
    if (result.kind !== 'result') {
      phase = result.kind;
      requestError = result.error;
      return;
    }
    outcome = result.data;
    phase = 'ready';
    if (result.data.outcome === 'unregistered') {
      selectedKey = null;
      detail = null;
      await onUnregistered(captured.repositoryKey);
    }
  }
</script>

{#if storageError}
  <p class="section-state error" role="alert">{storageError}</p>
{/if}
{#if selectedKey}
  <section class="settings-repository-unregister" aria-labelledby="unregister-heading" bind:this={panel} tabindex="-1" aria-busy={inspecting || phase === 'pending'}>
    <h2 id="unregister-heading">Unregister <code>{selectedKey}</code></h2>
    <p>Remove only this Repository registration from this Workspace. Remote Git repositories, local source directories, Workdirs, SSH credentials and pinned host keys are not deleted.</p>
    {#if detail}
      <p class="settings-repository-unregister-source"><span>Source</span> <code>{detail.item.source.uri}</code></p>
    {/if}
    {#if inspecting}
      <p role="status">Loading current registration…</p>
    {:else if detailError}
      <p role="alert" class="section-state error">{detailError}</p>
    {/if}
    {#if phase === 'pending'}
      <p role="status">Unregistering {selectedKey}…</p>
    {:else if phase === 'unknown'}
      <p role="alert">The result is unknown. The registration is not shown as removed. Retry only the same saved request; do not start a new operation. This request remains saved if you leave this page.</p>
      {#if replayRejection === 'denied'}
        <p role="alert">Permission denied for this retry. The earlier request is still unresolved. Ask the Workspace administrator to restore access, then retry this same saved request; do not create a new key.</p>
      {:else if replayRejection === 'rejected'}
        <p role="alert">This retry was rejected, but the earlier request is still unresolved. Reconcile this same saved request with the Workspace administrator; do not create a new key.</p>
      {/if}
    {:else if phase === 'denied'}
      <p role="alert">Permission denied. Nothing is shown as removed. Ask the Workspace administrator to review your access, then reload the registration.</p>
    {:else if phase === 'rejected'}
      <p role="alert">The request was rejected. Nothing is shown as removed. Refresh the registration and review the request before trying again.</p>
    {/if}
    {#if requestError}<p class="section-state error">{requestError}</p>{/if}
    {#if outcome?.outcome === 'blocked'}
      <p role="alert">This registration is still referenced and was not removed.</p>
      <ul>{#each outcome.blockers as blocker}<li>{unregisterBlockerAction(blocker)}</li>{/each}</ul>
    {:else if outcome?.outcome === 'conflict'}
      <p role="alert">The registration changed, is no longer present, or the operation key conflicts. Nothing was removed by this request. Refresh and review the current registration; a same-key replacement must be confirmed separately.</p>
    {/if}
    <div class="settings-action-row">
      {#if canManage && !storageError}
        {#if phase === 'unknown'}
          <button type="button" onclick={unregister}>Retry same request</button>
        {:else if detail && !outcome && phase === 'ready'}
          <button class="repository-unregister-action" type="button" onclick={unregister}>Unregister Repository</button>
        {/if}
      {/if}
      {#if !locked}
        {#if !inspecting && (detailError || outcome || phase === 'denied' || phase === 'rejected')}
          <button type="button" onclick={() => inspectionVersion += 1}>Refresh registration</button>
        {/if}
        <button type="button" onclick={close}>Cancel</button>
      {/if}
    </div>
  </section>
{/if}

<style>
  .settings-repository-unregister {
    display: grid;
    gap: var(--space-3);
    min-width: 0;
    padding: var(--space-4);
    border-block-start: 2px solid var(--danger);
    background: var(--bg-subtle);
    overflow-wrap: anywhere;
  }
  .settings-repository-unregister h2,
  .settings-repository-unregister p,
  .settings-repository-unregister ul {
    margin: 0;
  }
  .settings-repository-unregister-source {
    display: grid;
    gap: var(--space-1);
  }
  .settings-repository-unregister-source > span {
    color: var(--text-muted);
  }
  .settings-action-row .repository-unregister-action {
    color: var(--danger);
    border-color: var(--danger);
  }

  .settings-action-row { display: flex; flex-wrap: wrap; gap: var(--space-3); }
  button { border: 1px solid var(--line-strong); border-radius: 0; background: transparent; color: var(--text-strong); padding: var(--space-2) var(--space-3); font: inherit; cursor: pointer; }
  button:hover { background: var(--interactive-hover); }
  button:active { background: var(--interactive-selected); }
  button:disabled { opacity: 0.55; cursor: not-allowed; }
  button:focus-visible, .settings-repository-unregister:focus-visible { outline: 2px solid var(--accent); outline-offset: 2px; }
  .section-state.error { color: var(--danger); }
</style>
