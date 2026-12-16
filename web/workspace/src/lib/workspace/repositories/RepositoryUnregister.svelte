<script module lang="ts">
  import type { RepositoryUnregisterResult } from '#lib/workspace/api/repositories.ts';
  // SPA内で送信中に再入した場合も同じ応答を待つ。storageからPOSTは作らない。
  const inFlight = new Map<string, Promise<RepositoryUnregisterResult>>();
</script>

<script lang="ts">
  import { onDestroy, onMount, tick, untrack } from 'svelte';
  import type { RepositoryDetailResponse, RepositoryUnregisterBlocker } from '#lib/generated/repository-api.ts';
  import { inspectUnregisterTarget, unregisterWorkspaceRepository } from '#lib/workspace/api/repositories.ts';
  import {
    clearPendingUnregister, loadPendingUnregister, recordUnregisterOutcome, savePendingUnregister,
    unregisterBlockerAction, unregisterResponseMatches, validUnregisterId,
    type PendingUnregister, type UnregisterOutcome,
  } from './unregister.ts';

  let { workspaceId, displayedKey, displayedRegistration, canManage, selectedKey = $bindable(null), locked = $bindable(true), onUnregistered, onClose }: {
    workspaceId: string;
    displayedKey: string;
    displayedRegistration: string | null;
    canManage: boolean;
    selectedKey: string | null;
    locked: boolean;
    onUnregistered: (repositoryKey: string) => Promise<void>;
    onClose: (repositoryKey: string) => void;
  } = $props();

  let restored = $state(false);
  let storageError = $state<string | null>(null);
  let detail = $state.raw<RepositoryDetailResponse | null>(null);
  let inspection = $state<'idle' | 'loading' | 'absent' | 'unavailable' | 'denied'>('idle');
  let operation = $state.raw<PendingUnregister | null>(null);
  let outcome = $state<UnregisterOutcome | 'pending' | 'unknown' | null>(null);
  let blockers = $state.raw<RepositoryUnregisterBlocker[]>([]);
  let localOnly = $state(false);
  const canConfirm = $derived(!locked && canManage && detail && detail.item.repository_key === displayedKey && detail.registration_id === displayedRegistration && outcome !== 'denied');
  let panel = $state<HTMLElement>();
  let alive = true;
  let version = 0;
  onDestroy(() => { alive = false; });

  onMount(() => {
    try {
      const saved = loadPendingUnregister(sessionStorage, workspaceId);
      locked = saved !== null;
      if (saved) {
        const { observed, ...original } = saved;
        operation = original;
        selectedKey = original.repositoryKey;
        localOnly = !!observed;
        outcome = observed ?? 'unknown';
        const pending = inFlight.get(JSON.stringify(original));
        if (pending && !observed) void receive(original, pending, true);
      }
      restored = true;
    } catch {
      storageError = 'The saved request could not be read. Check with the Workspace administrator before starting another unregister operation.';
      locked = true;
    }
  });

  $effect(() => {
    const key = selectedKey;
    if (!restored || !key) return;
    void tick().then(() => panel?.focus());
    if (!untrack(() => operation)) void inspect(key);
    return () => { version++; };
  });

  async function inspect(key: string) {
    const check = ++version;
    detail = null;
    inspection = 'loading';
    const result = await inspectUnregisterTarget(fetch, workspaceId, key);
    if (!alive || check !== version || selectedKey !== key) return;
    const data = result.data;
    if (data?.workspace_id === workspaceId && data.item.repository_key === key && validUnregisterId(data.registration_id)) {
      detail = data;
      inspection = 'idle';
      return;
    }
    const failure = result.receipt?.kind === 'problem' ? result.receipt.problem.yoi_failure : null;
    if (result.status === 404 && failure?.reason === 'unknown_repository' &&
        'operation' in failure.details && failure.details.operation === 'summary_by_key') {
      inspection = 'absent';
    } else {
      inspection = result.status === 401 || result.status === 403 ? 'denied' : 'unavailable';
    }
  }

  function close() {
    if (locked || !selectedKey) return;
    const key = selectedKey;
    selectedKey = null;
    detail = null;
    operation = null;
    outcome = null;
    blockers = [];
    onClose(key);
  }

  async function unregister() {
    if (!restored || !canConfirm || storageError || !detail ||
        detail.workspace_id !== workspaceId || detail.item.repository_key !== selectedKey) return;
    const captured = {
      workspaceId,
      repositoryKey: detail.item.repository_key,
      request: { expected_registration_id: detail.registration_id, operation_key: crypto.randomUUID() },
    };
    locked = true;
    try { savePendingUnregister(sessionStorage, captured); }
    catch {
      storageError = 'The request could not be saved safely. Nothing was sent. Check the earlier request before unregistering.';
      return;
    }
    operation = captured;
    blockers = [];
    detail = null;
    const pending = unregisterWorkspaceRepository(fetch, workspaceId, captured.repositoryKey, captured.request);
    const key = JSON.stringify(captured);
    inFlight.set(key, pending);
    try { await receive(captured, pending, false); }
    finally { inFlight.delete(key); }
  }

  async function receive(captured: PendingUnregister, pending: Promise<RepositoryUnregisterResult>, revisit: boolean) {
    outcome = 'pending';
    const result = await pending;
    if (result.kind === 'unknown' || (result.kind === 'result' && !unregisterResponseMatches(captured, result.data))) {
      if (alive) outcome = 'unknown';
      return;
    }
    // 元のPOSTだけが確定できる。後続のGET、失権、清掃例外から結果を作り直さない。
    const confirmed = result.kind === 'result' ? result.data.outcome : result.kind;
    if (alive) {
      outcome = confirmed;
      if (result.kind === 'result') blockers = result.data.blockers;
    }
    try {
      if (!revisit) recordUnregisterOutcome(sessionStorage, captured, confirmed);
      if (!alive) return;
      clearPendingUnregister(sessionStorage, captured, confirmed);
    } catch {
      if (alive) storageError = 'Local cleanup could not be confirmed. Further unregister operations are on hold. Check with the Workspace administrator.';
      return;
    }
    if (confirmed === 'unregistered') {
      if (!revisit && canManage) await onUnregistered(captured.repositoryKey);
    } else {
      locked = false;
    }
  }
