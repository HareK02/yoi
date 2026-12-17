<script module lang="ts">
  import { SvelteMap } from 'svelte/reactivity';
  import type { Creation } from './creation.ts';

  // Workspace再取得失敗でlayoutが子を破棄する。タブ内で直近の要求だけを保持し、
  // 入力したsource、応答本文や権限を保存しない。一覧の同名行は作成の証拠ではない。
  const creations = new SvelteMap<string, Creation>();
</script>

<script lang="ts">
  import { browserSession } from '#lib/workspace/auth/session-state.ts';
  import { creationOutcome } from './creation.ts';
  import { refreshPageData } from '#lib/workspace/navigation/refresh.ts';
  import { workspaceRoute } from '#lib/workspace/api/http.ts';
  import { createWorkspaceRepository } from '#lib/workspace/api/repositories.ts';
  import { onMount } from 'svelte';
  import { takeUnregisteredNotice } from '#lib/workspace/repositories/unregister.ts';
  import type {
    CreateWorkspaceRepositoryRequest,
    RepositorySourceKind,
  } from '#lib/generated/repository-api.ts';
  import type { PageData as GeneratedPageData } from './$types';
  import type { ResolvedPageData } from '#lib/workspace/navigation/deferred.ts';
  type PageData = ResolvedPageData<GeneratedPageData>;

  let { data }: { data: PageData } = $props();

  function sourceLabel(kind: RepositorySourceKind): string {
    if (kind === 'local_path' || kind === 'file') return 'Local';
    if (kind === 'invalid') return 'Invalid';
    return 'Remote Git';
  }

  let generation = $state(browserSession.verifiedGeneration);
  function checkSession() {
    generation = browserSession.verifiedGeneration;
  }
  // 送信元が破棄された場合も含め、結果を読むたびに受け手でstampを照合する。
  // 通知より先に応答が届く場合、購読で得た世代だけでは判定できない。
  const { authenticated, canManageRepositories, creation } = $derived.by(() => {
    const latest = creations.get(data.workspaceId);
    const authenticated = generation !== null && generation === data.generation &&
      browserSession.verifiedGeneration === generation && data.authentication !== null &&
      $browserSession.kind === 'ready' && $browserSession.value.authentication_reference === data.authentication &&
      data.workspaceId === data.workspace.workspace_id;
    const canManageRepositories = authenticated && data.workspace.permissions.manage_repositories;
    const creation = canManageRepositories && latest?.authentication === data.authentication ? latest : null;
    return { authenticated, canManageRepositories, creation };
  });
  const pending = $derived(creation?.kind === 'pending');
  let repositoryKey = $state('');
  const uncertainKey = $derived(creation?.kind === 'unknown' && creation.key === repositoryKey);
  const listUnavailable = $derived(!data.repositories || data.repositories.workspace_id !== data.workspaceId);
  const canManageAccess = $derived(data.workspace.permissions.manage_secrets);
  let showAddRepository = $state(false);
  let source = $state('');
  let defaultRef = $state('');
  let active = false;
  let completionMessage = $state<string | null>(null);
  let refreshError = $state(false);
  let refreshingList = $state(false);

  async function retryList(): Promise<void> {
    if (!active || refreshingList || pending) return;
    refreshingList = true;
    try {
      await refreshPageData();
      refreshError = false;
    } catch { refreshError = true; }
    finally { refreshingList = false; }
  }

  onMount(() => {
    active = true;
    const unsubscribe = browserSession.subscribe(checkSession);
    const key = takeUnregisteredNotice(data.workspaceId);
    if (key) completionMessage = `${key}: the saved registration was unregistered. A later registration under the same key is not affected. No Git, source directory, Workdir or SSH resources were deleted.`;
    return () => { active = false; unsubscribe(); };
  });

  async function addRepository(event: SubmitEvent): Promise<void> {
    event.preventDefault();
    checkSession();
    const { workspaceId, authentication } = data;
    if (!active || !authentication || pending || refreshingList || uncertainKey || !canManageRepositories) return;
    const request: CreateWorkspaceRepositoryRequest = {
      repository_key: repositoryKey,
      source,
      default_ref: defaultRef || null,
    };
    const attempt: Creation = { key: repositoryKey, authentication, kind: 'pending' };
    creations.set(workspaceId, attempt);
    const result = await createWorkspaceRepository(fetch, workspaceId, request);
    if (creations.get(workspaceId) !== attempt) return;
    const kind = creationOutcome(workspaceId, request.repository_key, result);
    creations.set(workspaceId, { ...attempt, kind });
    if (!active || data.workspaceId !== workspaceId || !canManageRepositories) return;
    if (kind === 'invalid' || kind === 'conflict') return;
    repositoryKey = '';
    source = '';
    defaultRef = '';
    showAddRepository = false;
    if (kind !== 'unknown') await retryList();
  }
</script>

<svelte:head>
  <title>Repositories · Settings · Yoi Workspace</title>
  <meta name="description" content="Workspace Repository resources" />
</svelte:head>

