<script lang="ts">
  import { subjectsHref, subjectHref } from '#lib/workspace/subjektiv/routes.ts';
  import { onDestroy, onMount, tick } from "svelte";
  import BevelLine from "#lib/workspace/ui/BevelLine.svelte";
  import type { TicketDetail, TicketAssignmentTrackingProjection, TicketAssignmentTrackingHistoryPage, TicketAssignmentsPage, TicketAssignmentPrincipalSnapshot } from "#lib/generated/ticket-api.ts";
  import { assignmentPrincipalLabel } from "./ticket-panel.ts";
  import type { SubjektivSubjectResponse } from "#lib/generated/memory-api.ts";
  import { parseSubjektivSubjectListResponse, MEMORY_API_LOAD_POLICY } from "#lib/workspace/memory/api.ts";
  import { workspaceApiPath } from "#lib/workspace/api/http.ts";
  import { workspaceApiJson, workspaceApiJsonWithBody, formatDate } from "#lib/workspace/api/http.ts";
  import { parseTicketRoleAssignmentMutationResponse, TICKET_BROWSER_API_MAX_RESPONSE_BYTES } from "#lib/workspace/api/ticket-browser.ts";
  import { assignmentOperation, answerOperation, parseAnswerReceipt, parseAssignmentsPage, operationError, parseTracking, parseTrackingHistory, trackingPath, type ObservedOperation } from "#lib/workspace/api/ticket-operations.ts";
  let { workspaceId, ticket, refresh }: { workspaceId: string; ticket: TicketDetail; refresh: () => Promise<void> } = $props();
  const current = $derived(ticket.assignment_tracking.find((row) => row.current && row.role === "orchestrator"));
  let busy = $state(false);
  let pending = $state<ObservedOperation | null>(null);
  let error = $state<string | null>(null);
  let savedNotice = $state<string | null>(null);
  let pendingKind = $state<"assignment" | "answer">("assignment");
  let assignments = $state<TicketAssignmentsPage | null>(null);
  let assignmentPageBusy = $state(false);
  let answer = $state("");
  let subjectId = $state("");
  let editingAssignment = $state(false);
  let assignmentTrigger = $state<HTMLButtonElement>();
  let subjectSelect = $state<HTMLSelectElement>();
  let assignmentDraft = $state<Pick<TicketDetail, "assignments"> | null>(null);
  const assignmentChanged = $derived(editingAssignment && assignmentDraft !== null &&
    assignmentDraft.assignments.find((row) => row.role === "orchestrator")?.assignment_id !==
    ticket.assignments.find((row) => row.role === "orchestrator")?.assignment_id);
  async function openAssignment() {
    assignmentDraft = { assignments: ticket.assignments.map((row) => ({ ...row })) };
    const principal = current?.principal;
    subjectId = principal?.kind === "subject" ? principal.subject_id : "";
    editingAssignment = true;
    if (ticket.action_eligibility.can_assign_orchestrator && !subjectsLoaded && !subjectsBusy && !subjectsError) void readSubjects();
    await tick();
    subjectSelect?.focus();
  }
  async function closeAssignment() {
    if (busy || pending) return;
    editingAssignment = false; assignmentDraft = null; subjectId = "";
    await tick();
    assignmentTrigger?.focus();
  }
  let subjects = $state<SubjektivSubjectResponse[]>([]);
  let subjectsBusy = $state(false);
  let subjectsLoaded = $state(false);
  let subjectsError = $state<string | null>(null);
  let subjectsCursor = $state<string | null>(null);
  const principalReady = $derived(subjects.some((subject) => subject.id === subjectId && subject.state === "active"));
  function selectedPrincipal(): Extract<TicketAssignmentPrincipalSnapshot, { kind: "subject" }> | undefined {
    return principalReady ? { kind: "subject", subject_id: subjectId } : undefined;
  }
  async function readSubjects(more = false) {
    if (subjectsBusy) return;
    subjectsBusy = true; subjectsError = null;
    const query = new URLSearchParams({ limit: "100" });
    if (more && subjectsCursor) query.set("cursor", subjectsCursor);
    try {
      const page = await workspaceApiJson(workspaceApiPath(workspaceId, "/subjektiv/subjects") + "?" + query, parseSubjektivSubjectListResponse, MEMORY_API_LOAD_POLICY.maxResponseBytes);
      if (!alive) return;
      subjects = more ? [...new Map([...subjects, ...page.items].map((subject) => [subject.id, subject])).values()] : page.items;
      subjectsCursor = page.next_cursor ?? null;
      subjectsLoaded = true;
      // 再依頼の初期候補は観測済みの担当だけ。任意の先頭Subjectへは割り当てない。
      const observedPrincipal = current?.principal;
      if (!subjectId && observedPrincipal?.kind === "subject" && subjects.some((subject) => subject.id === observedPrincipal.subject_id && subject.state === "active")) subjectId = observedPrincipal.subject_id;
    } catch (cause) { if (alive) subjectsError = operationError(cause); }
    finally { subjectsBusy = false; }
  }
  let historyId = $state("");
  let retained = $state<TicketAssignmentTrackingProjection | null>(null);
  let history = $state<TicketAssignmentTrackingHistoryPage | null>(null);
  let historyError = $state<string | null>(null);
  let historyBusy = $state(false);
  let alive = true;
  onDestroy(() => { alive = false; });
  async function run(operation: ObservedOperation, kind: "assignment" | "answer" = pendingKind) {
    if (busy) return;
    busy = true; error = null; pending = operation; pendingKind = kind; savedNotice = null;
    try {
      if (kind === "answer") {
        await workspaceApiJsonWithBody(operation.path, { method: operation.method, body: operation.body }, parseAnswerReceipt, TICKET_BROWSER_API_MAX_RESPONSE_BYTES);
        if (!alive) return;
        savedNotice = "Comment saved for the Subject. Handling status is unchanged.";
        answer = "";
      } else {
        const result = await workspaceApiJsonWithBody(operation.path, { method: operation.method, body: operation.body }, parseTicketRoleAssignmentMutationResponse, TICKET_BROWSER_API_MAX_RESPONSE_BYTES);
        if (!alive) return;
        savedNotice = `Assignment operation saved: ${result.assignment?.assignment_id ?? "released"}.`;
        editingAssignment = false; assignmentDraft = null; subjectId = "";
      }
      pending = null;
      await refresh();
      await readAssignments();
    } catch (cause) { if (alive) error = savedNotice ? `Operation saved; latest projection unavailable. ${operationError(cause)}` : operationError(cause); }
    finally {
      busy = false;
      if (alive && kind === "assignment" && savedNotice && !editingAssignment) {
        await tick(); assignmentTrigger?.focus();
      }
    }
  }
  function delegate(clear = false) {
    if (busy || pending || assignmentChanged || !assignmentDraft) return;
    if (clear ? !ticket.action_eligibility.can_unassign_orchestrator : !ticket.action_eligibility.can_assign_orchestrator || !principalReady) return;
    void run(assignmentOperation(workspaceId, ticket.id, assignmentDraft, crypto.randomUUID(), clear, selectedPrincipal()), "assignment");
  }
  function submitAssignment(event: SubmitEvent) {
    event.preventDefault();
    if (current && current.tracking?.status !== "done" && !confirm("Replace this delegation with a new assignment to the selected Subject?")) return;
    delegate();
  }
  async function reconcile() {
    if (busy) return;
    busy = true;
    try { await refresh(); if (!alive) return; pending = null; error = null; savedNotice = null; await readAssignments(); }
    catch (cause) { if (alive) error = operationError(cause); }
    finally { busy = false; }
  }
  async function readHistory(assignmentId: string, more = false) {
    if (!assignmentId || historyBusy) return;
    historyBusy = true; historyError = null;
    const root = trackingPath(workspaceId, ticket.id);
    try {
      const rows = await workspaceApiJson(`${root}?${new URLSearchParams({ assignment_id: assignmentId })}`, parseTracking, TICKET_BROWSER_API_MAX_RESPONSE_BYTES);
      retained = rows[0] ?? null;
      const search = new URLSearchParams({ assignment_id: assignmentId, limit: "20" });
      if (more && history?.next_event_id) search.set("after_event_id", history.next_event_id);
      const page = await workspaceApiJson(`${root}/history?${search}`, parseTrackingHistory, TICKET_BROWSER_API_MAX_RESPONSE_BYTES);
      history = more && history ? { ...page, items: [...history.items, ...page.items] } : page;
      historyId = assignmentId;
    } catch (cause) { historyError = operationError(cause); }
    finally { historyBusy = false; }
  }

  async function readAssignments(more = false) {
    if (assignmentPageBusy) return;
    assignmentPageBusy = true;
    try {
      const query = new URLSearchParams({ limit: "20" });
      if (more && assignments?.next_assignment_id) query.set("after_assignment_id", assignments.next_assignment_id);
      const page = await workspaceApiJson(trackingPath(workspaceId, ticket.id) + "/assignments?" + query, parseAssignmentsPage, TICKET_BROWSER_API_MAX_RESPONSE_BYTES);
      if (!alive) return;
      assignments = more && assignments ? { ...page, items: [...assignments.items, ...page.items] } : page;
    } catch (cause) { historyError = operationError(cause); }
    finally { assignmentPageBusy = false; }
  }
  function submitAnswer(event: SubmitEvent) {
    event.preventDefault();
    if (!current || pending || !answer.trim()) return;
    void run(answerOperation(workspaceId, ticket.id, current, answer, crypto.randomUUID()), "answer");
  }
  onMount(() => { void readAssignments(); if (ticket.action_eligibility.can_assign_orchestrator) void readSubjects(); });
