<script lang="ts">
  import { onDestroy, onMount, tick, untrack } from "svelte";
  import type {
    TicketClosureReason,
    TicketDetail,
  } from "#lib/generated/ticket-api.ts";
  import { createTicketParentClient } from "#lib/workspace/api/ticket-parent.ts";
  import { browserSession } from "#lib/workspace/auth/session-state.ts";
  import { ticketHref } from "#lib/workspace/resource-links.ts";
  import {
    MAX_VISIBLE_CHILDREN,
    TicketParentController,
  } from "./ticket-parent-controller.ts";

  let { workspaceId, routeTicketId, ticket, refreshToken }: {
    workspaceId: string;
    routeTicketId: string;
    ticket: TicketDetail;
    // 共通invalidate用。参照が変わると再取得し、ticketの参照更新も同様に扱う。
    refreshToken?: unknown;
  } = $props();
  // Bind recovery to the admitted authentication, not just this tab. A
  // different login requires fresh page data; don't reuse a prior snapshot.
  function principal() {
    const session = browserSession.snapshot;
    if (browserSession.verifiedGeneration === null || session.kind !== "ready" ||
      !session.value.actor || !session.value.authentication_reference) return null;
    return JSON.stringify([session.value.actor.account_id, session.value.authentication_reference]);
  }
  const owner = principal();
  const storageKey = (key: string) => JSON.stringify([owner, key]);
  const controller = new TicketParentController(
    createTicketParentClient(),
    {
      getItem: (key) => sessionStorage.getItem(storageKey(key)),
      setItem: (key, value) => sessionStorage.setItem(storageKey(key), value),
      removeItem: (key) => sessionStorage.removeItem(storageKey(key)),
    },
  );
  let mounted = $state(false);
  onMount(() => {
    return browserSession.subscribe(() => {
      mounted = owner !== null && principal() === owner;
      if (!mounted) {
        selectedIdentity = "";
        controller.suspend();
      }
    });
  });
  let query = $state("");
  let reference = $state("");
  let selectedId = $state("");
  let searched = $state(false);
  let editing = $state(false);
  let editButton = $state<HTMLButtonElement>();
  let searchInput = $state<HTMLInputElement>();
  let refreshQueued = $state(false);
  let childrenRetryMore = $state(false);
  const selected = $derived(
    $controller.candidates.find((item) => item.id === selectedId) ?? null,
  );
  const editBlocked = $derived(
    $controller.saving || $controller.pending !== null ||
      $controller.loadingParent || $controller.parentError !== null ||
      $controller.retentionError !== null,
  );
  const childrenSearch = $derived(
    `/w/${encodeURIComponent(workspaceId)}/tickets?${
      new URLSearchParams({ q: `parent:${ticket.resource_key}` })
    }`,
  );
  let selectedIdentity = "";
  let observedTicket: TicketDetail | undefined;
  let observedRefreshToken: unknown;
  $effect(() => {
    if (!mounted) return;
    const ws = workspaceId;
    const id = routeTicketId;
    const currentTicket = ticket;
    const loadedId = currentTicket.id;
    const token = refreshToken;
    untrack(() => {
      const identity = JSON.stringify([ws, id, loadedId]);
      const changed = currentTicket !== observedTicket ||
        token !== observedRefreshToken;
      observedTicket = currentTicket;
      observedRefreshToken = token;
      if (identity === selectedIdentity) {
        if (changed && loadedId === id) refreshQueued = true;
        return;
      }
      selectedIdentity = identity;
      refreshQueued = false;
      childrenRetryMore = false;
      editing = false;
      resetDraft();
      if (loadedId !== id) {
        controller.suspend();
        return;
      }
      void controller.select(
        ws,
        id,
        currentTicket.parent_link,
        currentTicket.action_eligibility.can_set_parent,
      );
    });
  });
  $effect(() => {
    if (!mounted) return;
    controller.setEligibility(ticket.action_eligibility.can_set_parent);
  });
  // controllerの読取中・保存中のguardで共通refreshを落とさず、完了後にまとめて読む。
  // selectによる再初期化はせず、編集中の候補と結果不明の要求を保持する。
  $effect(() => {
    if (
      !refreshQueued || $controller.loadingParent ||
      $controller.loadingChildren || $controller.saving ||
      $controller.workspaceId !== workspaceId ||
      $controller.ticketId !== routeTicketId || ticket.id !== routeTicketId
    ) return;
    untrack(() => {
      refreshQueued = false;
      childrenRetryMore = false;
      void controller.readParent();
      void controller.readChildren();
    });
  });
  onDestroy(() => controller.dispose());

  function closureLabel(reason: TicketClosureReason | null): string {
    if (reason === null) return "reason unavailable";
    return typeof reason === "string" ? reason : reason.other;
  }
  function resetDraft(): void {
    query = "";
    reference = "";
    selectedId = "";
    searched = false;
  }
  async function beginEdit(): Promise<void> {
    editing = true;
    await tick();
    searchInput?.focus();
  }
  async function cancelEdit(): Promise<void> {
    editing = false;
    resetDraft();
    await tick();
    editButton?.focus();
  }
  async function changeParent(parent: typeof selected): Promise<void> {
    const identity = selectedIdentity;
    if (!owner || principal() !== owner) return;
    await controller.change(parent, crypto.randomUUID());
    if (identity !== selectedIdentity || !$controller.saved || $controller.pending) {
      return;
    }
    await cancelEdit();
  }
  function readChildren(more = false): void {
    if ($controller.loadingChildren) return;
    childrenRetryMore = more;
    void controller.readChildren(more);
  }
  function search(byReference = false): void {
    selectedId = "";
    searched = true;
    void controller.search(byReference ? reference : query, byReference);
  }
