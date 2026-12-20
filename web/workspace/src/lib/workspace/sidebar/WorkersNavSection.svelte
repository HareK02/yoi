<script lang="ts">
  import { untrack } from 'svelte';
  import Spinner from '#lib/workspace/console/Spinner.svelte';
  import WorkerRemovalStatus from '#lib/workspace/workers/WorkerRemovalStatus.svelte';
  import { notifyWorkerDeletion, notifyDeletionRefreshFailure } from '#lib/workspace/workers/worker-removal.ts';
  import { workerConsoleHref } from '#lib/workspace/resource-links.ts';
  import { pushWorkspaceAlert } from '#lib/workspace/alerts/store.ts';
  import {
    canRestoreWorker,
    createRestoreRequest,
    restoreWorkspaceWorker,
    restoreNotice,
    restoreErrorNotice,
    type RestoreRequest,
    canStopSidebarWorker,
    canDeleteSidebarWorker,
    deleteSidebarWorker,
    deletionErrorNotice,
    stopSidebarWorker,
    stopCleanupMessage,
  } from './worker-actions';
  import {
    workspaceWorkersStore,
    refreshWorkspaceWorkers,
    type SidebarWorker,
  } from './worker-subscription';
  import {
    canShowWorkerInSidebar,
    sidebarWorkerActivity,
    visibleWorkersForSidebar,
    workerOwnsSidebarPath,
  } from './workers';
  import { sidebarWorkdirMeta } from './worker-workdir-meta';

  const COLLAPSED_WORKER_COUNT = 6;
  type WorkerActionKind = 'restore' | 'stop' | 'delete';

  type Props = {
    currentPath?: string;
    workspaceId: string;
  };

  let { currentPath = '/', workspaceId }: Props = $props();
  let loading = $state(true);
  let workers = $state<SidebarWorker[]>([]);
  let expanded = $state(false);
  let openWorkerKey = $state<string | null>(null);
  let menuElement = $state<HTMLElement | null>(null);
  let menuTrigger = $state<HTMLButtonElement | null>(null);
  let restoreRetries = $state<Record<string, RestoreRequest>>({});
  let busyAction = $state<{ workerKey: string; kind: WorkerActionKind } | null>(null);
  let deleteDialog = $state<HTMLDialogElement>();
  let deleteTrigger: HTMLButtonElement | null = null;
  let deleteWorkerKey = $state<string | null>(null);
  let confirmUnrecordedDiscard = $state(false);
  let deletionTarget = $derived(workers.find((worker) => workerKey(worker) === deleteWorkerKey));
  let visibleWorkers = $derived(
    visibleWorkersForSidebar(workers, {
      workspaceId,
      currentPath,
      expanded,
      limit: COLLAPSED_WORKER_COUNT,
    }),
  );
  let hiddenWorkerCount = $derived(
    Math.max(0, workers.length - COLLAPSED_WORKER_COUNT),
  );

  function workerKey(worker: SidebarWorker): string {
    return `${worker.runtime_id}:${worker.worker_id}`;
  }

  function isBusy(worker: SidebarWorker, kind: WorkerActionKind): boolean {
    return busyAction?.workerKey === workerKey(worker) && busyAction.kind === kind;
  }

  function closeWorkerMenu(restoreFocus = false) {
    const trigger = menuTrigger;
    openWorkerKey = null;
    menuElement = null;
    menuTrigger = null;
    if (restoreFocus) queueMicrotask(() => trigger?.focus());
  }

  function toggleWorkerMenu(worker: SidebarWorker, trigger: HTMLButtonElement) {
    const key = workerKey(worker);
    if (openWorkerKey === key) {
      closeWorkerMenu();
      return;
    }
    openWorkerKey = key;
    menuTrigger = trigger;
    queueMicrotask(() => {
      menuElement?.querySelector<HTMLButtonElement>('button:not(:disabled)')?.focus();
    });
  }

  function handleWindowClick(event: MouseEvent) {
    if (!openWorkerKey) return;
    const target = event.target;
    const owner = target instanceof Element ? target.closest('[data-worker-actions]') : null;
    if (owner?.getAttribute('data-worker-actions') !== openWorkerKey) closeWorkerMenu();
  }

  function handleWindowKeydown(event: KeyboardEvent) {
    if (event.key !== 'Escape' || !openWorkerKey) return;
    event.preventDefault();
    closeWorkerMenu(true);
  }

  let lifetime = 0;

  function actionScope() {
    const id = workspaceId;
    const epoch = lifetime;
    return { workspaceId: id, isCurrent: () => lifetime === epoch && workspaceId === id };
  }

  async function restoreWorker(worker: SidebarWorker, retry = false) {
    const key = workerKey(worker);
    if (busyAction || (retry ? !restoreRetries[key] : restoreRetries[key] || !canRestoreWorker(worker))) return;
    const scope = actionScope();
    const request = retry ? restoreRetries[key] : createRestoreRequest(worker);
    closeWorkerMenu();
    busyAction = { workerKey: key, kind: 'restore' };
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
    } finally {
      if (scope.isCurrent()) busyAction = null;
    }
  }

  async function stopWorker(worker: SidebarWorker) {
    if (busyAction || !canStopSidebarWorker(worker)) return;
    const scope = actionScope();
    closeWorkerMenu();
    busyAction = { workerKey: workerKey(worker), kind: 'stop' };
    try {
      const cleanup = await stopSidebarWorker(scope.workspaceId, worker);
      if (!scope.isCurrent()) return;
      if (cleanup.length) {
        pushWorkspaceAlert('warning', stopCleanupMessage(cleanup), {
          title: 'Stop accepted; cleanup needs attention',
        });
      } else {
        pushWorkspaceAlert('info', `Stop accepted for ${worker.display_name || worker.label}. Check the refreshed Worker state for confirmation.`, {
          title: 'Stop accepted',
        });
      }
      await refreshWorkspaceWorkers(scope.workspaceId).catch(() => {
        if (scope.isCurrent()) pushWorkspaceAlert('warning', 'The Worker state could not be refreshed. Stop remains accepted; reload its current state before another action.', {
          title: 'Worker state unavailable',
        });
      });
    } catch (cause) {
      if (!scope.isCurrent()) return;
      pushWorkspaceAlert('error', cause instanceof Error ? cause.message : 'Worker stop failed', {
        title: 'Worker stop failed',
      });
    } finally {
      if (scope.isCurrent()) busyAction = null;
    }
  }

  function closeDeleteConfirmation() {
    deleteWorkerKey = null;
    confirmUnrecordedDiscard = false;
    deleteDialog?.close();
    if (deleteTrigger?.isConnected) deleteTrigger.focus();
    deleteTrigger = null;
  }

  function confirmDeleteWorker(worker: SidebarWorker) {
    if (busyAction || !canDeleteSidebarWorker(worker)) return;
    deleteTrigger = menuTrigger;
    closeWorkerMenu();
    deleteWorkerKey = workerKey(worker);
    confirmUnrecordedDiscard = false;
    queueMicrotask(() => {
      if (deleteWorkerKey !== workerKey(worker) || !deletionTarget || !canDeleteSidebarWorker(deletionTarget)) return;
      deleteDialog?.showModal();
      deleteDialog?.querySelector<HTMLButtonElement>('button')?.focus();
    });
  }

  $effect(() => {
    if (deleteWorkerKey && (!deletionTarget || !canDeleteSidebarWorker(deletionTarget))) {
      closeDeleteConfirmation();
    }
  });

  async function deleteWorker(worker: SidebarWorker) {
    if (busyAction || deleteWorkerKey !== workerKey(worker) || !canDeleteSidebarWorker(worker)) return;
    const scope = actionScope();
    const discard = confirmUnrecordedDiscard;
    closeDeleteConfirmation();
    busyAction = { workerKey: workerKey(worker), kind: 'delete' };
    try {
      const outcome = await deleteSidebarWorker(scope.workspaceId, worker, (input, init) => {
        if (!scope.isCurrent()) throw new Error('Worker action is no longer current');
        return fetch(input, init);
      }, { confirmUnrecordedDiscard: discard });
      if (!scope.isCurrent()) return;
      notifyWorkerDeletion(outcome, worker.resource_key);
      if ('status' in outcome) return;
      await refreshWorkspaceWorkers(scope.workspaceId).catch(() => {
        if (scope.isCurrent()) notifyDeletionRefreshFailure('Worker list');
      });
    } catch (cause) {
      if (!scope.isCurrent()) return;
      const notice = deletionErrorNotice(cause, worker.resource_key);
      pushWorkspaceAlert('error', notice.message, { title: notice.title });
    } finally {
      if (scope.isCurrent()) busyAction = null;
    }
  }

  $effect(() => {
    const id = workspaceId;
    lifetime++;
    busyAction = null;
    restoreRetries = {};
    expanded = false;
    untrack(closeWorkerMenu);
    untrack(closeDeleteConfirmation);
    const unsubscribe = workspaceWorkersStore(id).subscribe((state) => {
      loading = state.loading;
      workers = state.workers.filter(canShowWorkerInSidebar);
    });
    return () => {
      lifetime++;
      unsubscribe();
    };
  });
