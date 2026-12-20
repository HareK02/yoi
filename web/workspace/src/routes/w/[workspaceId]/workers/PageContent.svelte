<script lang="ts">
  import { untrack } from 'svelte';
  import WorkerRemovalStatus from '#lib/workspace/workers/WorkerRemovalStatus.svelte';
  import { notifyWorkerDeletion, notifyDeletionRefreshFailure } from '#lib/workspace/workers/worker-removal.ts';
  import WorkerDriveGrants from '#lib/workspace/drive-grants/WorkerDriveGrants.svelte';
  import { executeWorkerDeletion, deletionErrorNotice, canDeleteSidebarWorker as canDeleteWorker, canRestoreWorker, createRestoreRequest, restoreWorkspaceWorker, restoreNotice, restoreErrorNotice, type RestoreRequest } from '#lib/workspace/sidebar/worker-actions.ts';
  import { workspaceWorkersStore, refreshWorkspaceWorkers } from '#lib/workspace/sidebar/worker-subscription.ts';
  import { dismissWorkspaceAlert, pushWorkspaceAlert } from '#lib/workspace/alerts/store.ts';
  import { workspaceApiPath } from '#lib/workspace/api/http.ts';
  import { describeHttpFailure, receiveHttpFailure } from '#lib/workspace/api/http-failure.ts';
  import {
    parseRuntimeCleanupPlan,
    parseWorkerRetentionResponse,
  } from '#lib/workspace/api/runtime-workers.ts';
  import { workerHref } from '#lib/workspace/resource-links.ts';
  import { formatWorkdirPermissions } from '#lib/workspace/settings/workdir-permissions.ts';
  import { formatCurrentWorkdirCheckout } from '#lib/workspace/settings/workdir-checkout.ts';
  import { canOpenWorkerConsole } from '#lib/workspace/sidebar/workers.ts';
  import { liveWorkerState } from '#lib/workspace/sidebar/worker-state.ts';
  import type { CleanupWorkerCandidate, RuntimeCleanupPlanResponse, Worker } from '#lib/workspace/sidebar/types.ts';
  import type { ResolvedPageData } from '#lib/workspace/navigation/deferred.ts';
  import type { PageData as DeferredPageData } from './$types';

  type PageData = ResolvedPageData<DeferredPageData>;
  type WorkerActionKind = 'restore' | 'pin' | 'delete';
  type CleanupRefreshAction = 'pin' | 'delete';

  let { data }: { data: PageData } = $props();
  let workspaceId = $derived(data.workspaceId);
  let cleanupPlans = $state<Record<string, RuntimeCleanupPlanResponse>>({});
  let workers = $state<Worker[]>([]);
  let restoreRetries = $state<Record<string, RestoreRequest>>({});
  let busyAction = $state<{ workerKey: string; kind: WorkerActionKind } | null>(null);
  let deleteDialog = $state<HTMLDialogElement>();
  let deleteTrigger: HTMLButtonElement | null = null;
  let pendingDelete = $state<{ workerKey: string; targetId: string; digest: string } | null>(null);
  let confirmUnrecordedDiscard = $state(false);
  let deletionTarget = $derived(workers.find((worker) => workerKey(worker) === pendingDelete?.workerKey));
  let deletionCandidate = $derived(deletionTarget ? cleanupCandidate(deletionTarget) : undefined);

  let lifetime = 0;
  let cleanupEpoch = 0;
  let workerAccessEpoch = 0;
  let catalogAccessDenied = $state(false);
  const pendingActionPlans = new Map<string, CleanupRefreshAction>();
  const workerActionAlerts = new Set<string>();
  let catalogRefreshing = $state(true);
  let catalogReady = $state(false);

  function actionScope() {
    const id = workspaceId;
    const epoch = lifetime;
    return { workspaceId: id, isCurrent: () => lifetime === epoch && workspaceId === id };
  }

  function workerActionScope() {
    const scope = actionScope();
    const accessEpoch = workerAccessEpoch;
    return {
      ...scope,
      isCurrent: () => scope.isCurrent() && accessEpoch === workerAccessEpoch && !catalogAccessDenied,
    };
  }

  $effect(() => {
    const id = workspaceId;
    lifetime++;
    cleanupEpoch++;
    busyAction = null;
    catalogAccessDenied = false;
    restoreRetries = {};
    untrack(closeDeleteConfirmation);
    catalogReady = false;
    const initial = untrack(() => data);
    workers = initial.workers?.items ?? [];
    cleanupPlans = initial.cleanupPlans;
    let previousCatalog: string | undefined;
    let previousRequest: AbortSignal | null | undefined;
    let previousRefreshing: boolean | undefined;
    const scope = actionScope();
    const unsubscribe = untrack(() => workspaceWorkersStore(id).subscribe((state) => {
      if (!scope.isCurrent()) return;
      const observationChanged = previousRequest !== state.catalogRequest;
      const refreshStarted = state.catalogRefreshing && previousRefreshing !== true;
      const refreshCompleted = !state.catalogRefreshing && previousRefreshing === true;
      const catalog = state.catalogWorkers === null ? undefined : JSON.stringify(state.catalogWorkers);
      const catalogChanged = catalog !== previousCatalog;
      previousRequest = state.catalogRequest;
      previousRefreshing = state.catalogRefreshing;
      previousCatalog = catalog;
      catalogRefreshing = state.catalogRefreshing;
      if (observationChanged || catalogChanged || refreshStarted) {
        cleanupPlans = {};
        ++cleanupEpoch;
      }
      if (state.catalogAccessDenied) {
        if (!catalogAccessDenied) {
          ++workerAccessEpoch;
          ++cleanupEpoch;
          catalogAccessDenied = true;
          busyAction = null;
          workers = [];
          cleanupPlans = {};
          restoreRetries = {};
          pendingActionPlans.clear();
          clearWorkerActionAlerts();
        }
        return;
      }
      if (state.catalogWorkers === null) return;
      catalogAccessDenied = false;
      catalogReady = true;
      workers = state.catalogWorkers;
      // Subscription overlays stay visible during the GET, but cleanup must wait
      // for its authoritative catalog result, even if that result is unchanged.
      if (catalogRefreshing || (!catalogChanged && !observationChanged && !refreshCompleted)) return;
      cleanupPlans = {};
      const epoch = ++cleanupEpoch;
      const runtimeIds = new Set(state.catalogWorkers.map((worker) => worker.runtime_id));
      for (const runtimeId of pendingActionPlans.keys()) {
        if (!runtimeIds.has(runtimeId)) pendingActionPlans.delete(runtimeId);
      }
      for (const runtimeId of runtimeIds) {
        const action = pendingActionPlans.get(runtimeId);
        void refreshCleanupPlan(runtimeId, scope, epoch).catch(() => 'failed').then((result) => {
          if (!action || !scope.isCurrent() || cleanupEpoch !== epoch) return;
          pendingActionPlans.delete(runtimeId);
          if (result === 'failed') notifyActionRefreshFailure(action, 'Cleanup plan');
        });
      }
    }));
    return () => {
      lifetime++;
      cleanupEpoch++;
      unsubscribe();
      pendingActionPlans.clear();
      clearWorkerActionAlerts();
    };
  });

  function workerKey(worker: Worker): string {
    return `${worker.runtime_id}/${worker.worker_id}`;
  }

  function isActionBusy(worker: Worker, kind: WorkerActionKind): boolean {
    return busyAction?.workerKey === workerKey(worker) && busyAction.kind === kind;
  }

  function actionsDisabled(): boolean {
    return busyAction !== null;
  }

  function clearWorkerActionAlerts(): void {
    for (const id of workerActionAlerts) dismissWorkspaceAlert(id);
    workerActionAlerts.clear();
  }

  const notifyWorkerAction: typeof pushWorkspaceAlert = (level, message, options) => {
    const id = pushWorkspaceAlert(level, message, options);
    workerActionAlerts.add(id);
    return id;
  };

  function notifyActionRefreshFailure(action: CleanupRefreshAction, target: 'Worker list' | 'Cleanup plan'): void {
    if (action === 'delete') {
      notifyDeletionRefreshFailure(target, notifyWorkerAction);
    } else {
      notifyWorkerAction('warning', 'Reload Workers to check the latest state. Do not repeat the pin change.', {
        title: `${target} refresh failed`,
      });
    }
  }

  function invalidateCleanupPlans(): void {
    cleanupPlans = {};
    ++cleanupEpoch;
  }

  async function refreshAfterWorkerAction(action: CleanupRefreshAction, runtimeId: string, scope: ReturnType<typeof actionScope>): Promise<void> {
    // The next accepted catalog observation owns the plan GET, even if the
    // subscription replaces the catalog GET started here.
    pendingActionPlans.set(runtimeId, action);
    try {
      await refreshWorkspaceWorkers(scope.workspaceId);
    } catch {
      if (scope.isCurrent()) notifyActionRefreshFailure(action, 'Worker list');
    }
  }

  async function refreshCleanupPlan(
    runtimeId: string,
    scope = actionScope(),
    epoch = cleanupEpoch,
  ): Promise<'failed' | void> {
    if (!scope.isCurrent() || catalogRefreshing || cleanupEpoch !== epoch) return;
    const response = await fetch(
      workspaceApiPath(scope.workspaceId, `/runtimes/${encodeURIComponent(runtimeId)}/cleanup-plan`),
    );
    if (!scope.isCurrent() || catalogRefreshing || cleanupEpoch !== epoch) return;
    if (!response.ok) return 'failed';
    const plan = parseRuntimeCleanupPlan(await response.json());
    if (!scope.isCurrent() || catalogRefreshing || cleanupEpoch !== epoch) return;
    if (plan.workspace_id !== scope.workspaceId || plan.runtime_id !== runtimeId) return 'failed';
    cleanupPlans = { ...cleanupPlans, [runtimeId]: plan };
  }

  async function restoreWorker(worker: Worker, retry = false): Promise<void> {
    const key = workerKey(worker);
    if (catalogAccessDenied || busyAction || (retry ? !restoreRetries[key] : restoreRetries[key] || !canRestoreWorker(worker))) return;
    const scope = workerActionScope();
    const request = retry ? restoreRetries[key] : createRestoreRequest(worker);
    busyAction = { workerKey: key, kind: 'restore' };
    cleanupPlans = {};
    ++cleanupEpoch;
    try {
      let notice;
      try {
        notice = restoreNotice(await restoreWorkspaceWorker(scope.workspaceId, worker, request));
      } catch (cause) {
        notice = restoreErrorNotice(cause);
      }
      if (!scope.isCurrent()) return;
      const next = { ...restoreRetries };
      if (notice.retry) next[key] = request;
      else delete next[key];
      restoreRetries = next;
      pushWorkspaceAlert(notice.level, notice.message, { title: notice.title });
      await refreshWorkspaceWorkers(scope.workspaceId).catch(() => {});
      if (!scope.isCurrent()) return;
      await refreshCleanupPlan(worker.runtime_id, scope).catch(() => {});
    } finally {
      if (scope.isCurrent()) busyAction = null;
    }
  }

  async function setPinned(worker: Worker, pinned: boolean): Promise<void> {
    if (catalogAccessDenied || busyAction) return;
    const scope = workerActionScope();
    busyAction = { workerKey: workerKey(worker), kind: 'pin' };
    invalidateCleanupPlans();
    try {
      let result;
      try {
        const response = await fetch(
          workspaceApiPath(
            scope.workspaceId,
            `/runtimes/${encodeURIComponent(worker.runtime_id)}/workers/${encodeURIComponent(worker.worker_id)}/pin`,
          ),
          { method: pinned ? 'PUT' : 'DELETE' },
        );
        if (!scope.isCurrent()) return;
        if (!response.ok) {
          const failure = await receiveHttpFailure(response);
          if (!scope.isCurrent()) return;
          const legacyRejection = failure.kind === 'legacy_status' && (failure.status === 404 || failure.status === 409);
          const confirmedRejection = failure.kind === 'diagnostic' && (
            failure.code === 'host_authorization_denied' ||
            failure.code === 'workspace_worker_retention_removal_conflict'
          );
          if (legacyRejection || confirmedRejection) {
            invalidateCleanupPlans();
            notifyWorkerAction('error', `${worker.resource_key}: ${describeHttpFailure(failure, 'Worker pin')}`, { title: 'Worker pin change rejected' });
            return;
          }
          throw new Error('Pin response unconfirmed');
        }
        result = parseWorkerRetentionResponse(await response.json());
        if (result.workspace_id !== scope.workspaceId || result.runtime_id !== worker.runtime_id || result.worker_id !== worker.worker_id) {
          throw new Error('Pin response target mismatch');
        }
      } catch {
        if (scope.isCurrent()) {
          invalidateCleanupPlans();
          notifyWorkerAction('error', `${worker.resource_key}: Reload Workers to check the current state. Do not repeat the pin change to verify it.`, { title: 'Worker pin change unconfirmed' });
        }
        return;
      }
      if (!scope.isCurrent()) return;
      invalidateCleanupPlans();
      const title = result.pinned ? 'Worker pinned' : 'Worker unpinned';
      notifyWorkerAction('info', `${worker.resource_key}: ${title}. The list updates separately.`, { title });
      await refreshAfterWorkerAction('pin', worker.runtime_id, scope);
    } finally {
      if (scope.isCurrent()) busyAction = null;
    }
  }

  function cleanupCandidate(worker: Worker): CleanupWorkerCandidate | undefined {
    return cleanupPlans?.[worker.runtime_id]?.workers.find(
      (candidate) => candidate.runtime_id === worker.runtime_id && candidate.runtime_worker_id === worker.worker_id,
    );
  }

  function isDeletionRecovery(worker: Worker, candidate: CleanupWorkerCandidate): boolean {
    // unavailable自体は削除の根拠にならない。正本の保存operationはplan digestに束縛され、Serverが再検証する。
    return worker.availability === 'unavailable' && Boolean(candidate.removal_operation_id);
  }

  function canDeleteCandidate(worker: Worker, candidate: CleanupWorkerCandidate): boolean {
    return candidate.action === 'worker_delete' &&
      candidate.runtime_id === worker.runtime_id && candidate.runtime_worker_id === worker.worker_id &&
      !worker.pinned && !candidate.pinned && !candidate.running_linked && !candidate.blocking_reason &&
      (canDeleteWorker(worker) || isDeletionRecovery(worker, candidate));
  }

  function closeDeleteConfirmation() {
    pendingDelete = null;
    confirmUnrecordedDiscard = false;
    deleteDialog?.close();
    if (deleteTrigger?.isConnected) deleteTrigger.focus();
    deleteTrigger = null;
  }

  function confirmDeleteWorker(worker: Worker, candidate: CleanupWorkerCandidate, trigger: HTMLButtonElement) {
    const plan = cleanupPlans[worker.runtime_id];
    if (catalogAccessDenied || !plan || busyAction || !canDeleteCandidate(worker, candidate) || cleanupCandidate(worker) !== candidate) return;
    pendingDelete = { workerKey: workerKey(worker), targetId: candidate.target_id, digest: plan.digest };
    confirmUnrecordedDiscard = false;
    deleteTrigger = trigger;
    queueMicrotask(() => {
      if (pendingDelete?.workerKey !== workerKey(worker) || pendingDelete.targetId !== candidate.target_id ||
        cleanupPlans[worker.runtime_id]?.digest !== pendingDelete.digest) return;
      deleteDialog?.showModal();
      deleteDialog?.querySelector<HTMLButtonElement>('button')?.focus();
    });
  }

  $effect(() => {
    if (pendingDelete && (catalogAccessDenied || !deletionTarget || !deletionCandidate ||
      cleanupPlans[deletionTarget.runtime_id]?.digest !== pendingDelete.digest ||
      deletionCandidate.target_id !== pendingDelete.targetId ||
      !canDeleteCandidate(deletionTarget, deletionCandidate))) {
      closeDeleteConfirmation();
    }
  });

  async function deleteWorker(worker: Worker, candidate: CleanupWorkerCandidate): Promise<void> {
    const plan = cleanupPlans?.[worker.runtime_id];
    if (catalogAccessDenied || !plan || busyAction || !canDeleteCandidate(worker, candidate) ||
      cleanupCandidate(worker) !== candidate || pendingDelete?.workerKey !== workerKey(worker) ||
      pendingDelete.targetId !== candidate.target_id || pendingDelete.digest !== plan.digest) return;
    const scope = workerActionScope();
    const discard = confirmUnrecordedDiscard;
    closeDeleteConfirmation();
    busyAction = { workerKey: workerKey(worker), kind: 'delete' };
    invalidateCleanupPlans();
    try {
      const outcome = await executeWorkerDeletion(scope.workspaceId, worker, plan, candidate, fetch, {
        confirmUnrecordedDiscard: discard,
      });
      if (!scope.isCurrent()) return;
      // A subscription can have fetched or installed a plan during the command.
      // Only observations after this result may restore cleanup eligibility.
      invalidateCleanupPlans();
      notifyWorkerDeletion(outcome, worker.resource_key, notifyWorkerAction);
      if ('status' in outcome) return;
      await refreshAfterWorkerAction('delete', worker.runtime_id, scope);
    } catch (error) {
      if (!scope.isCurrent()) return;
      invalidateCleanupPlans();
      const notice = deletionErrorNotice(error, worker.resource_key);
      notifyWorkerAction('error', notice.message, { title: notice.title });
    } finally {
      if (scope.isCurrent()) busyAction = null;
    }
  }

  function workerStatus(worker: Worker): string {
    return liveWorkerState(worker);
  }

  function workerProfile(worker: Worker): string {
    return worker.profile ?? 'unknown';
  }

  function workerDirectory(worker: Worker): string {
    const attachments = worker.workdir_attachments ?? [];
    if (attachments.length === 0) return '—';
    return attachments.map(({ alias, effective_permissions, working_directory: directory }) => {
      const repositoryKey = directory.source.kind === 'repository'
        ? directory.source.repository_key
        : null;
      const provider = repositoryKey
        ? data.repositories?.items.find((repository) => repository.repository_key === repositoryKey)?.provider
        : null;
      const label = directory.display_name ?? repositoryKey ?? 'External Workdir';
      if (directory.source.kind === 'external_grant') {
        return `${alias}: ${label} · ${formatWorkdirPermissions(effective_permissions)}`;
      }
      return `${alias}: ${label} · ${formatCurrentWorkdirCheckout(directory, provider)}`;
    }).join(', ');
  }