</script>

{#if mounted && $controller.workspaceId === workspaceId && $controller.ticketId === routeTicketId && ticket.id === routeTicketId}
  <section
    class="ticket-detail-section ticket-hierarchy"
    aria-label="Parent and children"
  >
    <div class="ticket-section-heading">
      <h2>Parent and children</h2>
      {#if $controller.canSetParent && !editing}
        <button
          bind:this={editButton}
          class="workspace-secondary-button"
          type="button"
          disabled={editBlocked || !$controller.parent}
          onclick={() => void beginEdit()}
        >{$controller.parent?.observation.parent_ticket_id ? "Edit parent" : "Set parent"}</button>
      {/if}
    </div>
    {#if $controller.parent?.parent}
      {@const parent = $controller.parent.parent}
      <div class="hierarchy-parent">
        <h3>Parent</h3>
        <a class="hierarchy-link" href={ticketHref(workspaceId, parent)}>
          <strong>{parent.resource_key}</strong> {parent.title}
          <span>{parent.state}{parent.state === "closed"
              ? ` · ${closureLabel(parent.closure_reason)}`
              : ""}</span>
        </a>
      </div>
    {:else if $controller.parent?.observation.parent_ticket_id}
      <p>Parent details unavailable.</p>
    {:else if $controller.parent && !$controller.parentError}
      <p class="workspace-empty-copy">No parent.</p>
    {/if}
    {#if $controller.loadingParent}
      <p role="status">Loading parent…</p>
    {/if}
    {#if $controller.parentError}
      <p class="workspace-callout is-error" role="alert">
        Could not load parent. {$controller.parentError}
      </p>
      <button
        class="workspace-secondary-button"
        type="button"
        disabled={$controller.loadingParent || $controller.saving}
        onclick={() => void controller.readParent()}
      >Retry loading parent</button>
    {/if}
    {#if $controller.retentionError}
      <p class="workspace-callout is-error" role="alert">
        {$controller.retentionError}
      </p>
    {/if}
    {#if $controller.operationError}
      <p class="workspace-callout is-error" role="alert">
        {$controller.operationError}
      </p>
    {/if}
    {#if $controller.saved}
      <p role="status">Parent change saved.</p>
    {/if}
    {#if $controller.pending}
      <p>Unresolved parent operation retained. New changes are blocked.</p>
      {#if $controller.canSetParent && $controller.parent && !$controller.parentError}
        <button
          class="workspace-secondary-button"
          type="button"
          disabled={$controller.saving || $controller.loadingParent}
          onclick={() => principal() === owner && void controller.retry()}
        >Retry exact parent operation</button>
      {/if}
      <button
        class="workspace-secondary-button"
        type="button"
        disabled={$controller.saving || $controller.loadingParent}
        onclick={() => void controller.readParent()}
      >Reread and reconcile parent</button>
      {#if $controller.pending.rejected && $controller.reconciled}
        <button
          class="workspace-secondary-button"
          type="button"
          disabled={$controller.saving}
          onclick={() => controller.useRefreshedObservation()}
        >Use refreshed parent observation</button>
      {:else if $controller.reconciled}
        <p>
          The latest observation does not confirm this operation. Its original key
          and body remain available for exact retry; a different parent alone does
          not prove failure.
        </p>
      {/if}

    {/if}
    {#if editing && $controller.canSetParent}
      <div class="parent-editor" role="group" aria-label="Edit parent">
        <div class="hierarchy-actions">
          <h3>Edit parent</h3>
          <button
            class="workspace-secondary-button"
            type="button"
            disabled={$controller.saving}
            onclick={() => void cancelEdit()}
          >Cancel</button>
        </div>
        <form
          class="ticket-control-form"
          onsubmit={(event) => {
            event.preventDefault();
            search();
          }}
        >
          <label>
            Search existing Tickets
            <input
              bind:this={searchInput}
              bind:value={query}
              disabled={editBlocked || $controller.searching}
              required
            />
          </label>
          <button
            class="workspace-secondary-button"
            type="submit"
            disabled={editBlocked || $controller.searching || !query.trim()}
          >Search Tickets</button>
        </form>
        <form
          class="ticket-control-form"
          onsubmit={(event) => {
            event.preventDefault();
            search(true);
          }}
        >
          <label>
            Ticket reference
            <input
              bind:value={reference}
              placeholder="T-804"
              disabled={editBlocked || $controller.searching}
              required
            />
          </label>
          <button
            class="workspace-secondary-button"
            type="submit"
            disabled={editBlocked || $controller.searching || !reference.trim()}
          >Find Ticket by reference</button>
        </form>
        {#if $controller.searching}
          <p role="status">Finding Tickets…</p>
        {/if}
        {#if searched && $controller.searchError}
          <p class="workspace-callout is-error" role="alert">
            {$controller.searchError}
          </p>
        {/if}
        {#if searched && $controller.candidates.length > 0}
          <fieldset disabled={editBlocked}>
            <legend>Choose existing parent</legend>
            {#each $controller.candidates as candidate (candidate.id)}
              <label class="parent-candidate">
                <input
                  type="radio"
                  name="parent-ticket"
                  value={candidate.id}
                  bind:group={selectedId}
                />
                <span>
                  <strong>{candidate.resource_key}</strong> {candidate.title}
                  <small>{candidate.state}{candidate.state === "closed"
                      ? ` · ${closureLabel(candidate.closure_reason)}`
                      : ""}</small>
                </span>
              </label>
            {/each}
          </fieldset>
          <button
            class="workspace-secondary-button"
            type="button"
            disabled={editBlocked || !selected || selected.id === $controller.parent?.observation.parent_ticket_id}
            onclick={() => selected && void changeParent(selected)}
          >Set selected parent</button>
        {:else if searched && !$controller.searching && !$controller.searchError}
          <p class="workspace-empty-copy">No other matching Tickets.</p>
        {/if}
        {#if searched && $controller.candidatesTruncated}
          <p>
            More matches are omitted. Refine the search or use an exact Ticket
            reference.
          </p>
        {/if}
        {#if $controller.parent?.observation.parent_ticket_id}
          <button
            class="workspace-secondary-button"
            type="button"
            disabled={editBlocked}
            onclick={() => void changeParent(null)}
          >Unlink parent</button>
        {/if}
      </div>
    {/if}

    {#if $controller.children && $controller.children.items.length > 0}
      <h3>Children</h3>
      <ul class="hierarchy-children">
        {#each $controller.children.items as child (child.id)}
          <li>
            <a class="hierarchy-link" href={ticketHref(workspaceId, child)}>
              <strong>{child.resource_key}</strong> {child.title}
              <span>{child.state}{child.state === "closed"
                  ? ` · ${closureLabel(child.closure_reason)}`
                  : ""}</span>
            </a>
          </li>
        {/each}
      </ul>
    {:else if $controller.children && !$controller.children.has_more && !$controller.loadingChildren && !$controller.childrenError}
      <p class="workspace-empty-copy">No children.</p>
    {/if}
    {#if $controller.children?.has_more}
      {#if !$controller.childrenError && $controller.children.items.length < MAX_VISIBLE_CHILDREN}
        <button
          class="workspace-secondary-button"
          type="button"
          disabled={$controller.loadingChildren}
          onclick={() => readChildren(true)}
        >Show more children</button>
      {:else if $controller.children.items.length >= MAX_VISIBLE_CHILDREN}
        <a href={childrenSearch}>View all children</a>
      {/if}
    {/if}
    {#if $controller.loadingChildren}
      <p role="status">Loading children…</p>
    {/if}
    {#if $controller.childrenError}
      <p class="workspace-callout is-error" role="alert">
        Could not load {childrenRetryMore ? "more children" : "children"}. {$controller.childrenError}
      </p>
      <button
        class="workspace-secondary-button"
        type="button"
        disabled={$controller.loadingChildren}
        onclick={() => readChildren(childrenRetryMore)}
      >{childrenRetryMore ? "Retry loading more children" : "Retry loading children"}</button>
    {/if}
  </section>
{/if}

<style>
  .ticket-hierarchy {
    min-width: 0;
    overflow-wrap: anywhere;
  }
  .ticket-section-heading {
    display: flex;
    flex-wrap: wrap;
    align-items: center;
    justify-content: space-between;
    gap: var(--space-2);
  }
  .ticket-section-heading h2 {
    margin: 0;
  }
  h3 {
    font-size: var(--font-size-compact);
    line-height: var(--line-height-compact);
    margin-block: var(--space-3) var(--space-1);
  }
  .hierarchy-parent {
    display: grid;
    grid-template-columns: auto minmax(0, 1fr);
    align-items: baseline;
    gap: var(--space-2);
  }
  .hierarchy-parent h3,
  .parent-editor h3 {
    margin: 0;
  }
  .parent-editor {
    margin-block: var(--space-3);
  }
  .hierarchy-link {
    display: block;
    padding-block: var(--space-1);
  }
  .hierarchy-link strong,
  .parent-candidate strong {
    margin-inline-end: var(--space-2);
  }
  .hierarchy-link span,
  .parent-candidate small {
    display: block;
    color: var(--text-muted);
    font-size: var(--font-size-compact);
    line-height: var(--line-height-compact);
  }
  .hierarchy-children {
    list-style: none;
    padding: 0;
    margin-block: var(--space-2);
  }
  .hierarchy-actions {
    display: flex;
    flex-wrap: wrap;
    align-items: center;
    gap: var(--space-3);
  }
  fieldset {
    min-width: 0;
    border: 0;
    padding: 0;
    margin-block: var(--space-3);
  }
  .parent-candidate {
    display: flex;
    align-items: start;
    gap: var(--space-2);
    margin-block: var(--space-2);
  }
  .parent-candidate input {
    width: auto;
    flex: none;
  }
</style>
