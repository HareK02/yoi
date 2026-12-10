<script lang="ts">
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

  const canManageRepositories = $derived(data.workspace.permissions.manage_repositories);
  const canManageAccess = $derived(data.workspace.permissions.manage_secrets);
  let showAddRepository = $state(false);
  let repositoryKey = $state('');
  let source = $state('');
  let defaultRef = $state('');
  let pending = $state(false);
  let requestError = $state<string | null>(null);
  let completionMessage = $state<string | null>(null);
  let refreshError = $state<string | null>(null);
  let refreshingList = $state(false);

  async function retryList(): Promise<void> {
    if (refreshingList) return;
    refreshingList = true;
    refreshError = null;
    try { await refreshPageData(); }
    catch { refreshError = 'Repositories could not be refreshed. Retry this page.'; }
    finally { refreshingList = false; }
  }

  onMount(() => {
    const key = takeUnregisteredNotice(data.workspaceId);
    if (key) completionMessage = `${key}: the saved registration was unregistered. A later registration under the same key is not affected. No Git, source directory, Workdir or SSH resources were deleted.`;
  });

  async function addRepository(event: SubmitEvent): Promise<void> {
    event.preventDefault();
    if (pending || !canManageRepositories) return;
    pending = true;
    requestError = null;
    const request: CreateWorkspaceRepositoryRequest = {
      repository_key: repositoryKey,
      source,
      default_ref: defaultRef || null,
    };
    const result = await createWorkspaceRepository(fetch, data.workspaceId, request);
    if (result.data === null) {
      requestError = result.error ?? 'Repository creation failed';
      pending = false;
      return;
    }
    repositoryKey = '';
    source = '';
    defaultRef = '';
    showAddRepository = false;
    await refreshPageData();
    pending = false;
  }
</script>

<svelte:head>
  <title>Repositories · Settings · Yoi Workspace</title>
  <meta name="description" content="Workspace Repository resources" />
</svelte:head>

<section class="repositories-page" aria-labelledby="repositories-heading">
  <header class="page-header-row">
    <div>
      <h1 id="repositories-heading">Repositories</h1>
    </div>
    <div class="settings-repository-page-actions">
      {#if canManageAccess}
        <a class="inline-link" href={workspaceRoute(data.workspaceId, '/settings/repository-access')}>Shared Repository Access</a>
      {/if}
      {#if canManageRepositories}
        <button class="workspace-secondary-button" type="button" aria-expanded={showAddRepository} aria-controls="add-repository-form" disabled={pending} onclick={() => showAddRepository = !showAddRepository}>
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
          <input bind:value={repositoryKey} required pattern="[a-z0-9]|[a-z0-9][a-z0-9-]*[a-z0-9]" maxlength="64" autocomplete="off" />
          <small>1–64 lowercase letters, digits, or hyphens; no leading or trailing hyphen.</small>
        </label>
        <label class="settings-form-field-wide">
          Source
          <input bind:value={source} required autocomplete="off" placeholder="/absolute/path or ssh://git@example.test/org/repository.git" />
          <small>Registration validates the source without accessing the filesystem or network.</small>
        </label>
        <label>
          Default ref
          <input bind:value={defaultRef} maxlength="512" autocomplete="off" placeholder="main" />
        </label>
      </div>
      <p class="status-message">
        SSH credentials and pinned host keys are managed separately in
        <a class="inline-link" href={workspaceRoute(data.workspaceId, '/settings/repository-access')}>Repository Access</a>.
      </p>
      <div class="settings-action-row">
        <button type="submit" disabled={pending}>{pending ? 'Adding…' : 'Add Repository'}</button>
        <button type="button" disabled={pending} onclick={() => showAddRepository = false}>Cancel</button>
      </div>
    </form>
  {/if}

  {#if requestError}
    <p class="section-state error">{requestError}</p>
  {/if}

  {#if completionMessage}<p role="status">{completionMessage}</p>{/if}
  {#if refreshError}<p role="alert" class="section-state error">{refreshError}</p>{/if}


  {#if data.repositoriesError}
    <p class="section-state error" role="alert">{data.repositoriesError}</p>
    <button class="workspace-secondary-button" type="button" disabled={refreshingList} onclick={retryList}>{refreshingList ? 'Refreshing…' : 'Retry list'}</button>
  {:else if !data.repositories}
    <p class="section-state">Loading Repositories…</p>
  {:else if data.repositories.items.length === 0}
    <p class="section-state">No Repositories are registered.</p>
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
</section>
