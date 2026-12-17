<script module lang="ts">
  import type { RepositoryUnregisterResult } from '#lib/workspace/api/repositories.ts';
  import { SvelteMap } from 'svelte/reactivity';
  import { savedUnregisterTarget } from './unregister.ts';

  // SPA再入でも同じ登録世代だけを保護する。storageの旧保留は初回だけ取り込み、
  // 確定後に清掃できなかった値で同じ操作を再び不明にしない。
  type Guard = 'unknown' | { authentication: string; response: Promise<RepositoryUnregisterResult> };
  const workspaces = new Map<string, SvelteMap<string, Guard>>();
  function guardsFor(workspaceId: string) {
    let guards = workspaces.get(workspaceId);
    if (!guards) {
      guards = new SvelteMap();
      const saved = savedUnregisterTarget(workspaceId);
      if (saved) guards.set(saved, 'unknown');
      workspaces.set(workspaceId, guards);
    }
    return guards;
  }
</script>

<script lang="ts">
  import { goto } from '$app/navigation';
  import { navigating } from '$app/state';
  import { onMount, tick } from 'svelte';
  import { workspaceRoute } from '#lib/workspace/api/http.ts';
  import { inspectUnregisterTarget, unregisterWorkspaceRepository } from '#lib/workspace/api/repositories.ts';
  import FailureNotice from '#lib/workspace/failure/FailureNotice.svelte';
  import {
    clearPendingUnregister, savePendingUnregister, unregisterBlockerAction,
    unregisterResponseMatches, unregisterTarget, validUnregisterId,
  } from './unregister.ts';

  let { workspaceId, repositoryKey, registration, authentication, canManage }: {
    workspaceId: string;
    repositoryKey: string;
    registration: string | null;
    authentication: string | null;
    canManage: () => boolean;
  } = $props();

  const list = $derived(workspaceRoute(workspaceId, '/settings/repositories'));
  const target = $derived(registration && unregisterTarget(repositoryKey, registration));
  let guards = $state.raw<SvelteMap<string, Guard>>();
  const guard = $derived(target ? guards?.get(target) : undefined);
  let phase = $state<'idle' | 'checking' | 'ready' | 'denied' | 'removed'>('idle');
  let failure = $state.raw<{ explanation: string; supplements?: string[] } | null>(null);
  let panel = $state<HTMLElement>();
  let trigger = $state<HTMLButtonElement>();
  const allowed = $derived(authentication !== null && canManage() && validUnregisterId(registration));
  const confirming = $derived(phase === 'checking' || phase === 'ready');

  onMount(() => {
    guards = guardsFor(workspaceId);
    if (guard && guard !== 'unknown' && guard.authentication === authentication && allowed) {
      void receive(guard.response);
    }
    return () => { guards = undefined; };
  });

  function current() {
    return guards && canManage() && !navigating.to;
  }

  async function inspect() {
    if (!current() || !allowed || guard || phase !== 'idle') return;
    phase = 'checking';
    failure = null;
    void tick().then(() => panel?.focus());
    const { data, status } = await inspectUnregisterTarget(fetch, workspaceId, repositoryKey);
    if (!current()) {
      phase = 'idle';
      return;
    }
    if (data?.workspace_id === workspaceId && data.item.repository_key === repositoryKey &&
        data.registration_id === registration) {
      phase = 'ready';
      return;
    }
    const denied = status === 401 || status === 403;
    phase = denied ? 'denied' : 'idle';
    failure = { explanation: denied ? 'Could not verify access to this registration.' :
      data ? 'The registration differs from the page details. Nothing was sent.' :
      'The current registration could not be verified. Nothing was sent.' };
    await tick();
    trigger?.focus();
  }

  async function close() {
    phase = 'idle';
    await tick();
    trigger?.focus();
  }

  function unregister() {
    const pending = guards;
    const id = target;
    if (!pending || !id || !registration || !authentication || !current() || phase !== 'ready' || pending.has(id)) return;
    const captured = {
      workspaceId, repositoryKey,
      request: { expected_registration_id: registration, operation_key: crypto.randomUUID() },
    };
    phase = 'idle';
    savePendingUnregister(captured);
    const response = unregisterWorkspaceRepository(fetch, workspaceId, repositoryKey, captured.request).then((result): RepositoryUnregisterResult => {
      // 破棄・再入にかかわらず元のPOSTだけが保留を解消できる。
      if (result.kind === 'unknown' || (result.kind === 'result' && !unregisterResponseMatches(captured, result.data))) {
        pending.set(id, 'unknown');
        return { kind: 'unknown' };
      }
      pending.delete(id);
      clearPendingUnregister(captured);
      return result;
    });
    pending.set(id, { authentication, response });
    void receive(response);
  }

  async function receive(response: Promise<RepositoryUnregisterResult>) {
    const result = await response;
    if (!current() || result.kind === 'unknown') return;
    if (result.kind === 'denied') {
      phase = 'denied';
      failure = { explanation: 'Permission denied. The unregister request was refused.' };
    } else if (result.kind === 'rejected') {
      failure = { explanation: 'The unregister request was rejected.' };
    } else if (result.kind === 'result') {
      if (result.data.outcome === 'blocked') {
        failure = { explanation: 'References blocked unregistering this Repository.', supplements: result.data.blockers.map(unregisterBlockerAction) };
      } else if (result.data.outcome === 'conflict') {
        failure = { explanation: 'The registration changed, is no longer present, or the operation key conflicts. Nothing was removed.' };
      } else {
        phase = 'removed';
        try { await goto(list, { invalidateAll: true }); }
        catch { failure = { explanation: 'The Repository was unregistered, but navigation to Repository registrations failed.' }; }
      }
    }
    await tick();
    trigger?.focus();
  }