</script>

<svelte:head>
  <title>Workers · Yoi Workspace</title>
  <meta name="description" content="Workspace Workers" />
</svelte:head>

<section class="workers-page" aria-labelledby="workers-heading">
  <header class="workers-page-header">
    <div>
      <h1 id="workers-heading">Workers</h1>
      <p>Workers running or persisted for this workspace. Pinning updates Backend retention.</p>
    </div>
    <a class="section-action" href={`/w/${data.workspaceId}/workers/new`}>New Worker</a>
  </header>

  {#if catalogAccessDenied}
    <p class="section-state error">You do not have access to the Worker list.</p>
  {:else if !catalogReady && data.workersError}
    <p class="section-state error">{data.workersError}</p>
  {:else if !catalogReady && !data.workers}
    <p class="section-state">Loading Workers…</p>
  {:else if workers.length === 0}
    <p class="section-state">No Workers are visible.</p>
  {:else}
    <!-- svelte-ignore a11y_no_noninteractive_tabindex (Horizontal scroll regions must be keyboard-focusable.) -->
    <div class="table-wrap workers-table-wrap" role="region" aria-label="Workers" tabindex="0">
      <table class="workers-table">
        <thead>
          <tr>
            <th>Worker</th>
            <th>Runtime</th>
            <th>Profile</th>
            <th>Status</th>
            <th>Retention</th>
            <th>Workdir</th>
            <th>Action</th>
          </tr>
        </thead>
        <tbody>
          {#each workers as worker}
            {@const cleanup = cleanupCandidate(worker)}
            {@const canDelete = cleanup && canDeleteCandidate(worker, cleanup)}
            {@const recovery = cleanup && isDeletionRecovery(worker, cleanup)}
            {@const anyActionDisabled = actionsDisabled()}
            {@const workerDisplayName = worker.display_name || worker.label}
            {@const workdirIncomplete = worker.diagnostics?.some(({ code }) => code === 'worker_workdir_observation_incomplete')}
            <tr>
              <td>
                {#if canOpenWorkerConsole(worker) && worker.resource_key}
                  <a class="worker-title-link" href={workerHref(data.workspaceId, { ...worker, resource_key: worker.resource_key })}><strong>{workerDisplayName}</strong></a>
                {:else}
                  <strong>{workerDisplayName}</strong>
                {/if}
                <small>worker <code>{worker.resource_key}</code></small>
              </td>
              <td><code>{worker.runtime_id}</code></td>
              <td>{workerProfile(worker)}</td>
              <td>
                {workerStatus(worker)}
                {#if worker.removal}<WorkerRemovalStatus removal={worker.removal} />{/if}
              </td>
              <td><span class="pill {worker.pinned ? 'success' : 'muted'}">{worker.retention_state ?? 'normal'}</span></td>
              <td>
                {#if !workdirIncomplete || worker.workdir_attachments?.length}
                  {workerDirectory(worker)}
                {/if}
                {#if workdirIncomplete}
                  <small>Workdir information could not be fully verified.</small>
                {/if}
              </td>
              <td>
                <div class="worker-actions" aria-label={`Actions for ${workerDisplayName}`}>
                  <button
                    class="icon-action"
                    type="button"
                    disabled={anyActionDisabled || !canRestoreWorker(worker) || Boolean(restoreRetries[workerKey(worker)])}
                    aria-label={`Restore ${workerDisplayName}`}
                    title="Restore"
                    onclick={() => restoreWorker(worker)}
                  >
                    {#if isActionBusy(worker, 'restore')}
                      <span class="spinner" aria-hidden="true"></span>
                    {:else}
                      <svg class="action-icon" aria-hidden="true" viewBox="0 0 24 24"><path d="M3 11a9 9 0 1 1 2.6 6.4" /><path d="M3 3v8h8" /></svg>
                    {/if}
                  </button>
                  {#if restoreRetries[workerKey(worker)]}
                    <button type="button" disabled={anyActionDisabled} onclick={() => restoreWorker(worker, true)} aria-label={`Retry Restore ${workerDisplayName}`}>Retry Restore</button>
                    <span role="status">Restore outcome unresolved. Retry the same request to reconcile.</span>
                  {/if}
                  <button
                    class="icon-action"
                    type="button"
                    disabled={anyActionDisabled}
                    aria-label={worker.pinned ? `Unpin ${workerDisplayName}` : `Pin ${workerDisplayName}`}
                    title={worker.pinned ? 'Unpin' : 'Pin'}
                    onclick={() => setPinned(worker, !worker.pinned)}
                  >
                    {#if isActionBusy(worker, 'pin')}
                      <span class="spinner" aria-hidden="true"></span>
                    {:else if worker.pinned}
                      <svg class="action-icon" aria-hidden="true" viewBox="0 0 24 24"><path d="M12 17v5" /><path d="M15 9.34V7a1 1 0 0 1 1-1 2 2 0 0 0 0-4H7.89" /><path d="m2 2 20 20" /><path d="M9 9v1.76a2 2 0 0 1-1.11 1.79l-1.78.9A2 2 0 0 0 5 15.24V16a1 1 0 0 0 1 1h11" /></svg>
                    {:else}
                      <svg class="action-icon" aria-hidden="true" viewBox="0 0 24 24"><path d="M12 17v5" /><path d="M9 10.76a2 2 0 0 1-1.11 1.79l-1.78.9A2 2 0 0 0 5 15.24V16a1 1 0 0 0 1 1h12a1 1 0 0 0 1-1v-.76a2 2 0 0 0-1.11-1.79l-1.78-.9A2 2 0 0 1 15 10.76V7a1 1 0 0 1 1-1 2 2 0 0 0 0-4H8a2 2 0 0 0 0 4 1 1 0 0 1 1 1z" /></svg>
                    {/if}
                  </button>
                  {#if cleanup}
                    <button
                      class="icon-action danger"
                      class:recovery
                      type="button"
                      disabled={!canDelete || anyActionDisabled}
                      aria-label={`${recovery ? 'Retry deletion' : 'Delete'} ${workerDisplayName}`}
                      title={cleanup.blocking_reason ?? (recovery ? 'Retry deletion' : cleanup.reason)}
                      onclick={(event) => confirmDeleteWorker(worker, cleanup, event.currentTarget)}
                    >
                      {#if isActionBusy(worker, 'delete')}
                        <span class="spinner" aria-hidden="true"></span>
                      {:else if recovery}
                        Retry deletion
                      {:else}
                        <svg class="action-icon" aria-hidden="true" viewBox="0 0 24 24"><path d="M19 6v14a2 2 0 0 1-2 2H7a2 2 0 0 1-2-2V6" /><path d="M3 6h18" /><path d="M8 6V4a2 2 0 0 1 2-2h4a2 2 0 0 1 2 2v2" /></svg>
                      {/if}
                    </button>
                  {/if}
                </div>
              </td>
            </tr>
          {/each}
        </tbody>
      </table>
    </div>
  {/if}

  <WorkerDriveGrants
    workspaceId={data.workspaceId}
    {workers}
    workersReady={catalogReady && !catalogRefreshing}
    canManage={data.workspace?.permissions.manage_runtimes === true}
  />
</section>

<dialog
  class="worker-delete-dialog"
  bind:this={deleteDialog}
  aria-labelledby="page-worker-delete-heading"
  oncancel={(event) => { event.preventDefault(); closeDeleteConfirmation(); }}
  onclose={() => { if (!deleteDialog?.open) closeDeleteConfirmation(); }}
>
  {#if deletionTarget && deletionCandidate}
    <h2 id="page-worker-delete-heading">Delete {deletionTarget.display_name || deletionTarget.label}?</h2>
    <p>Worker deletion cannot be undone. Normal deletion waits for required history recording.</p>
    <label class="discard-choice">
      <input type="checkbox" bind:checked={confirmUnrecordedDiscard} disabled={busyAction !== null} aria-describedby="page-worker-discard-warning" />
      <span>Force delete and discard unrecorded Session history</span>
    </label>
    <p id="page-worker-discard-warning">Unrecorded Session history may be permanently lost. Recorded Journal, Memory, and Subject records remain. Force delete does not bypass stopping, pins, or authorization, and does not delete Workdirs.</p>
    <div class="delete-dialog-actions">
      <button type="button" onclick={closeDeleteConfirmation}>Cancel</button>
      <button class="danger" type="button" disabled={busyAction !== null} onclick={() => deletionTarget && deletionCandidate && deleteWorker(deletionTarget, deletionCandidate)}>
        {confirmUnrecordedDiscard ? 'Force delete Worker' : 'Delete Worker'}
      </button>
    </div>
  {/if}
</dialog>

<style>
  .worker-delete-dialog {
    box-sizing: border-box;
    width: min(32rem, calc(100vw - 2 * var(--space-4)));
    max-height: calc(100dvh - 2 * var(--space-4));
    overflow: auto;
    padding: var(--space-4);
    border: 1px solid var(--line);
    color: var(--text);
    background: var(--bg);
    font-size: var(--font-size-body);
    line-height: var(--line-height-body);
    overflow-wrap: anywhere;
  }
  .worker-delete-dialog h2 { font-size: var(--font-size-body); color: var(--text-strong); }
  .worker-delete-dialog p, .discard-choice { margin-block: var(--space-3); }
  .discard-choice { display: flex; align-items: start; gap: var(--space-2); }
  .discard-choice input { flex: none; }
  .delete-dialog-actions { display: flex; flex-wrap: wrap; justify-content: end; gap: var(--space-2); }
  .delete-dialog-actions button {
    padding: var(--space-2) var(--space-3);
    border: 1px solid var(--line);
    border-radius: var(--radius-soft);
    background: var(--bg-raised);
    color: var(--text-strong);
    font: inherit;
    cursor: pointer;
  }
  .delete-dialog-actions button.danger { color: var(--danger); border-color: var(--danger); }
  .delete-dialog-actions button:hover:not(:disabled) { background: var(--interactive-hover); }
  .delete-dialog-actions button:active:not(:disabled) { background: var(--bg-subtle); }
  .delete-dialog-actions button:focus-visible, .discard-choice input:focus-visible { outline: 2px solid var(--accent); outline-offset: 2px; }
  .delete-dialog-actions button:disabled { opacity: 0.5; cursor: not-allowed; }

  .workers-page {
    min-width: 0;
    grid-template-columns: minmax(0, 1fr);
  }

  .workers-table-wrap {
    min-width: 0;
    overflow-x: auto;
  }

  .workers-table-wrap:focus-visible {
    outline: 2px solid var(--accent);
    outline-offset: 2px;
  }

  .worker-title-link {
    color: inherit;
    text-decoration: none;
  }

  .worker-title-link:hover,
  .worker-title-link:focus-visible {
    color: var(--accent);
    text-decoration: underline;
  }

  .worker-actions {
    display: inline-flex;
    align-items: center;
    gap: 0.35rem;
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

  .icon-action.recovery {
    width: auto;
    padding-inline: var(--space-2);
    white-space: nowrap;
  }

  .icon-action:hover:not(:disabled),
  .icon-action:focus-visible:not(:disabled) {
    border-color: var(--accent);
    color: var(--accent);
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
    animation: worker-action-spin 0.8s linear infinite;
  }

  @keyframes worker-action-spin {
    to {
      transform: rotate(360deg);
    }
  }
</style>
