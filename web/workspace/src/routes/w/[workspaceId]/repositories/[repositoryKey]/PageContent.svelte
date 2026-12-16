<script lang="ts">
  import type {
    ConfirmRepositorySshHostTrustRequest,
    RepositorySshConnectionProbeRequest,
    RepositorySshConnectionProbeResponse
  } from '#lib/generated/repository-api.ts';
  import { parseRepositorySshHostTrust } from '#lib/workspace/api/repository-access.ts';
  import { formatDate, workspaceApiPath, workspaceRoute } from '#lib/workspace/api/http.ts';
  import { goto } from '$app/navigation';
  import RepositoryUnregister from '#lib/workspace/repositories/RepositoryUnregister.svelte';
  import { recordUnregisteredNotice } from '#lib/workspace/repositories/unregister.ts';
  import { parseRepositorySshConnectionProbeResponse } from '#lib/workspace/api/workspace-model.ts';
  import {
    changeRepositorySshProbeRuntime,
    RepositorySshProbeFence,
    repositorySshProbeRuntimes
  } from '#lib/workspace/repositories/ssh-connection.ts';
  import type { PageData as GeneratedPageData } from './$types';
  import type { ResolvedPageData } from '#lib/workspace/navigation/deferred.ts';
  type PageData = ResolvedPageData<GeneratedPageData>;

  let { data }: { data: PageData } = $props();
  let selectedUnregisterKey = $state<string | null>(null);
  let unregisterLocked = $state(true);
  let registrationRemoved = $state(false);
  let navigationError = $state<string | null>(null);
  const canUnregister = $derived(data.workspace.permissions.manage_repositories);
  async function unregistered(key: string): Promise<void> {
    registrationRemoved = true;
    recordUnregisteredNotice(data.workspace.workspace_id, key);
    try {
      await goto(workspaceRoute(data.workspace.workspace_id, '/settings/repositories'), { invalidateAll: true });
    } catch {
      navigationError = 'The saved registration was unregistered, but navigation failed. Open Repository registrations to see current registrations; a later registration under the same key is not affected.';
    }
  }
  function closeUnregister() {
    document.getElementById('unregister-repository')?.focus();
  }

  let selectedRuntimeId = $state('');
  let probe = $state<RepositorySshConnectionProbeResponse | null>(null);
  let selectedHostKey = $state('');
  let pending = $state(false);
  let connectionMessage = $state<string | null>(null);
  const probeFence = new RepositorySshProbeFence();
  const probeRuntimes = $derived(data.runtimes ? repositorySshProbeRuntimes(data.runtimes.items) : []);

  function selectRuntime(runtimeId: string) {
    const selection = changeRepositorySshProbeRuntime(
      selectedRuntimeId,
      runtimeId,
      probe,
      selectedHostKey
    );
    if (!selection.changed) return;
    selectedRuntimeId = selection.runtimeId;
    probe = selection.probe;
    selectedHostKey = selection.selectedHostKey;
    probeFence.enter(runtimeId);
    connectionMessage = null;
    pending = false;
  }

  $effect(() => {
    if (!selectedRuntimeId) {
      selectRuntime(probeRuntimes[0]?.runtime_id ?? '');
    }
  });

  async function requestConnectionTest(method: 'POST' | 'PUT', body: unknown): Promise<unknown> {
    const response = await fetch(
      workspaceApiPath(
        data.repository?.workspace_id ?? '',
        `/repositories/${encodeURIComponent(data.repositoryKey)}/ssh-connection-test`
      ),
      {
        method,
        headers: { accept: 'application/json', 'content-type': 'application/json' },
        body: JSON.stringify(body)
      }
    );
    const value = await response.json();
    if (!response.ok) {
      const record = value && typeof value === 'object' ? value as Record<string, unknown> : null;
      throw new Error(typeof record?.message === 'string' ? record.message : `SSH connection test failed with status ${response.status}`);
    }
    return value;
  }

  async function runConnectionTest() {
    const operation = probeFence.capture(selectedRuntimeId);
    pending = true;
    connectionMessage = null;
    probe = null;
    selectedHostKey = '';
    try {
      const body: RepositorySshConnectionProbeRequest = { runtime_id: operation.runtimeId };
      const nextProbe = parseRepositorySshConnectionProbeResponse(await requestConnectionTest('POST', body));
      if (!probeFence.isCurrent(operation, selectedRuntimeId)) return;
      if (nextProbe.runtime_id !== operation.runtimeId) {
        throw new Error('SSH connection test returned a different Runtime');
      }
      probe = nextProbe;
      selectedHostKey = probe.candidates[0]?.host_key ?? '';
      connectionMessage = probe.trust_state === 'verified'
        ? 'The observed SSH host key matches the Workspace trust record.'
        : 'Review the observed fingerprint before trusting this SSH host.';
    } catch (error) {
      if (!probeFence.isCurrent(operation, selectedRuntimeId)) return;
      connectionMessage = error instanceof Error ? error.message : 'SSH connection test failed';
    } finally {
      if (probeFence.isCurrent(operation, selectedRuntimeId)) pending = false;
    }
  }

  async function confirmHostTrust() {
    if (!probe || !selectedHostKey || probe.runtime_id !== selectedRuntimeId) return;
    const operation = probeFence.capture(selectedRuntimeId);
    pending = true;
    connectionMessage = null;
    try {
      const body: ConfirmRepositorySshHostTrustRequest = {
        operation_id: `repository-ssh-confirm-${crypto.randomUUID()}`,
        runtime_id: operation.runtimeId,
        host_key: selectedHostKey,
        expected_host_key_fingerprint: probe.expected_host_key_fingerprint
      };
      parseRepositorySshHostTrust(await requestConnectionTest('PUT', body));
      if (!probeFence.isCurrent(operation, selectedRuntimeId)) return;
      probe = { ...probe, trust_state: 'verified' };
      connectionMessage = 'SSH host trust saved. Future connections must present this key.';
    } catch (error) {
      if (!probeFence.isCurrent(operation, selectedRuntimeId)) return;
      connectionMessage = error instanceof Error ? error.message : 'Failed to save SSH host trust';
    } finally {
      if (probeFence.isCurrent(operation, selectedRuntimeId)) pending = false;
    }
  }
