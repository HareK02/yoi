<script lang="ts">
  import type {
    ConfirmRepositorySshHostTrustRequest,
    RepositorySshConnectionProbeRequest,
    RepositorySshConnectionProbeResponse
  } from '#lib/generated/repository-api.ts';
  import { onDestroy } from 'svelte';
  import {
    canonicalSshHostname,
    matchesSshHostKeyFingerprint,
    matchSshTrustConfirmation,
    repositorySshEndpoint,
    requestSshConnection
  } from '#lib/workspace/api/repository-ssh-connection.ts';
  import { formatDate, workspaceApiPath } from '#lib/workspace/api/http.ts';
  import { browserSession } from '#lib/workspace/auth/session-state.ts';
  import RepositoryUnregister from '#lib/workspace/repositories/RepositoryUnregister.svelte';
  import { parseRepositorySshConnectionProbeResponse } from '#lib/workspace/api/workspace-model.ts';
  import {
    changeRepositorySshProbeRuntime,
    RepositorySshProbeFence,
    type RepositorySshProbeOperation,
    repositorySshProbeRuntimes
  } from '#lib/workspace/repositories/ssh-connection.ts';
  import type { PageData as GeneratedPageData } from './$types';
  import type { ResolvedPageData } from '#lib/workspace/navigation/deferred.ts';
  type PageData = ResolvedPageData<GeneratedPageData>;

  let { data }: { data: PageData } = $props();
  function canUnregister() {
    return data.workspace.permissions.manage_repositories && data.workspace.workspace_id === data.workspaceId &&
      data.repository?.workspace_id === data.workspaceId && data.repository.item.repository_key === data.repositoryKey &&
      data.generation !== null && data.generation === browserSession.verifiedGeneration &&
      $browserSession.kind === 'ready' && $browserSession.value.authentication_reference === data.authentication;
  }

  let selectedRuntimeId = $state('');
  let probe = $state<RepositorySshConnectionProbeResponse | null>(null);
  let selectedHostKey = $state('');
  let pending = $state(false);
  let connectionMessage = $state<string | null>(null);
  const probeFence = new RepositorySshProbeFence();
  const probeRuntimes = $derived(data.runtimes?.workspace_id === data.workspaceId
    ? repositorySshProbeRuntimes(data.runtimes.items) : []);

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

  function canCheckSsh() {
    return data.workspace.permissions.manage_secrets && data.workspace.workspace_id === data.workspaceId &&
      data.repository?.workspace_id === data.workspaceId && data.repository.item.repository_key === data.repositoryKey &&
      data.repository.item.source.kind === 'ssh' && data.generation !== null &&
      data.generation === browserSession.verifiedGeneration && data.authentication !== null &&
      $browserSession.kind === 'ready' && $browserSession.value.authentication_reference === data.authentication;
  }

  function isCurrent(operation: RepositorySshProbeOperation) {
    return canCheckSsh() && probeRuntimes.some(runtime => runtime.runtime_id === operation.runtimeId) &&
      probeFence.isCurrent(operation, selectedRuntimeId);
  }

  $effect(() => {
    if (!canCheckSsh()) {
      selectRuntime('');
    } else if (!probeRuntimes.some(runtime => runtime.runtime_id === selectedRuntimeId)) {
      selectRuntime(probeRuntimes[0]?.runtime_id ?? '');
    }
  });
  onDestroy(() => { probeFence.enter(''); });

  const connectionTestPath = $derived(workspaceApiPath(
    data.workspaceId,
    `/repositories/${encodeURIComponent(data.repositoryKey)}/ssh-connection-test`
  ));

  async function runConnectionTest() {
    if (pending || !selectedRuntimeId) return;
    const operation = probeFence.capture(selectedRuntimeId);
    if (!isCurrent(operation)) return;
    const endpoint = repositorySshEndpoint(data.repository?.item.source.uri ?? '');
    if (!endpoint) {
      probe = null;
      selectedHostKey = '';
      connectionMessage = 'The Repository SSH endpoint could not be determined.';
      return;
    }
    pending = true;
    connectionMessage = null;
    probe = null;
    selectedHostKey = '';
    const body: RepositorySshConnectionProbeRequest = { runtime_id: operation.runtimeId };
    const workspaceId = data.workspaceId;
    const repositoryKey = data.repositoryKey;
    try {
      const result = await requestSshConnection<RepositorySshConnectionProbeResponse>(connectionTestPath, 'POST', body, async (value) => {
        const observation = parseRepositorySshConnectionProbeResponse(value);
        if (observation.workspace_id !== workspaceId || observation.repository_key !== repositoryKey ||
          observation.runtime_id !== operation.runtimeId || observation.port !== endpoint.port ||
          canonicalSshHostname(observation.hostname) !== endpoint.hostname) {
          return { kind: 'unknown', explanation: 'Response did not match the connection test.' };
        }
        // Match the saved host trust identifier form in repository_access::validate_identifier.
        if (!/^[A-Za-z0-9._-]{1,128}$/.test(observation.host_trust_id)) {
          return { kind: 'unknown', explanation: 'Response does not identify the SSH host trust record.' };
        }
        // The Runtime probe caps its candidate set at 32; bound local digest work too.
        if (observation.candidates.length < 1 || observation.candidates.length > 32) {
          return { kind: 'unknown', explanation: 'Response does not identify usable, distinct SSH host key candidates.' };
        }
        const keys = new Set<string>();
        const fingerprints = new Set<string>();
        for (const candidate of observation.candidates) {
          const key = candidate.host_key.trim();
          const fingerprint = candidate.fingerprint.trim();
          if (!key || !fingerprint || !candidate.algorithm.trim() || keys.has(key) || fingerprints.has(fingerprint)) {
            return { kind: 'unknown', explanation: 'Response does not identify usable, distinct SSH host key candidates.' };
          }
          keys.add(key);
          fingerprints.add(fingerprint);
        }
        const expected = observation.expected_host_key_fingerprint;
        const trustState = expected === null ? 'untrusted' :
          observation.candidates.some(candidate => candidate.fingerprint === expected) ? 'verified' : 'changed';
        if (expected?.trim() === '' || observation.trust_state !== trustState) {
          return { kind: 'unknown', explanation: 'Response does not identify a consistent SSH host trust state.' };
        }
        for (const candidate of observation.candidates) {
          if (!(await matchesSshHostKeyFingerprint(candidate))) {
            return { kind: 'unknown', explanation: 'Response does not identify SSH host keys with matching fingerprints.' };
          }
        }
        return { kind: 'confirmed', value: observation };
      });
      if (!isCurrent(operation)) return;
      if (result.kind !== 'confirmed') {
        connectionMessage = `SSH connection test not confirmed. ${result.explanation}`;
        return;
      }
      probe = result.value;
      selectedHostKey = (result.value.trust_state === 'verified'
        ? result.value.candidates.find(candidate => candidate.fingerprint === result.value.expected_host_key_fingerprint)
        : result.value.candidates[0])?.host_key ?? '';
      connectionMessage = probe.trust_state === 'verified'
        ? 'The observed SSH host key matches the Workspace trust record. This check does not confirm a previous save request.'
        : 'Review the observed fingerprint before trusting this SSH host.';
    } finally {
      if (isCurrent(operation)) pending = false;
    }
  }

  async function confirmHostTrust() {
    if (pending || !probe || probe.trust_state === 'verified' || probe.runtime_id !== selectedRuntimeId) return;
    const candidate = probe.candidates.find(candidate => candidate.host_key === selectedHostKey);
    if (!candidate) return;
    const operation = probeFence.capture(selectedRuntimeId);
    if (!isCurrent(operation)) return;
    const observation = probe;
    const body: ConfirmRepositorySshHostTrustRequest = {
      operation_id: `repository-ssh-confirm-${crypto.randomUUID()}`,
      runtime_id: operation.runtimeId,
      host_key: candidate.host_key,
      expected_host_key_fingerprint: observation.expected_host_key_fingerprint
    };
    pending = true;
    connectionMessage = null;
    try {
      const result = await requestSshConnection(connectionTestPath, 'PUT', body, (value) => matchSshTrustConfirmation(value, {
        operation_id: body.operation_id,
        workspace_id: observation.workspace_id,
        repository_key: observation.repository_key,
        runtime_id: operation.runtimeId,
        host_trust_id: observation.host_trust_id,
        hostname: canonicalSshHostname(observation.hostname),
        port: observation.port,
        host_key: candidate.host_key,
        fingerprint: candidate.fingerprint
      }));
      if (!isCurrent(operation)) return;
      if (result.kind === 'confirmed') {
        probe = { ...observation, trust_state: 'verified' };
        connectionMessage = 'SSH host trust saved. Future connections must present this key.';
        return;
      }
      probe = null;
      selectedHostKey = '';
      connectionMessage = result.kind === 'rejected' || result.kind === 'denied'
        ? `SSH host trust confirmation was rejected. ${result.explanation}`
        : `SSH host trust save outcome is unknown. ${result.explanation} Do not resend to verify. If you have permission, Repository access shows current trust, not the outcome of this request.`;
    } finally {
      if (isCurrent(operation)) pending = false;
    }
  }
