<script lang="ts">
  import { onDestroy, tick, untrack } from 'svelte';
  import type { RuntimeEnrollment, RuntimeEnrollmentDecision, RuntimeEnrollmentDecisionResult } from '#lib/workspace/api/runtime-enrollments.ts';
  import { listRuntimeEnrollments, decideRuntimeEnrollment, RuntimeEnrollmentAccessDenied, RuntimeEnrollmentDecisionConflict } from '#lib/workspace/api/runtime-enrollments.ts';
  import { RuntimeControlHttpError } from '#lib/workspace/failure/runtime-control.ts';
  import { previewRuntimePublicKeyFingerprint } from '#lib/workspace/api/runtime-management.ts';

  import { enrollmentReceipts } from './runtime-enrollment-receipts.svelte.ts';

  const localReceipts = enrollmentReceipts();
  let { workspaceId, hasAccess, onAccessDenied, onDecision, visible = true, receipts = localReceipts, ownsReceipts }: {
    workspaceId: string;
    hasAccess: () => boolean;
    onAccessDenied: () => void;
    onDecision: () => void | Promise<void>;
    visible?: boolean;
    receipts?: ReturnType<typeof enrollmentReceipts>;
    ownsReceipts?: () => boolean;
  } = $props();
  type Receipts = ReturnType<typeof enrollmentReceipts>;
  let rows = $state.raw<{ enrollment: RuntimeEnrollment; fingerprint: string }[]>([]);
  // Also hide rows from a snapshot already rendered in a remounted child.
  let visibleRows = $derived(rows.filter((row) => !receipts.has(row.enrollment.enrollment_id)));
  let loading = $state(true);
  let busyId = $derived(receipts.active?.enrollmentId ?? null);
  let loadError = $state<string | null>(null);
  let notice = $state<string | null>(null);
  let observedReadBarrier = $state.raw<object | null>(null);
  let needsRefresh = $derived(observedReadBarrier !== receipts.readBarrier || receipts.issue !== null);
  let scopeGeneration = 0;
  let refreshGeneration = 0;
  let activeWorkspace: string | null = null;
  let activeReceipts: Receipts | null = null;
  let heading = $state<HTMLHeadingElement>();
  let refreshButton = $state<HTMLButtonElement>();
  onDestroy(() => { scopeGeneration += 1; activeWorkspace = null; });

  function clearObservations() {
    rows = [];
    notice = null;
    loadError = null;
    observedReadBarrier = null;
    loading = false;
  }

  function withholdEnrollments(store: Receipts, local: boolean, notify: () => void) {
    // Fence the affected visit immediately without forwarding the denial body.
    if (local) {
      scopeGeneration += 1;
      activeWorkspace = null;
      clearObservations();
    }
    store.clear();
    notify();
  }

  function inScope(scope: number, id: string, store: Receipts): boolean {
    return scope === scopeGeneration && id === activeWorkspace && id === workspaceId &&
      store === activeReceipts && store === receipts && hasAccess();
  }

  $effect(() => {
    const id = hasAccess() ? workspaceId : null;
    const store = receipts;
    if (activeWorkspace === id && activeReceipts === store) return;
    activeWorkspace = id;
    activeReceipts = store;
    untrack(() => {
      scopeGeneration += 1;
      localReceipts.clear();
      clearObservations();
      if (id !== null) void refresh(id);
    });
  });

  function withReportedCause(message: string, cause: unknown): string {
    return cause instanceof RuntimeControlHttpError && cause.receipt.kind === 'problem'
      ? `${message} Server reported: ${cause.message}`
      : message;
  }

  async function refresh(id = workspaceId): Promise<void> {
    const scope = scopeGeneration;
    const store = receipts;
    const owns = ownsReceipts;
    const notifyDenied = onAccessDenied;
    const local = () => inScope(scope, id, store);
    const ownsVisit = () => owns ? owns() : local();
    if (!local() || !ownsVisit()) return;
    const request = ++refreshGeneration;
    const barrier = store.readBarrier;
    const currentRead = () => request === refreshGeneration && local() && ownsVisit();
    loading = true;
    loadError = null;
    observedReadBarrier = null;
    try {
      const response = await listRuntimeEnrollments(id);
      if (!currentRead()) return;
      const next = await Promise.all(response.items.map(async (enrollment) => ({
        enrollment,
        fingerprint: await previewRuntimePublicKeyFingerprint(enrollment.intent.public_bundle.public_key),
      })));
      if (!currentRead()) return;
      rows = next;
      observedReadBarrier = barrier;
      const previous = store.observeRead(barrier);
      if (previous?.kind === 'unknown') {
        notice = next.some((row) => row.enrollment.enrollment_id === previous.enrollmentId)
          ? 'Pending list refreshed. Review the enrollment before deciding again.'
          : 'Enrollment is no longer pending. The previous decision outcome was not confirmed. Check CLI status for that enrollment; the current Runtime binding does not prove the earlier decision.';
      }
    } catch (cause) {
      if (cause instanceof RuntimeEnrollmentAccessDenied) {
        if (ownsVisit()) withholdEnrollments(store, local(), notifyDenied);
      } else if (currentRead()) {
        rows = [];
        loadError = withReportedCause('Pending Runtime enrollments could not be refreshed.', cause);
      }
    } finally {
      if (currentRead()) loading = false;
    }
  }

  function approvalBindingConcern(terminal: RuntimeEnrollment): string | null {
    switch (terminal.follow_up) {
      case 'local_registration_failed': return 'local registration did not finish.';
      case 'binding_observation_unavailable': return 'the current Runtime binding could not be confirmed.';
      case 'connection_observation_unavailable': return 'the connection observation is unavailable.';
      default: return terminal.binding_current ? null : 'its binding is no longer current.';
    }
  }

  async function decide(enrollment: RuntimeEnrollment, decision: RuntimeEnrollmentDecision): Promise<void> {
    const scope = scopeGeneration;
    const id = workspaceId;
    const owns = ownsReceipts;
    const store = receipts;
    const notifyDenied = onAccessDenied;
    const local = () => inScope(scope, id, store);
    const ownsVisit = () => owns ? owns() : local();
    if (!visible || loading || !local() || !ownsVisit() || observedReadBarrier === null ||
      !rows.some((row) => row.enrollment === enrollment)) return;
    // Recheck the reviewed snapshot, terminal receipt and reservation synchronously
    // before the POST; a disabled control alone does not fence stale handlers.
    const operation = store.reserve(enrollment.enrollment_id, observedReadBarrier);
    if (!operation) return;
    notice = null;
    try {
      let result: RuntimeEnrollmentDecisionResult;
      try {
        result = await decideRuntimeEnrollment(id, enrollment, decision);
      } catch (cause) {
        if (!ownsVisit() || store.active !== operation) return;
        if (cause instanceof RuntimeEnrollmentAccessDenied) {
          withholdEnrollments(store, local(), notifyDenied);
        } else if (cause instanceof RuntimeEnrollmentDecisionConflict) {
          store.requireRefresh(operation, { kind: 'conflict', message: cause.message });
        } else {
          store.requireRefresh(operation, {
            kind: 'unknown',
            message: withReportedCause('Enrollment decision outcome is unknown. Refresh enrollments before another decision. A failed response does not prove the decision was not saved.', cause),
          });
        }
        return;
      }
      if (!ownsVisit() || store.active !== operation) return;
      const { enrollment: terminal } = result;
      let terminalNotice: string;
      const bindingConcern = terminal.state === 'approved' ? approvalBindingConcern(terminal) : null;
      if (result.kind === 'already_terminal') {
        terminalNotice = terminal.state === 'expired'
          ? 'This enrollment has already expired. This request did not change it.'
          : `This enrollment is already ${terminal.state}. This request did not change it.`;
        if (bindingConcern) terminalNotice += ` For the earlier approval, ${bindingConcern}`;
        store.add(terminal.enrollment_id, { notice: terminalNotice, approval: null });
        if (local()) heading?.focus();
        // This was a terminal observation, not a saved decision to announce or refresh for.
        return;
      }
      if (terminal.state === 'rejected') {
        terminalNotice = 'Enrollment rejected. No binding was created.';
      } else if (bindingConcern) {
        terminalNotice = `Enrollment approved, but ${bindingConcern} Inspect the Runtime before continuing.`;
      } else if (!terminal.connection_test) {
        terminalNotice = 'Enrollment approved. Binding registered; connection not tested.';
      } else if (terminal.connection_test.status === 'compatible') {
        terminalNotice = 'Enrollment approved. Signed ping succeeded at the recorded test time; each request authenticates independently.';
      } else {
        terminalNotice = `Enrollment approved. Connection test failed (${terminal.connection_test.failure_kind}); this is not a successful connection.`;
      }
      store.add(terminal.enrollment_id, {
        notice: terminalNotice,
        approval: terminal.state === 'approved' && terminal.binding_id ? {
          runtimeId: terminal.intent.public_bundle.identity_id,
          binding: terminal.binding_id,
          settledAt: performance.now(),
        } : null,
      });
      if (!local()) return;
      const previousHeading = heading;
      previousHeading?.focus();
      const hadFocus = previousHeading === document.activeElement;
      await Promise.all([onDecision(), refresh(id)]);
      await tick();
      // The authority refresh can remove the section from the DOM. Restore only
      // focus displaced by that refresh, not focus the user moved elsewhere.
      if (hadFocus && local() && visible && heading !== previousHeading &&
        document.activeElement === document.body) heading?.focus();
    } finally {
      // Only release our own reservation, even after Workspace A→B→A.
      store.release(operation);
      if (local() && store.issue?.enrollmentId === operation.enrollmentId) {
        await tick();
        if (local()) refreshButton?.focus();
      }
    }
  }
