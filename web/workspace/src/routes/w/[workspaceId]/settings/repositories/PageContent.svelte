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
  import { onMount, tick } from 'svelte';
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
  const denied = $derived(creation?.kind === 'denied');
  const confirmed = $derived(creation?.kind === 'created' || creation?.kind === 'existing' ? creation : null);
  const pending = $derived(creation?.kind === 'pending');
  let repositoryKey = $state('');
  const uncertainKey = $derived(creation?.kind === 'unknown' && creation.key === repositoryKey);
  let refreshError = $state(false);
  const listUnavailable = $derived(!data.repositories || data.repositories.workspace_id !== data.workspaceId);
  const listFailed = $derived(refreshError || listUnavailable);
  const listed = $derived(confirmed && !listFailed &&
    data.repositories?.items.some(item => item.repository_key === confirmed.key));
  const canManageAccess = $derived(data.workspace.permissions.manage_secrets);
  let showAddRepository = $state(false);
  let source = $state('');
  let defaultRef = $state('');
  let rejection = $state<'invalid' | 'conflict' | null>(null);
  let active = false;
  let refreshingList = $state(false);

  // 正式な成功だけを一覧反映まで保持する。遅着時には一覧が送信前のままのことがある。
  // 同名行だけで応答喪失を成功へ変えない。
  $effect(() => {
    if (listed && !refreshingList) {
      creations.delete(data.workspaceId);
    }
  });

  async function retryList(): Promise<void> {
    if (!active || refreshingList || pending) return;
    const { workspaceId, workspace, repositories } = data;
    const refusal = denied ? creation : null;
    refreshingList = true;
    try {
      await refreshPageData();
      if (refusal) {
        // 遷移がinvalidateAllを追い越すと古い解決済みデータのまま正常終了する。
        // 同じ認証でWorkspaceと一覧の両方が画面に反映されるまで拒否を解除しない。
        await tick();
        if (!active || data.workspaceId !== workspaceId || creations.get(workspaceId) !== refusal) return;
        checkSession();
        if (!authenticated || data.authentication !== refusal.authentication ||
            data.workspace === workspace || data.repositories === repositories || listUnavailable) {
          refreshError = true;
          return;
        }
        creations.delete(workspaceId);
      }
      refreshError = false;
    } catch { refreshError = true; }
    finally { refreshingList = false; }
  }

  onMount(() => {
    active = true;
    const unsubscribe = browserSession.subscribe(checkSession);
    return () => { active = false; unsubscribe(); };
  });

  async function addRepository(event: SubmitEvent): Promise<void> {
    event.preventDefault();
    checkSession();
    const { workspaceId, authentication } = data;
    if (!active || !authentication || pending || refreshingList || denied || uncertainKey || !canManageRepositories) return;
    const request: CreateWorkspaceRepositoryRequest = {
      repository_key: repositoryKey,
      source,
      default_ref: defaultRef || null,
    };
    const attempt: Creation = { key: repositoryKey, authentication, kind: 'pending' };
    rejection = null;
    creations.set(workspaceId, attempt);
    const result = await createWorkspaceRepository(fetch, workspaceId, request);
    if (creations.get(workspaceId) !== attempt) return;
    const kind = creationOutcome(workspaceId, request.repository_key, result);
    if (kind === 'invalid' || kind === 'conflict') {
      creations.delete(workspaceId);
      if (active && data.workspaceId === workspaceId && data.authentication === authentication && canManageRepositories) {
        rejection = kind;
      }
      return;
    }
    creations.set(workspaceId, { ...attempt, kind });
    if (!active || data.workspaceId !== workspaceId || data.authentication !== authentication || !canManageRepositories) return;
    repositoryKey = '';
    source = '';
    defaultRef = '';
    showAddRepository = false;
    if (kind === 'created' || kind === 'existing') await retryList();
  }
</script>

<svelte:head>
  <title>Repositories · Settings · Yoi Workspace</title>
  <meta name="description" content="Workspace Repository resources" />
</svelte:head>

<section class="repositories-page" aria-labelledby="repositories-heading">
  {#if !authenticated || denied || data.repositoriesStatus === 401 || data.repositoriesStatus === 403}
    <h1 id="repositories-heading">Repositories</h1>
    {#if denied}
      <p role="alert" class="section-state error">Registration denied. Refresh to verify your current access.</p>
    {:else}
      <p role="status">Refresh to verify your current access.</p>
    {/if}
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
        <button class="workspace-secondary-button" type="button" aria-expanded={showAddRepository} aria-controls="add-repository-form" disabled={pending || refreshingList} onclick={() => { rejection = null; showAddRepository = !showAddRepository; }}>
          {showAddRepository ? 'Close form' : 'Add Repository'}
        </button>
      {/if}
    </div>
  </header>

  {#if showAddRepository && canManageRepositories}
    <form id="add-repository-form" class="settings-repository-form" onsubmit={addRepository} oninput={() => rejection = null}>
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
      {#if rejection}
        <p role="alert" class="status-message error">
          Registration rejected. {rejection === 'invalid' ? 'Check the key, source and default ref.' : 'This key has a different registration.'}
        </p>
      {/if}
      <div class="settings-action-row">
        <button type="submit" disabled={pending || refreshingList || uncertainKey}>{pending ? 'Adding…' : 'Add Repository'}</button>
        <button type="button" disabled={pending} onclick={() => showAddRepository = false}>Cancel</button>
      </div>
    </form>
  {/if}

  {#if pending && !showAddRepository}
    <p role="status">Registering…</p>
  {:else if creation?.kind === 'unknown'}
    <p class="section-state error" role="alert">
      <code>{creation.key}</code>: Creation outcome unknown. Check the current registration without resubmitting.
    </p>
  {/if}
  {#if refreshingList}
    <p role="status">Refreshing repository list…</p>
  {/if}
  {#if !refreshingList && !listFailed && !listed && (creation?.kind === 'unknown' || confirmed)}
    {#if confirmed}
      <p role="status" class="section-state">{@render confirmation(confirmed)} Not in the last loaded list.</p>
    {/if}
    <div>
      <button class="workspace-secondary-button" type="button" onclick={retryList}>Refresh list</button>
    </div>
  {/if}
  {#if listFailed || !data.repositories}
    <p role="alert" class="section-state error">
      {#if confirmed}{@render confirmation(confirmed)}{/if}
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
      <!-- 一覧回復で操作位置の下にリンクが現れても、詳細やログを先読みしない。 -->
      <table class="settings-repository-table" data-sveltekit-preload-data="tap">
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

{#snippet confirmation(result: Creation)}
  <code>{result.key}</code>: {result.kind === 'created' ? 'Repository created.' : 'A matching registration already existed.'}
{/snippet}

<style>
  .section-state { overflow-wrap: anywhere; }
</style>
