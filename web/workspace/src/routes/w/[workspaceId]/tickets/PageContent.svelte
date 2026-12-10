<script lang="ts">
  // 検索条件とページ順序はBackendのqueryに任せ、取得済みの一部を並べ替えない。
  // 案件状態と担当の自己申告は、同じ行でも別の情報として表示する。
  import { goto, invalidateAll } from "$app/navigation";
  import { untrack } from "svelte";
  import type { ApiResult } from "#lib/workspace/api/http.ts";
  import {
    workspaceApiJsonWithBody,
    workspaceApiPath,
  } from "#lib/workspace/api/http.ts";
  import { loadWorkspaceRepositoryList } from "#lib/workspace/api/repositories.ts";
  import type { RepositoryListResponse } from "#lib/generated/repository-api.ts";
  import {
    TICKET_BROWSER_API_MAX_RESPONSE_BYTES,
    parseTicketRecordRef,
  } from "#lib/workspace/api/ticket-browser.ts";
  import type {
    NewTicket,
    TicketTarget,
    TicketTargetAccess,
  } from "#lib/generated/ticket-api.ts";
  import { ticketHref } from "#lib/workspace/resource-links.ts";
  import {
    currentOrchestratorAssignment, assignmentPrincipalLabel, handlingLabel, closureReasonLabel,
  } from "#lib/workspace/tickets/ticket-panel.ts";
  import type { PageData as RouteData } from "./$types";
  import type { ResolvedPageData } from "#lib/workspace/navigation/deferred.ts";

  import { ticketListHref, ticketSearchWithState, ticketPageWindow } from "#lib/workspace/tickets/ticket-search.ts";

  type PageData = ResolvedPageData<RouteData>;

  type EditableTicketTarget = {
    repository_key: string;
    ref_selector: string;
    access: TicketTargetAccess;
  };

  let { data }: { data: PageData } = $props();
  const response = $derived(data.tickets);
  const pagination = $derived(response.data?.pagination);
  function pageHref(page: number): string {
    return ticketListHref(data.workspaceId, data.queryString, data.search, page);
  }
  function stateHref(state: "open" | "closed"): string {
    return ticketListHref(data.workspaceId, data.queryString, ticketSearchWithState(data.search, state));
  }
  let searchText = $state(untrack(() => data.search));
  let searchBusy = $state(false);
  let navigationError = $state<string | null>(null);
  let routeGeneration = 0;
  $effect(() => {
    const currentData = data;
    ++routeGeneration;
    untrack(() => {
      searchText = currentData.search;
      searchBusy = false;
      navigationError = null;
      repositoryResponse = { data: null, error: null };
      repositoriesLoading = false;
      creatingTicket = false;
      createBusy = false;
      createError = null;
      createTitle = "";
      createBody = "";
      createTargets = [];
    });
    return () => { ++routeGeneration; };
  });
  let creatingTicket = $state(false);
  let createBusy = $state(false);
  let createError = $state<string | null>(null);
  let createTitle = $state("");
  let createBody = $state("");
  let createTargets = $state<EditableTicketTarget[]>([]);
  let repositoryResponse = $state<ApiResult<RepositoryListResponse>>({ data: null, error: null });
  let repositoriesLoading = $state(false);
  const repositories = $derived(repositoryResponse.data?.items ?? []);
  const createTargetsSavable = $derived.by(() => {
    if (repositoriesLoading || !repositoryResponse.data) return false;
    const keys = new Set<string>();
    for (const target of createTargets) {
      if (
        !repositories.some((repository) =>
          repository.repository_key === target.repository_key
        ) || keys.has(target.repository_key)
      ) return false;
      keys.add(target.repository_key);
    }
    return true;
  });
  function isCurrent(observedData: PageData, generation: number): boolean {
    return data === observedData && routeGeneration === generation;
  }

  async function loadRepositories(): Promise<void> {
    if (repositoriesLoading) return;
    const observedData = data;
    const generation = routeGeneration;
    repositoriesLoading = true;
    repositoryResponse = { data: null, error: null };
    const result = await loadWorkspaceRepositoryList(fetch, observedData.workspaceId);
    if (!isCurrent(observedData, generation)) return;
    repositoryResponse = result;
    repositoriesLoading = false;
  }

  function toggleCreate(): void {
    creatingTicket = !creatingTicket;
    if (creatingTicket && !repositoryResponse.data) void loadRepositories();
  }

  async function searchTickets(event?: SubmitEvent) {
    event?.preventDefault();
    await navigateTickets(ticketListHref(data.workspaceId, data.queryString, searchText.trim()));
  }

  async function navigateTickets(href: string): Promise<void> {
    if (searchBusy) return;
    const observedData = data;
    const generation = routeGeneration;
    searchBusy = true;
    navigationError = null;
    try {
      await goto(href, {
        reset: false, refreshAll: true,
      });
    } catch (error) {
      if (isCurrent(observedData, generation)) {
        navigationError = error instanceof Error ? error.message : String(error);
      }
    } finally {
      if (isCurrent(observedData, generation)) searchBusy = false;
    }
  }

  async function retryTickets(): Promise<void> {
    const observedData = data;
    const generation = routeGeneration;
    searchBusy = true;
    try { await invalidateAll(); }
    catch (error) {
      if (isCurrent(observedData, generation)) navigationError = String(error);
    } finally {
      if (isCurrent(observedData, generation)) searchBusy = false;
    }
  }

  function addCreateTarget(): void {
    createTargets.push({
      repository_key: "",
      ref_selector: "",
      access: createTargets.some((target) => target.access === "read_write")
        ? "read_only"
        : "read_write",
    });
  }

  function removeCreateTarget(index: number): void {
    createTargets.splice(index, 1);
  }

  function normalizedCreateTargets(): TicketTarget[] {
    return createTargets.map((target) => ({
      repository_key: target.repository_key.trim(),
      ref_selector: target.ref_selector.trim() || null,
      access: target.access,
    }));
  }

  async function createTicket(event: SubmitEvent): Promise<void> {
    event.preventDefault();
    if (createBusy || !createTitle.trim() || !createTargetsSavable) return;
    const observedData = data;
    const generation = routeGeneration;
    createBusy = true;
    createError = null;
    const request: NewTicket = {
      title: createTitle.trim(),
      kind: "task",
      priority: "P2",
      labels: [],
      body: createBody,
      risk_flags: [],
      workflow_state: "open",
      targets: normalizedCreateTargets(),
    };
    try {
      const created = await workspaceApiJsonWithBody(
        workspaceApiPath(observedData.workspaceId, "/tickets"),
        { method: "POST", body: JSON.stringify(request) },
        parseTicketRecordRef,
        TICKET_BROWSER_API_MAX_RESPONSE_BYTES,
      );
      if (!isCurrent(observedData, generation)) return;
      const reference = created.resource_key ?? created.id;
      await goto(
        `/w/${encodeURIComponent(data.workspaceId)}/tickets/${encodeURIComponent(reference)}`,
      );
    } catch (error) {
      if (isCurrent(observedData, generation)) {
        createError = error instanceof Error ? error.message : String(error);
      }
    } finally {
      if (isCurrent(observedData, generation)) createBusy = false;
    }
  }

  function prettyDate(value?: string | null): string {
    if (!value) return "—";
    const date = new Date(value);
    return Number.isNaN(date.getTime()) ? value : date.toLocaleDateString();
  }