</script>
<section id="ticket-subject-handling" class="ticket-detail-section ticket-handling">
  <div class="ticket-section-heading">
    <h2>Subject handling</h2>
    <div class="handling-heading-actions">
      {#if ticket.action_eligibility.can_assign_orchestrator || ticket.action_eligibility.can_unassign_orchestrator}
        <button bind:this={assignmentTrigger} type="button" class="workspace-secondary-button" aria-label="Change responsible Subject" aria-expanded={editingAssignment} aria-controls="responsible-subject-editor" disabled={busy || pending !== null || editingAssignment} onclick={() => void openAssignment()}>+</button>
      {/if}
      <a href={`/w/${encodeURIComponent(workspaceId)}/orchestrator`}>All handling</a>
    </div>
  </div>
  {#if current}
    <p>{assignmentPrincipalLabel(current.principal)}</p>
    <p><strong>Self-reported handling: {current.tracking?.status ?? "unknown"}</strong></p>
    {#if current.tracking}
      <dl>
        {#if current.tracking.waiting_reason}<dt>Waiting reason</dt><dd>{current.tracking.waiting_reason}</dd>{/if}
        {#if current.tracking.progress}<dt>Progress</dt><dd>{current.tracking.progress}</dd>{/if}
        {#if current.tracking.next_action}<dt>Next action</dt><dd>{current.tracking.next_action}</dd>{/if}
        {#if current.tracking.result}<dt>Result of this handling</dt><dd>{current.tracking.result}</dd>{/if}
      </dl>
    {/if}
    {#if current.updated_at}<p>Updated {formatDate(current.updated_at)}</p>{/if}
    {#if current.migration_diagnostic}<p class="workspace-callout">{current.migration_diagnostic}</p>{/if}
    {#if current.tracking?.status === "done"}<p>This handling was returned. Ticket {ticket.state} is unchanged.</p>{/if}
    <details class="ticket-assignment-details"><summary>Assignment details</summary>
    <p>Assignment <code>{current.assignment_id}</code> · assigned by {current.assigned_by} · {formatDate(current.assigned_at)}</p>
    </details>
  {:else}<p class="workspace-empty-copy">No current Subject assignment.</p>{/if}
  {#if error}<p class="workspace-callout is-error" role="alert">{error}</p>{/if}
  {#if savedNotice}<p role="status">{savedNotice}</p>{/if}
  {#if pending}
    <p>Unresolved operation. New delegation is disabled until reconciled.</p>
    <button class="workspace-secondary-button" disabled={busy} onclick={() => pending && void run(pending)}>Retry exact operation</button>
    <button class="workspace-secondary-button" disabled={busy} onclick={() => void reconcile()}>Refresh and reconcile assignment</button>
  {/if}
  {#if ticket.state === "closed" && ticket.action_eligibility.can_assign_orchestrator}<p class="workspace-empty-copy">A delegation can be saved, but this closed case does not admit new work. Reopening the case is a separate decision and does not itself reissue handling.</p>{/if}
  {#if editingAssignment && (ticket.action_eligibility.can_assign_orchestrator || ticket.action_eligibility.can_unassign_orchestrator)}
    <form id="responsible-subject-editor" class="ticket-control-form assignment-principal" aria-label="Change responsible Subject" onsubmit={submitAssignment}>
      {#if assignmentChanged}<p class="workspace-callout" role="status">Responsibility changed while editing. Cancel and reopen to use the latest assignment.</p>{/if}
      {#if ticket.action_eligibility.can_assign_orchestrator}
        <fieldset disabled={busy || pending !== null || assignmentChanged}>
          <legend>Choose responsible Subject</legend>
          <label>Subject<select bind:this={subjectSelect} bind:value={subjectId} disabled={subjectsBusy}>
            <option value="">Select a Subject…</option>
            {#each subjects as subject (subject.id)}<option value={subject.id} disabled={subject.state !== "active"}>{subject.role} · {subject.id}{subject.state !== "active" ? " (retired)" : ""}</option>{/each}
          </select></label>
        </fieldset>
        {#if subjectsBusy}<p role="status">Loading Subjects…</p>{/if}
        {#if subjectsError}<p class="workspace-callout is-error" role="alert">Subjects: {subjectsError}</p><button type="button" class="workspace-secondary-button" disabled={subjectsBusy || busy || pending !== null} onclick={() => void readSubjects()}>Retry Subjects</button>{/if}
        {#if subjectsCursor}<button type="button" class="workspace-secondary-button" disabled={subjectsBusy || busy || pending !== null} onclick={() => void readSubjects(true)}>More Subjects</button>{/if}
        {#if !subjectsBusy && !subjectsError && !subjects.length}<p>No Subjects available. Create or configure a Subject in <a href={subjectsHref(workspaceId)}>Subjects</a>.</p>{/if}
        {#if current}<p>A new assignment keeps the previous result and release history. It does not start or stop a Worker.</p>{/if}
      {/if}
      <div class="handling-actions">
        {#if ticket.action_eligibility.can_assign_orchestrator}
          <button class="workspace-primary-button" disabled={busy || pending !== null || assignmentChanged || subjectsBusy || !principalReady}>{busy ? "Saving…" : !current ? "Assign Subject" : current.tracking?.status === "done" ? "Request again (new assignment)" : "Replace assignment"}</button>
        {/if}
        <button type="button" class="workspace-secondary-button" disabled={busy || pending !== null} onclick={() => void closeAssignment()}>Cancel</button>
        {#if current && ticket.action_eligibility.can_unassign_orchestrator}<button type="button" class="workspace-danger-button" disabled={busy || pending !== null || assignmentChanged} onclick={() => { if (confirm("Release responsibility? This does not stop any running Worker.")) delegate(true); }}>Release assignment</button>{/if}
      </div>
    </form>
  {/if}
  {#if ticket.state === "open" && current?.last_event_id && current.tracking && current.tracking.status !== "done" && current.principal.kind === "subject"}
    <form class="ticket-control-form ticket-subject-comment" aria-label="Send comment to Subject" onsubmit={submitAnswer}>
      <label>Comment to Subject<textarea bind:value={answer} rows="3" required disabled={busy || pending !== null}></textarea></label>
      <button class="workspace-secondary-button" disabled={busy || pending !== null || !answer.trim()}>Send comment to Subject</button>
    </form>
  {/if}
  <details class="ticket-assignment-history"><summary>Past assignment and release history</summary>
    {#if current}<button class="workspace-secondary-button" disabled={historyBusy} onclick={() => void readHistory(current.assignment_id)}>View handling history</button>{/if}
    {#if assignmentPageBusy}<p role="status">Loading assignment history…</p>{/if}
    {#each assignments?.items ?? [] as row (row.assignment_id)}<p><button class="workspace-secondary-button" disabled={historyBusy} onclick={() => void readHistory(row.assignment_id)}>{row.current ? "Current" : "Past"} · {row.tracking?.status ?? "unknown"} · {formatDate(row.assigned_at)}</button> <code>{row.assignment_id}</code>{#if row.release} · {row.release.action}{/if}{#if row.tracking?.result} · {row.tracking.result}{/if}</p>{/each}
    {#if assignments?.next_assignment_id}<button class="workspace-secondary-button" disabled={assignmentPageBusy} onclick={() => void readAssignments(true)}>More assignments</button>{/if}
    <form onsubmit={(event) => { event.preventDefault(); void readHistory(historyId); }}><label>Assignment identity<input bind:value={historyId} required /></label><button class="workspace-secondary-button" disabled={historyBusy}>Read assignment</button></form>
    {#if historyError}<p role="alert" class="workspace-callout is-error">{historyError}</p>{/if}
    {#if retained}
      <p><code>{retained.assignment_id}</code> · {retained.current ? "current" : "past"} · last handling {retained.tracking?.status ?? "unknown"}</p>
      {#if retained.tracking?.result}<p>Previous result: {retained.tracking.result}</p>{/if}
      {#if retained.release}<p>{retained.release.action} by {retained.release.actor} · {formatDate(retained.release.at)}</p>{#if retained.release.replacement_assignment_id}<button class="workspace-secondary-button" disabled={historyBusy} onclick={() => void readHistory(retained!.release!.replacement_assignment_id!)}>Read replacement assignment</button>{/if}{/if}
    {/if}
    {#if history}{#each history.items as entry (entry.event_id)}<article><p>{entry.tracking.status} · {formatDate(entry.at)}</p>{#if entry.tracking.waiting_reason}<p>Waiting reason: {entry.tracking.waiting_reason}</p>{/if}{#if entry.tracking.progress}<p>Progress: {entry.tracking.progress}</p>{/if}{#if entry.tracking.next_action}<p>Next action: {entry.tracking.next_action}</p>{/if}{#if entry.tracking.result}<p>Result: {entry.tracking.result}</p>{/if}</article>{/each}{#if history.next_event_id}<button class="workspace-secondary-button" disabled={historyBusy} onclick={() => void readHistory(historyId, true)}>More handling history</button>{/if}{/if}
  </details>
</section>
<BevelLine decorative />
{#if current?.principal.kind === "subject"}
  <details class="ticket-detail-section ticket-subject-worker">
    <summary>Subject and current Worker</summary>
    <p>Assignment follows the Subject across Worker replacement. Worker availability does not change handling status.</p>
    <a href={subjectHref(workspaceId, current.principal.subject_id)}>Open responsible Subject and current Worker</a>
  </details>
{:else if current}
  <p class="workspace-callout">Legacy assignment retained for audit only. Select a Subject to create a new assignment; old receipts do not authorize new work.</p>
{/if}
<style>
  .assignment-principal fieldset { min-width: 0; margin: var(--space-3) 0 0; padding: 0; border: 0; }
  .handling-heading-actions { display: flex; align-items: center; flex-wrap: wrap; gap: var(--space-2); }
  .assignment-principal select { width: 100%; min-width: 0; }
  .assignment-principal { min-width: 0; }
  .ticket-handling p { overflow-wrap: anywhere; }
  dl { display: grid; grid-template-columns: minmax(0, 1fr); gap: var(--space-1); }
  dd + dt { margin-top: var(--space-2); }
  dt { color: var(--text-muted); } dd { margin: 0; white-space: pre-wrap; overflow-wrap: anywhere; }
  code { overflow-wrap: anywhere; } .handling-actions { display: flex; gap: 0.5rem; flex-wrap: wrap; margin-block: 1rem; }
  article + article { margin-top: 1rem; }

</style>