</script>

<svelte:window onclick={handleWindowClick} onkeydown={handleWindowKeydown} />

<section class="sidebar-nav-section" aria-labelledby="workers-heading">
  <div class="section-heading-row">
    <h2 id="workers-heading">
      <a
        class="section-heading-link"
        class:active={currentPath === `/w/${workspaceId}/workers`}
        href={`/w/${workspaceId}/workers`}
        aria-current={currentPath === `/w/${workspaceId}/workers` ? 'page' : undefined}
      >workers</a>
    </h2>
    <a
      class="section-action"
      class:active={currentPath === `/w/${workspaceId}/workers/new`}
      href={`/w/${workspaceId}/workers/new`}
      aria-current={currentPath === `/w/${workspaceId}/workers/new` ? 'page' : undefined}
    >
      New
    </a>
    {#if !loading && workers.length > 0}
      <span class="section-count">{workers.length}</span>
    {/if}
  </div>

  {#if loading}
    <p class="section-state">Checking workers…</p>
  {:else if workers.length === 0}
    <p class="section-state">No Workers are active.</p>
  {:else}
    <ul class="nav-list" aria-label="Workers">
      {#each visibleWorkers as worker (`${worker.runtime_id}:${worker.worker_id}`)}
        {@const href = workerConsoleHref(workspaceId, worker)}
        {@const activity = sidebarWorkerActivity(worker)}
        {@const key = workerKey(worker)}
        {@const label = worker.display_name || worker.label}
        {@const active = workerOwnsSidebarPath(workspaceId, worker, currentPath)}
        {@const workdir = sidebarWorkdirMeta(worker.workdir_attachments)}
        <li class="worker-nav-item" data-worker-actions={key}>
          <a
            href={href}
            class="worker-nav-link"
            class:active
            aria-current={active ? 'page' : undefined}
          >
            <span class="worker-status-indicator">
              {#if activity === 'worker-running'}
                <span class="worker-status-spinner"><Spinner label="Running" /></span>
              {:else if activity === 'subworker-running'}
                <span class="worker-status-spinner is-subworker"><Spinner label="SubWorker running" /></span>
              {:else if activity === 'idle'}
                <span class="worker-status-dot" aria-label="Idle"></span>
              {/if}
            </span>
            <span class="worker-nav-label">{label}</span>
            <small class="worker-nav-meta" title={workdir.details} aria-label={workdir.details}>
              {workdir.text}
            </small>
            {#if worker.removal}<WorkerRemovalStatus removal={worker.removal} compact />{/if}
          </a>
          <button
            class="worker-actions-trigger"
            class:open={openWorkerKey === key}
            type="button"
            aria-label={`Actions for ${label}`}
            aria-haspopup="menu"
            aria-expanded={openWorkerKey === key}
            onclick={(event) => toggleWorkerMenu(worker, event.currentTarget)}
          >
            <svg viewBox="0 0 24 24" aria-hidden="true">
              <circle cx="5" cy="12" r="1.5"></circle>
              <circle cx="12" cy="12" r="1.5"></circle>
              <circle cx="19" cy="12" r="1.5"></circle>
            </svg>
          </button>
          {#if openWorkerKey === key}
            <div class="worker-actions-menu" role="menu" aria-label={`Actions for ${label}`} bind:this={menuElement}>
              <button
                type="button"
                role="menuitem"
                disabled={busyAction !== null || !canRestoreWorker(worker) || Boolean(restoreRetries[key])}
                onclick={() => restoreWorker(worker)}
              >
                {isBusy(worker, 'restore') ? 'Restoring…' : 'Restore'}
              </button>
              {#if restoreRetries[key]}
                <button
                  type="button"
                  role="menuitem"
                  disabled={busyAction !== null}
                  onclick={() => restoreWorker(worker, true)}
                >Retry Restore</button>
                <p role="status">Restore outcome unresolved. Retry the same request to reconcile.</p>
              {/if}
              <button
                type="button"
                role="menuitem"
                disabled={busyAction !== null || !canStopSidebarWorker(worker)}
                onclick={() => stopWorker(worker)}
              >
                {isBusy(worker, 'stop') ? 'Stopping…' : 'Stop'}
              </button>
              <button
                class="danger"
                type="button"
                role="menuitem"
                disabled={busyAction !== null || !canDeleteSidebarWorker(worker)}
                onclick={() => confirmDeleteWorker(worker)}
              >
                {isBusy(worker, 'delete') ? 'Deleting…' : 'Delete'}
              </button>
            </div>
          {/if}
        </li>
      {/each}
    </ul>
    {#if workers.length > COLLAPSED_WORKER_COUNT}
      <button
        class="worker-overflow-toggle"
        type="button"
        aria-expanded={expanded}
        aria-label={expanded
          ? 'Collapse Worker list'
          : `Show ${hiddenWorkerCount} more Workers`}
        title={expanded
          ? 'Collapse Worker list'
          : `Show ${hiddenWorkerCount} more Workers`}
        onclick={() => (expanded = !expanded)}
      >
        <span class="worker-overflow-line" aria-hidden="true"></span>
        <svg
          class="worker-overflow-chevron"
          viewBox="0 0 24 24"
          aria-hidden="true"
        >
          <path d="m6 9 6 6 6-6"></path>
        </svg>
        <span class="worker-overflow-line" aria-hidden="true"></span>
      </button>
    {/if}
  {/if}
</section>

<dialog
  class="worker-delete-dialog"
  bind:this={deleteDialog}
  aria-labelledby="sidebar-worker-delete-heading"
  oncancel={(event) => { event.preventDefault(); closeDeleteConfirmation(); }}
  onclose={() => { if (!deleteDialog?.open) closeDeleteConfirmation(); }}
>
  {#if deletionTarget}
    <h2 id="sidebar-worker-delete-heading">Delete {deletionTarget.display_name || deletionTarget.label}?</h2>
    <p>Worker deletion cannot be undone. Normal deletion waits for required history recording.</p>
    <label class="discard-choice">
      <input type="checkbox" bind:checked={confirmUnrecordedDiscard} disabled={busyAction !== null} aria-describedby="sidebar-worker-discard-warning" />
      <span>Force delete and discard unrecorded Session history</span>
    </label>
    <p id="sidebar-worker-discard-warning">Unrecorded Session history may be permanently lost. Recorded Journal, Memory, and Subject records remain. Force delete does not bypass stopping, pins, or authorization, and does not delete Workdirs.</p>
    <div class="delete-dialog-actions">
      <button type="button" onclick={closeDeleteConfirmation}>Cancel</button>
      <button class="danger" type="button" disabled={busyAction !== null} onclick={() => deletionTarget && deleteWorker(deletionTarget)}>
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
</style>
