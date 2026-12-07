<script lang="ts">
  import { loadJson, workspaceApiPath } from '#lib/workspace/api/http.ts';
  import { parseRuntimeCleanupPlan } from '#lib/workspace/api/runtime-workers.ts';
  import { loadWorkdirJson, parseWorkingDirectoryListResponse } from '#lib/workspace/api/workdirs.ts';
  import { canRemoveWorkdir, removalCause, removalGuard, WorkdirRemovalRequests, WorkdirRemovalError } from '#lib/workspace/settings/workdir-removal.ts';
  import { formatCurrentWorkdirCheckout } from '#lib/workspace/settings/workdir-checkout.ts';
  import WorkdirCapacitySection from '#lib/workspace/settings/WorkdirCapacitySection.svelte';
  import { readWorkdirCapacity } from '#lib/workspace/settings/capacity-client.ts';
  import type { CleanupWorkdirCandidate, RuntimeCleanupPlanResponse, WorkingDirectorySummary } from '#lib/workspace/sidebar/types.ts';
  import type { WorkingDirectoryManagementDiagnostic } from '#lib/generated/workdir-api.ts';
  import type { PageData as RouteData } from './$types';
  import type { ResolvedPageData } from '#lib/workspace/navigation/deferred.ts';
  type PageProps = { data: ResolvedPageData<RouteData> };

  let { data }: PageProps = $props();
  const removalRequests = new WorkdirRemovalRequests();
  let cleanupBusyTarget = $state<string | null>(null);
  let refreshing = $state(false);
  let refreshError = $state<string | null>(null);
  let cleanupPlan = $state<RuntimeCleanupPlanResponse | null>(null);
  let workdirs = $state<WorkingDirectorySummary[]>([]);
  let inventoryDiagnostics = $state<WorkingDirectoryManagementDiagnostic[]>([]);
  let inventoryLoaded = $state(false);
  let feedback = $state<{ id: string; message: string; retryable: boolean; removed: boolean } | null>(null);
  let runtimeLabel = $derived(data.runtimes?.items.find((runtime) => runtime.runtime_id === data.runtimeId)?.label ?? data.runtimeId);
  let canManage = $derived(data.workspace?.permissions.manage_runtimes === true);
  let cleanupCandidates = $derived(cleanupPlan?.workdirs ?? []);

  $effect(() => {
    cleanupPlan = data.cleanupPlan ?? null;
    workdirs = data.workdirs?.items ?? [];
    inventoryLoaded = Boolean(data.workdirs);
    inventoryDiagnostics = data.workdirs?.diagnostics ?? [];
    refreshError = [data.workdirsError, data.cleanupPlanError].filter(Boolean).join(' ') || null;
    feedback = null;
  });

  function repositoryKey(workdir: WorkingDirectorySummary): string | null {
    return workdir.source.kind === 'repository' ? workdir.source.repository_key : null;
  }
  function currentCheckout(workdir: WorkingDirectorySummary): string {
    const key = repositoryKey(workdir);
    const provider = key ? data.repositories?.items.find((repository) => repository.repository_key === key)?.provider ?? null : null;
    return formatCurrentWorkdirCheckout(workdir, provider);
  }
  function cleanupCandidate(workdir: WorkingDirectorySummary): CleanupWorkdirCandidate | undefined {
    return cleanupCandidates.find((candidate) => candidate.workdir_id === workdir.working_directory_id);
  }
  function isDeleteDisabled(workdir: WorkingDirectorySummary): boolean {
    return !canManage || Boolean(refreshError) || refreshing || cleanupBusyTarget !== null || !canRemoveWorkdir(workdir, cleanupCandidate(workdir));
  }

  async function refreshInventory(): Promise<void> {
    refreshing = true;
    // Capture route authority before awaiting; a departed route must not receive this result.
    const workspaceId = data.workspaceId;
    const runtimeId = data.runtimeId;
    try {
      const base = `/runtimes/${encodeURIComponent(runtimeId)}`;
      const [inventory, plan] = await Promise.all([
        loadWorkdirJson(fetch, workspaceApiPath(workspaceId, `${base}/working-directories`), parseWorkingDirectoryListResponse),
        loadJson(fetch, workspaceApiPath(workspaceId, `${base}/cleanup-plan`), undefined, parseRuntimeCleanupPlan, { diagnosticLabel: 'Cleanup plan', maxResponseBytes: 512 * 1024 }),
      ]);
      if (workspaceId !== data.workspaceId || runtimeId !== data.runtimeId) return;
      // Keep the last observed list on failure, but never authorize another deletion with stale eligibility.
      if (inventory.data) {
        workdirs = inventory.data.items;
        inventoryDiagnostics = inventory.data.diagnostics;
        inventoryLoaded = true;
      }
      cleanupPlan = plan.data;
      refreshError = [inventory.error, plan.error].filter(Boolean).join(' ') || null;
    } finally {
      refreshing = false;
    }
  }

  async function deleteWorkdir(workdir: WorkingDirectorySummary): Promise<void> {
    if (isDeleteDisabled(workdir)) return;
    const workspaceId = data.workspaceId;
    const runtimeId = data.runtimeId;
    cleanupBusyTarget = workdir.working_directory_id;
    feedback = null;
    try {
      const result = await removalRequests.remove(fetch, workspaceId, runtimeId, workdir.working_directory_id);
      if (workspaceId !== data.workspaceId || runtimeId !== data.runtimeId) return;
      feedback = {
        id: workdir.working_directory_id,
        message: result.disposition === 'removed' ? 'Deletion confirmed.' : removalCause(result.failure_category),
        retryable: result.retryable && result.disposition !== 'removed',
        removed: result.disposition === 'removed',
      };
    } catch (error) {
      if (workspaceId !== data.workspaceId || runtimeId !== data.runtimeId) return;
      feedback = { id: workdir.working_directory_id, message: error instanceof WorkdirRemovalError ? error.message : removalCause(null), retryable: false, removed: false };
    } finally {
      // Even a lost/error response can follow a real provider side effect. Re-read inventory AND guards.
      if (workspaceId === data.workspaceId && runtimeId === data.runtimeId) await refreshInventory();
      cleanupBusyTarget = null;
    }
  }
