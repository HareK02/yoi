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
    onDecision: () => void;
    visible?: boolean;
    receipts?: ReturnType<typeof enrollmentReceipts>;
    ownsReceipts?: () => boolean;
  } = $props();
  let rows = $state<{ enrollment: RuntimeEnrollment; fingerprint: string }[]>([]);
  let loading = $state(true);
  let activeDecision = $state.raw<{ enrollmentId: string } | null>(null);
  let busyId = $derived(activeDecision?.enrollmentId ?? null);
  let loadError = $state<string | null>(null);
  let decisionError = $state<string | null>(null);
  let notice = $state<string | null>(null);
  let needsRefresh = $state(false);
  let unconfirmedEnrollment: string | null = null;
  let scopeGeneration = 0;
  let refreshGeneration = 0;
  let activeWorkspace: string | null = null;
  let heading = $state<HTMLHeadingElement>();
  let refreshButton = $state<HTMLButtonElement>();
  onDestroy(() => { scopeGeneration += 1; });

  function clearObservations() {
    rows = [];
    if (receipts === localReceipts) localReceipts.clear();
    notice = null;
    unconfirmedEnrollment = null;
    activeDecision = null;
    loadError = null;
    decisionError = null;
    needsRefresh = true;
    loading = false;
  }

  function withholdEnrollments(local: boolean) {
    // Fence local results immediately and withdraw the shared owner UI without
    // forwarding the response body or any error message.
    if (local) {
      scopeGeneration += 1;
      receipts.clear();
      clearObservations();
    }
    onAccessDenied();
  }

  function inScope(scope: number, id: string): boolean {
    return scope === scopeGeneration && id === workspaceId && hasAccess();
  }

  $effect(() => {
    const id = hasAccess() ? workspaceId : null;
    if (activeWorkspace === id) return;
    activeWorkspace = id;
    untrack(() => {
      scopeGeneration += 1;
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
    if (id !== workspaceId || !hasAccess()) return;
    const scope = scopeGeneration;
    const owns = ownsReceipts;
    const request = ++refreshGeneration;
    const currentRead = () => request === refreshGeneration && inScope(scope, id);
    loading = true;
    loadError = null;
    needsRefresh = true;
    try {
      const response = await listRuntimeEnrollments(id);
      if (!currentRead()) return;
      const next = await Promise.all(response.items.map(async (enrollment) => ({
        enrollment,
        fingerprint: await previewRuntimePublicKeyFingerprint(enrollment.intent.public_bundle.public_key),
      })));
      if (!currentRead()) return;
      rows = next.filter((row) => !receipts.has(row.enrollment.enrollment_id));
      if (unconfirmedEnrollment) {
        notice = next.some((row) => row.enrollment.enrollment_id === unconfirmedEnrollment)
          ? 'Pending list refreshed. Review the enrollment before deciding again.'
          : 'Enrollment is no longer pending. The previous decision outcome was not confirmed. Check CLI status for that enrollment; the current Runtime binding does not prove the earlier decision.';
        unconfirmedEnrollment = null;
        decisionError = null;
      }
      needsRefresh = false;
    } catch (cause) {
      if (cause instanceof RuntimeEnrollmentAccessDenied) {
        const local = inScope(scope, id);
        if (local || owns?.()) withholdEnrollments(local);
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
    if (!visible || loading || busyId || needsRefresh || !hasAccess() || receipts.has(enrollment.enrollment_id)) return;
    const scope = scopeGeneration;
    const id = workspaceId;
    const owns = ownsReceipts;
    const sentReceipts = receipts;
    const operation = { enrollmentId: enrollment.enrollment_id };
    activeDecision = operation;
    decisionError = null;
    notice = null;
    try {
      let result: RuntimeEnrollmentDecisionResult;
      try {
        result = await decideRuntimeEnrollment(id, enrollment, decision);
      } catch (cause) {
        if (cause instanceof RuntimeEnrollmentAccessDenied) {
          const local = inScope(scope, id);
          if (local || owns?.()) withholdEnrollments(local);
        } else if (inScope(scope, id)) {
          // A list read started before this response cannot discharge the refresh requirement.
          refreshGeneration += 1;
          loading = false;
          needsRefresh = true;
          if (cause instanceof RuntimeEnrollmentDecisionConflict) {
            decisionError = cause.message;
          } else {
            unconfirmedEnrollment = enrollment.enrollment_id;
            decisionError = withReportedCause('Enrollment decision outcome is unknown. Refresh enrollments before another decision. A failed response does not prove the decision was not saved.', cause);
          }
        }
        return;
      }
      const local = inScope(scope, id);
      if (!local && !owns?.()) return;
      const { enrollment: terminal } = result;
      // A stale pending snapshot cannot undo the exact terminal observation.
      let terminalNotice: string;
      if (local) rows = rows.filter((row) => row.enrollment.enrollment_id !== terminal.enrollment_id);
      const bindingConcern = terminal.state === 'approved' ? approvalBindingConcern(terminal) : null;
      if (result.kind === 'already_terminal') {
        terminalNotice = terminal.state === 'expired'
          ? 'This enrollment has already expired. This request did not change it.'
          : `This enrollment is already ${terminal.state}. This request did not change it.`;
        if (bindingConcern) terminalNotice += ` For the earlier approval, ${bindingConcern}`;
        sentReceipts.add(terminal.enrollment_id, { notice: terminalNotice, approval: null });
        if (local) heading?.focus();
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
      sentReceipts.add(terminal.enrollment_id, {
        notice: terminalNotice,
        approval: terminal.state === 'approved' && terminal.binding_id ? {
          runtimeId: terminal.intent.public_bundle.identity_id,
          binding: terminal.binding_id,
          settledAt: performance.now(),
        } : null,
      });
      if (!inScope(scope, id)) return;
      heading?.focus();
      onDecision();
      await refresh(id);
    } finally {
      // Cleanup still belongs only to this decision, never a later one after Workspace A→B→A.
      if (activeDecision === operation) activeDecision = null;
      if (inScope(scope, id) && needsRefresh) {
        await tick();
        if (inScope(scope, id)) refreshButton?.focus();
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
  {#if decisionError}<p role="alert" class="section-state error">{decisionError}</p>{/if}
  {#if loadError}<p role="alert" class="section-state error">{loadError}</p>{/if}
  {#if loading}<p role="status" class="section-state">Reading pending Runtime enrollments…</p>{/if}
  {#if rows.length === 0 && !loading && !loadError}
    <p class="section-state">No pending Runtime enrollments.</p>
  {/if}
  <ul class="enrollment-list">
    {#each rows as { enrollment, fingerprint } (enrollment.enrollment_id)}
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