</script>

<nav class="repository-registration-navigation" aria-label="Repository registration">
  <a href={list}>Repository registrations</a>
  {#if allowed && guards && !guard && phase !== 'denied' && phase !== 'removed'}
    <button bind:this={trigger} id="unregister-repository" class="workspace-secondary-button" type="button" disabled={confirming} aria-expanded={confirming} onclick={inspect}>Unregister Repository…</button>
  {/if}
</nav>
{#if allowed}
  {#if guard && guard !== 'unknown'}
    <p role="status">Unregistering…</p>
  {:else if guard === 'unknown'}
    <FailureNotice title="Unregister result unknown" failure={{ explanation: 'No matching response could be verified. Do not submit another unregister request.', compensation: [], supplements: [], details: [] }} />
  {:else if failure}
    <FailureNotice title={phase === 'removed' ? 'Navigation failed' : 'Unregister failed'} failure={{ compensation: [], supplements: [], details: [], ...failure }} />
  {:else if confirming}
    <section class="settings-repository-unregister" aria-labelledby="unregister-heading" bind:this={panel} tabindex="-1" aria-busy={phase === 'checking'}>
      <h2 id="unregister-heading">Unregister <code>{repositoryKey}</code></h2>
      {#if phase === 'checking'}
        <p role="status">Loading current registration…</p>
      {:else}
        <p>Remove only this Repository registration from this Workspace. Remote Git repositories, local source directories, Workdirs, SSH credentials and pinned host keys are not deleted.</p>
        <div class="settings-action-row">
          <button class="repository-unregister-action" type="button" onclick={unregister}>Unregister Repository</button>
          <button type="button" onclick={close}>Cancel</button>
        </div>
      {/if}
    </section>
  {/if}
{/if}

<style>
  .repository-registration-navigation {
    display: flex;
    align-items: center;
    justify-content: space-between;
    flex-wrap: wrap;
    gap: var(--space-3);
    margin-block-end: var(--space-4);
  }
  .repository-registration-navigation a {
    color: var(--text-strong);
    text-underline-offset: 0.15em;
  }
  .repository-registration-navigation a:focus-visible {
    outline: 2px solid var(--accent);
    outline-offset: 2px;
  }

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
  .settings-repository-unregister p {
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
</style>