</script>

<svelte:head>
  <title>{data.repository?.item.repository_key ?? data.repositoryKey} · Repository</title>
</svelte:head>

{#key JSON.stringify([data.workspaceId, data.repositoryKey, data.repository?.registration_id, data.generation, data.authentication])}
  <RepositoryUnregister
    workspaceId={data.workspaceId}
    repositoryKey={data.repositoryKey}
    registration={data.repository?.registration_id ?? null}
    authentication={data.authentication}
    canManage={canUnregister}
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
    {#if !canCheckSsh()}
      <p class="section-state">Current Workspace permission to manage repository secrets is required.</p>
    {:else if data.runtimesError}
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

    {#if canCheckSsh() && probe}
      <p><strong>{probe.hostname}:{probe.port}</strong> · {probe.trust_state}</p>
      {#each probe.candidates as candidate}
        <label class="repository-host-key-candidate">
          <input type="radio" name="repository-host-key" bind:group={selectedHostKey} value={candidate.host_key} disabled={pending || probe.trust_state === 'verified'} />
          <span><code>{candidate.algorithm}</code> <code>{candidate.fingerprint}</code></span>
        </label>
      {/each}
      {#if probe.trust_state !== 'verified'}
        <button type="button" class="danger" disabled={pending || !selectedHostKey} onclick={() => void confirmHostTrust()}>
          Confirm and trust selected host key
        </button>
      {/if}
    {/if}
    {#if canCheckSsh() && connectionMessage}<p role="status" class="section-state" class:error={probe === null}>{connectionMessage}</p>{/if}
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