</script>

{#if storageError && (!restored || !selectedKey)}
  <p class="section-state error" role="alert">{storageError}</p>
{/if}
{#if restored && selectedKey}
  <section class="settings-repository-unregister" aria-labelledby="unregister-heading" bind:this={panel} tabindex="-1" aria-busy={inspection === 'loading' || outcome === 'pending'}>
    <h2 id="unregister-heading">{#if operation && (locked || !canManage)}Unregister request{:else}Unregister <code>{selectedKey}</code>{/if}</h2>
    {#if operation && operation.repositoryKey !== displayedKey}
      <p role="status">This request concerns a different Repository. Registration checks here apply to the original request’s Repository, not the one on this page.</p>
    {/if}
    {#if localOnly}
      <p role="status">Previous response recorded in this tab only, not verified with the server. Local cleanup is incomplete. Further unregister operations are on hold.</p>
    {/if}
    {#if outcome === 'pending'}
      <p role="status">Unregistering…</p>
    {:else if outcome === 'unknown'}
      <p role="alert">The original result is unknown. Do not send another request. Ask the Workspace administrator to investigate.</p>
    {:else if outcome === 'denied'}
      <p role="alert">Permission denied. The original request was refused. Ask the Workspace administrator to review your access.</p>
    {:else if outcome === 'rejected'}
      <p role="alert">The original request was rejected. It did not remove the registration.</p>
    {:else if outcome === 'blocked'}
      <p role="alert">References blocked the original request. It did not remove the registration.</p>
      {#if blockers.length && canManage}<ul>{#each blockers as blocker}<li>{unregisterBlockerAction(blocker)}</li>{/each}</ul>{/if}
    {:else if outcome === 'conflict'}
      <p role="alert">The registration changed, is no longer present, or the operation key conflicts. Nothing was removed by the original request.</p>
    {:else if outcome === 'unregistered'}
      <p role="status">The original registration was unregistered. A later registration under the same key is not affected.</p>
    {/if}
    {#if storageError}<p class="section-state error" role="alert">{storageError}</p>{/if}
    {#if operation && outcome !== 'pending'}
      <p>Checking the current registration cannot retrieve a receipt for the original request.</p>
    {/if}
    {#if inspection === 'loading'}
      <p role="status">Loading current registration…</p>
    {:else if inspection === 'absent'}
      <p role="status">No registration was found for this key.</p>
    {:else if inspection === 'denied'}
      <p role="alert">Current registration unavailable. Check your access.</p>
    {:else if inspection === 'unavailable'}
      <p role="alert">The current registration could not be verified.</p>
    {:else if operation && detail}
      <p role="status">{detail.registration_id === operation.request.expected_registration_id ? 'The current registration matches the original target.' : 'A different registration now uses this key.'}</p>
    {/if}
    {#if detail && !locked && detail.registration_id !== displayedRegistration}
      <p role="alert">The registration differs from the page details. Reload and review the new registration separately.</p>
    {/if}
    {#if canConfirm}
      <p>Remove only this Repository registration from this Workspace. Remote Git repositories, local source directories, Workdirs, SSH credentials and pinned host keys are not deleted.</p>
    {/if}
    <div class="settings-action-row">
      {#if canConfirm}
        <button class="repository-unregister-action" type="button" onclick={unregister}>Unregister Repository</button>
      {/if}
      {#if outcome !== 'pending' && inspection !== 'loading' && (operation || inspection !== 'idle')}
        <button type="button" onclick={() => inspect(selectedKey!)}>{locked || !canManage ? 'Check current registration' : 'Refresh registration'}</button>
      {/if}
      {#if !locked}<button type="button" onclick={close}>Cancel</button>{/if}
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