</script>

<svelte:head>
  <title>Tickets · {data.workspaceId}</title>
</svelte:head>

<div class="workspace-page ticket-panel-page">
  <header class="workspace-page-header ticket-panel-header">
    <div>
      <h1>Tickets</h1>
    </div>
    <div class="ticket-panel-controls">
      <button
        class="workspace-primary-button"
        type="button"
        onclick={toggleCreate}
      >{creatingTicket ? "Cancel" : "Add Ticket"}</button>

    </div>
  </header>

  {#if creatingTicket}
    <form class="ticket-editor ticket-create-form" onsubmit={createTicket}>
      <h2>New Ticket</h2>
      {#if createError}<p class="workspace-callout is-error" role="alert">{createError}</p>{/if}
      {#if repositoriesLoading}
        <p role="status">Loading repositories…</p>
      {:else if repositoryResponse.error}
        <p class="workspace-callout is-error" role="alert">Repositories: {repositoryResponse.error}</p>
        <button class="workspace-secondary-button" type="button" onclick={loadRepositories}>Retry repositories</button>
      {/if}
      <label>Title<input bind:value={createTitle} required /></label>
      <label>Body<textarea bind:value={createBody} rows="8"></textarea></label>
      <div class="ticket-target-list">
        <strong>Repository resources (optional)</strong>
        {#each createTargets as target, index}
          {@const selectedRepository = repositories.find((repository) => repository.repository_key === target.repository_key)}
          <fieldset class="ticket-target-row">
            <legend>Target {index + 1}</legend>
            <label>Repository
              <select bind:value={target.repository_key} required>
                <option value="">Choose repository</option>
                {#each repositories as repository}
                  <option value={repository.repository_key}>{repository.repository_key}</option>
                {/each}
              </select>
            </label>
            <label>Ref selector<input bind:value={target.ref_selector} placeholder={selectedRepository?.default_selector ?? "branch, tag, or commit"} /></label>
            <label>Access
              <select bind:value={target.access}>
                <option value="read_write">Read and write</option>
                <option value="read_only">Read only</option>
              </select>
            </label>
            <button class="workspace-secondary-button" type="button" onclick={() => removeCreateTarget(index)}>Remove target</button>
          </fieldset>
        {/each}
        <button class="workspace-secondary-button" type="button" onclick={addCreateTarget}>Add target</button>
      </div>
      {#if !createTargetsSavable}
        <p class="workspace-empty-copy">Each optional resource row must select a different registered repository. Empty or read-only resources are allowed.</p>
      {/if}
      <button class="workspace-primary-button" type="submit" disabled={createBusy || !createTitle.trim() || !createTargetsSavable}>
        {createBusy ? "Creating…" : "Create Ticket"}
      </button>
    </form>
  {/if}


  <form class="ticket-query-form" onsubmit={searchTickets} aria-label="Search tickets">
    <input name="q" type="search" aria-label="Search tickets" bind:value={searchText}
      placeholder="Search tickets · state:open" spellcheck="false" />
    <button class="workspace-secondary-button" type="submit" disabled={searchBusy}>
      {searchBusy ? "Searching…" : "Search"}
    </button>
  </form>
  <div class="ticket-search-context">
    <details class="ticket-search-help">
      <summary>Search syntax</summary>
      <p>Combine text with <code>state:open</code> or <code>state:closed</code>. Omit state to search both.</p>
      <p><code>tag:"UI bug"</code> · <code>assignee:subject:SUBJECT_ID</code> · <code>reason:completed</code></p>
      <p>
        <code>parent:none</code> finds Tickets without a parent;
        <code>parent:T-804</code> finds direct children.
      </p>
      <p>Other principals: <code>assignee:user/account-id</code> or <code>assignee:worker/runtime-id/worker-id</code>.
        Custom close reason: <code>reason:"Superseded plan"</code>.</p>
    </details>
    <a href={'/w/' + encodeURIComponent(data.workspaceId) + '/orchestrator'}>Subject handling</a>
  </div>
  {#if navigationError}<p class="workspace-callout is-error" role="alert">{navigationError}</p>{/if}

  <section class="ticket-list" aria-label="Tickets" aria-busy={searchBusy}>
    {#if data.queryRequest}
      <nav class="ticket-state-counts" aria-label="Ticket state">
        {#each ["open", "closed"] as state}
          {@const value = state as "open" | "closed"}
          <a href={stateHref(value)} aria-current={data.queryRequest.states?.length === 1 && data.queryRequest.states[0] === state ? "page" : undefined}>
            {state === "open" ? "Open" : "Closed"}: {response.data ? response.data.state_totals[value].toLocaleString("en-US") : "—"}
          </a>
        {/each}
      </nav>
    {/if}
    <ul class="ticket-list-rows">
      {#each response.data?.items ?? [] as ticket (ticket.id)}
        {@const assignment = currentOrchestratorAssignment(ticket)}
        <li>
          <a class="ticket-list-row" data-state={ticket.state} href={ticketHref(data.workspaceId, ticket)}>
            <span class="ticket-list-state">{ticket.state === "open" ? "Open" : "Closed"}</span>
            <div class="ticket-list-content">
              <strong class="ticket-list-title">{ticket.title}</strong>
              <div class="ticket-list-meta">
                <span class="ticket-list-key">{ticket.resource_key}</span>
                <time datetime={ticket.updated_at ?? undefined}>{prettyDate(ticket.updated_at)}</time>
                {#each ticket.tags as tag (tag.id)}<span class="ticket-list-tag">{tag.name}</span>{/each}
                {#if ticket.current_closure}<span>Close reason: {closureReasonLabel(ticket.current_closure.reason)}</span>{/if}
                {#if assignment}<span title={assignmentPrincipalLabel(assignment.principal)}>Handling: {handlingLabel(assignment.tracking?.status)} ({assignment.tracking ? "self-reported" : "not reported"})</span>{/if}
              </div>
            </div>
          </a>
        </li>
      {/each}
    </ul>
    {#if response.error}
      <div class="ticket-list-error" role="alert">
        <span>{response.error}</span>
        <button class="workspace-secondary-button" type="button" disabled={searchBusy}
          onclick={retryTickets}>Retry</button>
      </div>
    {:else if !response.data?.items.length && !searchBusy}
      <p class="ticket-list-empty">No tickets match this query.</p>
    {/if}
    {#if pagination && !response.error}
      <nav class="ticket-pagination" aria-label="Ticket pages">
        {#if pagination.page_number > 1}
          <a href={pageHref(pagination.page_number - 1)} aria-label="Previous page">&lt;</a>
        {:else}
          <span aria-disabled="true" aria-label="Previous page">&lt;</span>
        {/if}
        {#each ticketPageWindow(pagination.page_number, pagination.total_pages) as page}
          {#if page === "ellipsis"}
            <span class="ticket-page-ellipsis" aria-hidden="true">…</span>
          {:else}
            <a href={pageHref(page)} aria-label={"Page " + page} aria-current={page === pagination.page_number ? "page" : undefined}>{page}</a>
          {/if}
        {/each}
        {#if pagination.page_number < pagination.total_pages}
          <a href={pageHref(pagination.page_number + 1)} aria-label="Next page">&gt;</a>
        {:else}
          <span aria-disabled="true" aria-label="Next page">&gt;</span>
        {/if}
        <form class="ticket-page-jump" aria-label="Go to ticket page" onsubmit={(event) => {
          event.preventDefault();
          const form = new FormData(event.currentTarget);
          void navigateTickets(pageHref(Number(form.get("page"))));
        }}>
          <label>Page <input name="page" type="number" min="1" max={pagination.total_pages} value={pagination.page_number} required aria-label="Page number" /></label>
          <span>of {pagination.total_pages.toLocaleString("en-US")}</span>
          <button class="workspace-secondary-button" type="submit">Go</button>
        </form>
      </nav>
    {/if}
  </section>
</div>

<style>
  .ticket-query-form { display: flex; align-items: stretch; gap: var(--space-2); margin-top: var(--space-4); }
  .ticket-query-form input { flex: 1; min-width: 0; padding: var(--space-2) var(--space-3); color: var(--text); background: var(--bg); border: 1px solid var(--line); border-radius: var(--radius-soft); font: inherit; }
  .ticket-query-form input:focus-visible { outline: 2px solid var(--accent); outline-offset: 2px; }
  .ticket-search-context { display: flex; align-items: start; justify-content: space-between; flex-wrap: wrap; gap: var(--space-2); margin-block: var(--space-2) var(--space-4); color: var(--text-muted); font-size: var(--font-size-compact); }
  .ticket-search-context a { color: inherit; }
  .ticket-search-help { min-width: 0; max-width: 100%; }
  .ticket-search-help summary { cursor: pointer; width: fit-content; }
  .ticket-search-help p { margin-block: var(--space-2); overflow-wrap: anywhere; }
  .ticket-search-help code { font-size: inherit; }
  .ticket-list { min-width: 0; }
  .ticket-state-counts, .ticket-pagination { display: flex; flex-wrap: wrap; align-items: center; gap: var(--space-1); margin-block: var(--space-3); font-size: var(--font-size-compact); }
  .ticket-state-counts a, .ticket-pagination > a, .ticket-pagination > span { min-width: 2rem; padding: var(--space-2); text-align: center; color: var(--text); border-radius: var(--radius-soft); text-decoration: none; }
  .ticket-state-counts a:hover, .ticket-pagination > a:hover { background: var(--interactive-hover); }
  .ticket-state-counts a:focus-visible, .ticket-pagination > a:focus-visible { outline: 2px solid var(--accent); outline-offset: 2px; }
  .ticket-state-counts a[aria-current], .ticket-pagination > a[aria-current] { background: var(--interactive-selected); color: var(--accent); font-weight: 700; text-decoration: underline; text-underline-offset: 4px; }
  .ticket-pagination > span[aria-disabled] { color: var(--text-faint); }
  .ticket-page-jump { display: flex; align-items: center; flex-wrap: wrap; gap: var(--space-2); }
  .ticket-page-jump label { display: flex; align-items: center; gap: var(--space-2); }
  .ticket-page-jump input { width: 5rem; padding: var(--space-2); border: 1px solid var(--line); border-radius: var(--radius-soft); color: var(--text); background: var(--bg); font: inherit; }
  .ticket-page-jump input:focus-visible { outline: 2px solid var(--accent); outline-offset: 2px; }
  .ticket-list-rows { list-style: none; margin: 0; padding: 0; border-top: 1px solid var(--line); }
  .ticket-list-row { display: grid; grid-template-columns: 4.5rem minmax(0, 1fr); align-items: start; gap: var(--space-2); padding-block: var(--space-3); border-bottom: 1px solid var(--line); color: var(--text); text-decoration: none; }
  .ticket-list-row:hover { background: var(--interactive-hover); }
  .ticket-list-row:focus-visible { outline: 2px solid var(--accent); outline-offset: -2px; }
  .ticket-list-state { padding-top: 2px; font-size: var(--font-size-compact); color: var(--text-muted); }
  .ticket-list-row[data-state="open"] .ticket-list-state { color: var(--success); }
  .ticket-list-content { min-width: 0; }
  .ticket-list-title { display: block; font-size: var(--font-size-body); line-height: var(--line-height-body); color: var(--text-strong); overflow-wrap: anywhere; }
  .ticket-list-meta { display: flex; flex-wrap: wrap; gap: var(--space-1) var(--space-3); margin-top: var(--space-1); font-size: var(--font-size-compact); color: var(--text-muted); overflow-wrap: anywhere; }
  .ticket-list-key { font-family: var(--font-mono); }
  .ticket-list-tag { color: var(--text); }
  .ticket-list-empty { padding-block: var(--space-4); margin: 0; color: var(--text-muted); }
  .ticket-list-error { display: flex; flex-wrap: wrap; align-items: center; gap: var(--space-3); padding-block: var(--space-4); color: var(--danger); overflow-wrap: anywhere; }
  @media (max-width: 480px) { .ticket-list-row { grid-template-columns: 3.5rem minmax(0, 1fr); } }
</style>