</script>

<svelte:head>
  <title>Workdirs · {runtimeLabel} · Yoi Workspace</title>
  <meta name="description" content="Runtime workdirs" />
</svelte:head>

<section class="workdirs-page main-content" aria-labelledby="workdirs-heading" aria-busy={refreshing}>
  <header class="page-header-row">
    <div>
      <p class="breadcrumb"><a href={`/w/${data.workspaceId}/settings/runtimes`}>Runtimes</a> / {runtimeLabel}</p>
      <h1 id="workdirs-heading">Workdirs</h1>
      <p>Workdirs owned by <code>{data.runtimeId}</code>.</p>
    </div>
    <button class="icon-action" type="button" disabled={refreshing || cleanupBusyTarget !== null} aria-label="Refresh" title="Refresh workdirs" onclick={refreshInventory}>
      {#if refreshing}
        <span class="spinner" aria-hidden="true"></span>
      {:else}
        <svg class="action-icon" aria-hidden="true" viewBox="0 0 24 24"><path d="M20 7v5h-5" /><path d="M4 17v-5h5" /><path d="M6.1 7a7 7 0 0 1 11.6-1L20 9M4 15l2.3 3A7 7 0 0 0 17.9 17" /></svg>
      {/if}
    </button>
  </header>

  {#if feedback}
    <div class="removal-feedback" class:error={!feedback.removed} role={feedback.removed ? 'status' : 'alert'}>
      <p><strong>{feedback.removed ? 'Workdir deleted' : 'Workdir not deleted'}</strong> · <code>{feedback.id}</code></p>
      <p>{feedback.message}</p>
      {#if feedback.retryable}<p>After resolving this cause, retry Delete. Current safety conditions will be rechecked.</p>{/if}
    </div>
  {/if}
  {#if refreshError}
    <div class="section-state error" role="alert">
      <p>Inventory or removal eligibility is unavailable. Refresh before deletion.</p>
      <p>{refreshError}</p>
    </div>
  {/if}
  {#if inventoryDiagnostics.length > 0}
    <div class="inventory-diagnostics" role="status">
      <p><strong>{refreshError ? 'Last observed inventory diagnostics' : 'Inventory diagnostics'}</strong></p>
      <ul>
        {#each inventoryDiagnostics as diagnostic}
          <li>{diagnostic.message}</li>
        {/each}
      </ul>
    </div>
  {/if}

  {#if !inventoryLoaded}
    <p class="section-state">{data.workdirsError ? 'Workdir inventory is unavailable.' : 'Loading workdirs…'}</p>
  {:else if workdirs.length === 0}
    <p class="section-state">No workdirs are visible for this Runtime.</p>
  {:else}
    <!-- svelte-ignore a11y_no_noninteractive_tabindex (Horizontal inventory scroll must be keyboard-focusable.) -->
    <div class="table-wrap" role="region" aria-label="Workdir inventory" tabindex="0">
      <table class="workdirs-table">
        <thead>
          <tr>
            <th>Workdir</th>
            <th>Repository</th>
            <th>Checkout</th>
            <th>Status</th>
            <th>Cleanliness</th>
            <th>Occupied by</th>
            <th>Action</th>
          </tr>
        </thead>
        <tbody>
          {#each workdirs as workdir (workdir.working_directory_id)}
            {@const cleanup = cleanupCandidate(workdir)}
            <tr>
              <td>
                <span>{workdir.display_name ?? '—'}</span>
                <small><code>{workdir.working_directory_id}</code></small>
              </td>
              <td>{repositoryKey(workdir) ?? 'External'}</td>
              <td><code>{currentCheckout(workdir)}</code></td>
              <td>{workdir.status}</td>
              <td>{workdir.cleanliness ?? 'unknown'}</td>
              <td>
                {#if workdir.occupied_by}
                  <span>{workdir.occupied_by.display_name}</span>
                  <small>{workdir.occupied_by.runtime_id}:{workdir.occupied_by.worker_id}</small>
                {:else}
                  <span class="muted">—</span>
                {/if}
              </td>
              <td>
                {#if canManage}
                  <button
                    class="icon-action danger"
                    type="button"
                    disabled={isDeleteDisabled(workdir)}
                    aria-label={`${feedback?.id === workdir.working_directory_id && feedback.retryable ? 'Retry Delete' : 'Delete'} ${workdir.working_directory_id}`}
                    aria-busy={cleanupBusyTarget === workdir.working_directory_id}
                    title={!canRemoveWorkdir(workdir, cleanup) ? removalGuard(workdir, cleanup) : feedback?.id === workdir.working_directory_id && feedback.retryable ? 'Retry Delete' : 'Delete Workdir'}
                    onclick={() => deleteWorkdir(workdir)}
                  >
                    {#if cleanupBusyTarget === workdir.working_directory_id}
                      <span class="spinner" aria-hidden="true"></span>
                    {:else}
                      <svg class="action-icon" aria-hidden="true" viewBox="0 0 24 24"><path d="M19 6v14a2 2 0 0 1-2 2H7a2 2 0 0 1-2-2V6" /><path d="M3 6h18" /><path d="M8 6V4a2 2 0 0 1 2-2h4a2 2 0 0 1 2 2v2" /></svg>
                    {/if}
                  </button>
                {:else}
                  <span class="muted">—</span>
                {/if}
              </td>
            </tr>
          {/each}
        </tbody>
      </table>
    </div>
  {/if}
  {#if inventoryLoaded}
    <WorkdirCapacitySection workspaceId={data.workspaceId} runtimeId={data.runtimeId} {workdirs} readCapacity={readWorkdirCapacity} />
  {/if}
</section>

<style>
  .workdirs-page,
  .table-wrap {
    min-width: 0;
  }

  .removal-feedback,
  .inventory-diagnostics,
  .section-state {
    overflow-wrap: anywhere;
  }

  .removal-feedback p {
    margin-block: var(--space-2);
  }

  .removal-feedback.error strong {
    color: var(--danger);
  }

  .icon-action {
    display: inline-flex;
    align-items: center;
    justify-content: center;
    width: 2rem;
    height: 2rem;
    padding: 0;
    border: 1px solid var(--line);
    border-radius: 0.5rem;
    background: var(--bg-raised);
    color: var(--text);
    cursor: pointer;
  }

  .icon-action.danger:hover:not(:disabled),
  .icon-action.danger:focus-visible:not(:disabled) {
    border-color: var(--danger, oklch(60% 0.18 30));
    color: var(--danger, oklch(60% 0.18 30));
  }

  .icon-action:disabled {
    cursor: not-allowed;
    opacity: 0.45;
  }

  .action-icon {
    width: 1rem;
    height: 1rem;
    fill: none;
    stroke: currentColor;
    stroke-width: 2;
    stroke-linecap: round;
    stroke-linejoin: round;
  }

  .spinner {
    width: 1rem;
    height: 1rem;
    border: 2px solid currentColor;
    border-right-color: transparent;
    border-radius: 999px;
    animation: workdir-action-spin 0.8s linear infinite;
  }

  @keyframes workdir-action-spin {
    to {
      transform: rotate(360deg);
    }
  }
</style>