</script>

{#if visible}
<section class="enrollments" aria-labelledby="enrollments-heading" aria-busy={loading || busyId !== null}>
  <header class="enrollment-header">
    <h2 id="enrollments-heading" bind:this={heading} tabindex="-1">Pending enrollment</h2>
    <button bind:this={refreshButton} type="button" disabled={loading || busyId !== null} onclick={() => refresh()}>
      {loading ? 'Refreshing enrollments…' : 'Refresh enrollments'}
    </button>
  </header>
  <p class="enrollment-help">Review the Runtime identity and endpoint before approving this Workspace binding. Pending requests are not connected. Rejecting a request does not revoke or remove a registered Runtime.</p>
  {#if notice || receipts.last}<p role="status" class="section-state">{notice ?? receipts.last?.notice}</p>{/if}
  {#if receipts.issue}<p role="alert" class="section-state error">{receipts.issue.message}</p>{/if}
  {#if loadError}<p role="alert" class="section-state error">{loadError}</p>{/if}
  {#if loading}<p role="status" class="section-state">Reading pending Runtime enrollments…</p>{/if}
  {#if visibleRows.length === 0 && !loading && !loadError}
    <p class="section-state">No pending Runtime enrollments.</p>
  {/if}
  <ul class="enrollment-list">
    {#each visibleRows as { enrollment, fingerprint } (enrollment.enrollment_id)}
      <li>
        <h3>{enrollment.intent.display_name || enrollment.intent.public_bundle.identity_id}</h3>
        <p class="pending-state">Pending · Not connected</p>
        <dl>
          <div><dt>Runtime identity</dt><dd><code>{enrollment.intent.public_bundle.identity_id}</code></dd></div>
          <div><dt>Endpoint</dt><dd><code>{enrollment.intent.endpoint}</code></dd></div>
          <div><dt>Public key</dt><dd><code>{enrollment.intent.public_bundle.public_key}</code></dd></div>
          <div><dt>Key fingerprint</dt><dd><code>{fingerprint}</code></dd></div>
        </dl>
        <div class="enrollment-actions">
          <button type="button" disabled={loading || busyId !== null || needsRefresh} onclick={() => decide(enrollment, 'approve')}>{busyId === enrollment.enrollment_id ? 'Saving decision…' : 'Approve'}</button>
          <button type="button" disabled={loading || busyId !== null || needsRefresh} onclick={() => decide(enrollment, 'reject')}>Reject</button>
        </div>
        <details>
          <summary>Submission details</summary>
          <dl>
            <div><dt>Enrollment ID</dt><dd><code>{enrollment.enrollment_id}</code></dd></div>
            <div><dt>Workspace key</dt><dd><code>{enrollment.intent.workspace_key_id}</code></dd></div>
          </dl>
        </details>
      </li>
    {/each}
  </ul>
</section>
{/if}

<style>
  .enrollments { min-width: 0; }
  button { display: inline-flex; align-items: center; justify-content: center; border: 1px solid var(--line); border-radius: var(--radius-soft); padding: var(--space-2) var(--space-3); background: var(--bg-raised); color: var(--text-strong); font: inherit; cursor: pointer; }
  button:hover:not(:disabled) { background: var(--interactive-hover); }
  button:active:not(:disabled) { background: var(--interactive-selected); }
  button:disabled { cursor: not-allowed; opacity: 0.55; }
  button:focus-visible, summary:focus-visible { outline: 2px solid var(--accent); outline-offset: 2px; }
  .section-state { font-size: var(--font-size-body); line-height: var(--line-height-body); }
  .enrollment-header { display: flex; align-items: center; justify-content: space-between; flex-wrap: wrap; gap: var(--space-3); }
  h2 { margin: 0; font-size: var(--font-size-body); line-height: var(--line-height-body); }
  h3 { margin: 0; font-size: var(--font-size-body); line-height: var(--line-height-body); overflow-wrap: anywhere; }
  .enrollment-actions { display: flex; gap: var(--space-2); flex-wrap: wrap; }
  .enrollment-help { color: var(--text-muted); margin-block: var(--space-3) var(--space-4); max-width: 85ch; }
  .enrollment-list { list-style: none; padding: 0; margin: 0; display: grid; gap: var(--space-5); }
  .enrollment-list li { min-width: 0; }
  .pending-state { margin-block: var(--space-1) var(--space-3); color: var(--warning); }
  dl { margin-block: var(--space-3); display: grid; gap: var(--space-2); }
  dl > div { display: grid; grid-template-columns: 10rem minmax(0, 1fr); gap: var(--space-2); }
  dt { color: var(--text-muted); }
  dd { margin: 0; min-width: 0; overflow-wrap: anywhere; }
  code { font-family: var(--font-mono); }
  details { margin-top: var(--space-3); }
  summary { cursor: pointer; color: var(--text-muted); }
  @media (max-width: 640px) { dl > div { grid-template-columns: minmax(0, 1fr); gap: var(--space-1); } }
</style>