<section class="repositories-page" aria-labelledby="repositories-heading">
  {#if !authenticated}
    <h1 id="repositories-heading">Repositories</h1>
    <p role="status">Refresh to verify your current access.</p>
    {#if refreshError}<p role="alert">Access could not be verified.</p>{/if}
    <div>
      <button class="workspace-secondary-button" type="button" disabled={refreshingList} onclick={retryList}>
        {refreshingList ? 'Refreshing…' : 'Refresh access'}
      </button>
    </div>
  {:else}
  <header class="page-header-row">
    <div>
      <h1 id="repositories-heading">Repositories</h1>
    </div>
    <div class="settings-repository-page-actions">
      {#if canManageAccess}
        <a class="inline-link" href={workspaceRoute(data.workspaceId, '/settings/repository-access')}>Shared Repository Access</a>
      {/if}
      {#if canManageRepositories}
        <button class="workspace-secondary-button" type="button" aria-expanded={showAddRepository} aria-controls="add-repository-form" disabled={pending || refreshingList} onclick={() => showAddRepository = !showAddRepository}>
          {showAddRepository ? 'Close form' : 'Add Repository'}
        </button>
      {/if}
    </div>
  </header>

  {#if showAddRepository && canManageRepositories}
    <form id="add-repository-form" class="settings-repository-form" onsubmit={addRepository}>
      <h2>Add Repository</h2>
      <div class="settings-form-grid">
        <label>
          Repository key
          <input disabled={pending} bind:value={repositoryKey} required pattern="[a-z0-9]|[a-z0-9][a-z0-9\-]*[a-z0-9]" maxlength="64" autocomplete="off" />
          <small>1–64 lowercase letters, digits, or hyphens; no leading or trailing hyphen.</small>
        </label>
        <label class="settings-form-field-wide">
          Source
          <input disabled={pending} bind:value={source} required autocomplete="off" placeholder="/absolute/path or ssh://git@example.test/org/repository.git" />
          <small>Registration validates the source without accessing the filesystem or network.</small>
        </label>
        <label>
          Default ref
          <input disabled={pending} bind:value={defaultRef} maxlength="512" autocomplete="off" placeholder="main" />
        </label>
      </div>
      <p class="status-message">
        SSH credentials and pinned host keys are managed separately in
        <a class="inline-link" href={workspaceRoute(data.workspaceId, '/settings/repository-access')}>Repository Access</a>.
      </p>
      <div class="settings-action-row">
        <button type="submit" disabled={pending || refreshingList || uncertainKey}>{pending ? 'Adding…' : 'Add Repository'}</button>
        <button type="button" disabled={pending} onclick={() => showAddRepository = false}>Cancel</button>
      </div>
    </form>
  {/if}

  {#if creation}
    <p class="creation" role={['unknown', 'invalid', 'denied', 'conflict'].includes(creation.kind) ? 'alert' : 'status'}>
      <code>{creation.key}</code>:
      {#if creation.kind === 'created'}Repository created.
      {:else if creation.kind === 'existing'}A matching registration already existed.
      {:else if creation.kind === 'unknown'}Creation outcome unknown. Check the current registration without resubmitting.
      {:else if creation.kind === 'denied'}Registration denied. Check your access.
      {:else if creation.kind === 'invalid'}Registration rejected. Check the key, source and default ref.
      {:else if creation.kind === 'conflict'}Registration rejected. This key has a different registration.
      {:else}Registering…{/if}
    </p>
  {/if}
  {#if completionMessage}<p role="status">{completionMessage}</p>{/if}
  {#if creation && !pending && !refreshError && !listUnavailable}
    <div>
      <button class="workspace-secondary-button" type="button" disabled={refreshingList} onclick={retryList}>Refresh list</button>
    </div>
  {/if}
  {#if refreshingList}
    <p role="status">Refreshing repository list…</p>
  {/if}
  {#if refreshError || listUnavailable || !data.repositories}
    <p role="alert" class="section-state error">
      {refreshError ? 'The repository list could not be refreshed.' : 'Repository list unavailable.'}
      {#if !refreshError && data.repositoriesStatus} (HTTP {data.repositoriesStatus}){/if}
    </p>
    <div>
      <button class="workspace-secondary-button" type="button" disabled={refreshingList || pending} onclick={retryList}>Retry list</button>
    </div>
  {:else if data.repositories.items.length === 0}
    <p class="section-state">{creation ? 'No Repositories in the last loaded list.' : 'No Repositories are registered.'}</p>
  {:else}
    <!-- svelte-ignore a11y_no_noninteractive_tabindex (Keyboard users must be able to scroll this bounded comparison table.) -->
    <div class="settings-repository-table-wrap" role="region" aria-label="Registered Repositories" tabindex="0">
      <table class="settings-repository-table">
        <thead>
          <tr>
            <th scope="col">Repository</th>
            <th scope="col">Source</th>
            <th scope="col">Default ref</th>
          </tr>
        </thead>
        <tbody>
          {#each data.repositories.items as repository (repository.repository_key)}
            <tr>
              <th scope="row">
                <div class="settings-repository-cell">
                  <a class="inline-link" href={workspaceRoute(data.workspaceId, `/repositories/${encodeURIComponent(repository.repository_key)}`)}>
                    <code>{repository.repository_key}</code>
                  </a>
                  <small>{sourceLabel(repository.source.kind)}{repository.observed_status === 'invalid' ? ' · Invalid source' : ''}</small>
                </div>
              </th>
              <td><code>{repository.source.uri}</code></td>
              <td><code>{repository.default_selector ?? '—'}</code></td>
            </tr>
          {/each}
        </tbody>
      </table>
    </div>
  {/if}
  {/if}
</section>

<style>
  .creation { margin: 0; overflow-wrap: anywhere; }
</style>