</script>

<svelte:head>
  <title>{data.repository?.item.repository_key ?? data.repositoryKey} · Repository</title>
</svelte:head>

<nav class="repository-registration-navigation" aria-label="Repository registration">
  <a href={workspaceRoute(data.workspace.workspace_id, '/settings/repositories')}>Repository registrations</a>
  {#if data.repository && canUnregister && !registrationRemoved}
    <button id="unregister-repository" class="workspace-secondary-button" type="button" disabled={unregisterLocked} aria-expanded={selectedUnregisterKey !== null} onclick={() => selectedUnregisterKey = data.repository!.item.repository_key}>Unregister Repository…</button>
  {/if}
</nav>
{#if navigationError}<p role="alert">{navigationError}</p>{/if}
{#key data.workspace.workspace_id}
  <RepositoryUnregister
    workspaceId={data.workspace.workspace_id}
    displayedKey={data.repositoryKey}
    displayedRegistration={data.repository?.registration_id ?? null}
    canManage={canUnregister}
    bind:selectedKey={selectedUnregisterKey}
    bind:locked={unregisterLocked}
    onUnregistered={unregistered}
    onClose={closeUnregister}
  />
{/key}

<section class="card repository-detail-card">
  <h2>Repository</h2>
  {#if data.repository}
    {@const git = data.repository.item.git}
    {@const warnings = data.repository.item.diagnostics ?? []}
    {@const branchFailed = warnings.some(d => d.code === 'repository_git_branch_unavailable')}
    {@const remotesFailed = warnings.some(d => d.code === 'repository_git_remotes_unavailable')}
    <div class="repository-detail-heading">
      <div>
        <h3>{data.repository.item.repository_key}</h3>
      </div>
      <span class="status-pill" class:warn={data.repository.item.observed_status !== 'ready'}>{data.repository.item.observed_status}</span>
    </div>
    <dl>
      <div>
        <dt>Kind</dt>
        <dd>{data.repository.item.kind}</dd>
      </div>
      <div>
        <dt>Provider</dt>
        <dd>{data.repository.item.provider}</dd>
      </div>
      <div>
        <dt>Source</dt>
        <dd>{data.repository.item.source.kind} · {data.repository.item.source.uri}</dd>
      </div>
      <div>
        <dt>Repository access</dt>
        <dd><a href={`/w/${encodeURIComponent(data.workspace.workspace_id)}/settings/repository-access`}>Manage SSH credentials and pinned host keys</a></dd>
      </div>
      <div>
        <dt>Source fingerprint</dt>
        <dd>{data.repository.item.source_fingerprint}</dd>
      </div>
      <div>
        <dt>Observed</dt>
        <dd>{data.repository.item.observed_at ?? 'not observed'}</dd>
      </div>
      <div>
        <dt>Record authority</dt>
        <dd>{data.repository.item.record_authority}</dd>
      </div>
      <div>
        <dt>Default selector</dt>
        <dd>{data.repository.item.default_selector ?? 'none configured'}</dd>
      </div>
      <div>
        <dt>Branch</dt>
        <dd>{!git || branchFailed ? 'unknown' : git.branch ?? 'detached HEAD'}</dd>
      </div>
      <div>
        <dt>Remotes</dt>
        <dd>{!git || remotesFailed ? 'unknown' : git.remotes.length || 'none'}</dd>
      </div>
      <div>
        <dt>HEAD</dt>
        <dd><code>{git?.head ?? 'unknown'}</code></dd>
      </div>
      <div>
        <dt>Dirty</dt>
        <dd>{!git ? 'unknown' : git.dirty ? 'yes' : 'no'}</dd>
      </div>
    </dl>
    {#if warnings.length > 0}
      <ul class="diagnostics" aria-label="Repository diagnostics">
        {#each warnings as diagnostic}
          <li><code>{diagnostic.code}</code>: {diagnostic.message}</li>
        {/each}
      </ul>
    {/if}
  {:else if data.repositoryError}
    <p class="error">{data.repositoryError}</p>
  {:else}
    <p>Loading repository…</p>
  {/if}
</section>

{#if data.repository?.item.source.kind === 'ssh'}
  <section class="card repository-detail-card">
    <h2>SSH connection test</h2>
    <p>Observe the SSH host key from the same Runtime that will clone this Repository. Nothing is trusted until you confirm a fingerprint below.</p>
    {#if data.runtimesError}
      <p class="section-state error">{data.runtimesError}</p>
    {:else if data.runtimes}
      <label>
        <span>Runtime</span>
        <select value={selectedRuntimeId} onchange={(event) => selectRuntime(event.currentTarget.value)}>
          {#each probeRuntimes as runtime}
            <option value={runtime.runtime_id}>{runtime.label} · {runtime.runtime_id}</option>
          {/each}
        </select>
      </label>
      {#if probeRuntimes.length === 0}
        <p class="section-state error">No configured remote Runtime is available for this connection test.</p>
      {/if}
      <button type="button" disabled={pending || !selectedRuntimeId} onclick={() => void runConnectionTest()}>
        {pending ? 'Checking…' : 'Check SSH connection'}
      </button>
    {/if}

    {#if probe}
      <p><strong>{probe.hostname}:{probe.port}</strong> · {probe.trust_state}</p>
      {#each probe.candidates as candidate}
        <label class="repository-host-key-candidate">
          <input type="radio" name="repository-host-key" bind:group={selectedHostKey} value={candidate.host_key} />
          <span><code>{candidate.algorithm}</code> <code>{candidate.fingerprint}</code></span>
        </label>
      {/each}
      {#if probe.trust_state !== 'verified'}
        <button type="button" class="danger" disabled={pending || !selectedHostKey} onclick={() => void confirmHostTrust()}>
          Confirm and trust selected host key
        </button>
      {/if}
    {/if}
    {#if connectionMessage}<p class="section-state" class:error={probe === null}>{connectionMessage}</p>{/if}
  </section>
{/if}

<section class="card repository-log-card">
  <h2>Recent commits</h2>
  {#if data.repositoryLog}
    {#if data.repositoryLog.items.length === 0}
      <p>No recent commits are available.</p>
    {:else}
      <div class="commit-list">
        {#each data.repositoryLog.items as commit}
          <article class="commit-card">
            <strong>{commit.summary}</strong>
            <span><code>{commit.short_hash}</code> · {commit.author_name} · {formatDate(commit.author_date)}</span>
          </article>
        {/each}
      </div>
    {/if}
    {#if data.repositoryLog.diagnostics.length > 0}
      <ul class="diagnostics" aria-label="Repository log diagnostics">
        {#each data.repositoryLog.diagnostics as diagnostic}
          <li><code>{diagnostic.code}</code>: {diagnostic.message}</li>
        {/each}
      </ul>
    {/if}
  {:else if data.repositoryLogError}
    <p class="error">{data.repositoryLogError}</p>
  {:else}
    <p>Loading repository commits…</p>
  {/if}
</section>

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
</style>
