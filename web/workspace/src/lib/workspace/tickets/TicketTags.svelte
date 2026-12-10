<script lang="ts">
  import { onMount, onDestroy, tick } from "svelte";
  import type { TicketDetail, WorkspaceTag, WorkspaceTagMutation, TicketTagSetRequest } from "#lib/generated/ticket-api.ts";
  import { workspaceApiJson, workspaceApiJsonWithBody, workspaceApiPath } from "#lib/workspace/api/http.ts";
  import { parseWorkspaceTag, TICKET_BROWSER_API_MAX_RESPONSE_BYTES } from "#lib/workspace/api/ticket-browser.ts";
  import { observeOperation, operationError, parseTags, type ObservedOperation } from "#lib/workspace/api/ticket-operations.ts";
  let { workspaceId, ticket, refresh }: { workspaceId: string; ticket: TicketDetail; refresh: () => Promise<void> } = $props();
  let catalog = $state<WorkspaceTag[]>([]);
  let catalogCursor = $state<string | null>(null);
  let selected = $state<string[]>([]);
  let expectedTagIds = $state<string[]>([]);
  let draftTags = $state<WorkspaceTag[]>([]);
  let editing = $state(false);
  let managing = $state(false);
  let query = $state("");
  let editTrigger = $state<HTMLButtonElement>();
  let searchInput = $state<HTMLInputElement>();
  let manageTrigger = $state<HTMLButtonElement>();
  let createInput = $state<HTMLInputElement>();
  let loading = $state(true);
  let catalogReady = $state(false);
  let busy = $state(false);
  let error = $state<string | null>(null);
  let pending = $state<ObservedOperation | null>(null);
  let saved = $state(false);
  let newName = $state("");
  let renameName = $state("");
  let tagId = $state("");
  let observed = $state<WorkspaceTag | null>(null);
  const dictionaryCurrent = $derived(catalog.find((tag) => tag.id === observed?.id));
  const dictionaryStale = $derived(observed !== null && (dictionaryCurrent !== undefined || catalogCursor === null) && (dictionaryCurrent?.deleted || dictionaryCurrent?.last_operation_key !== observed.last_operation_key));
  function selectDictionaryTag(id: string) {
    const tag = catalog.find((tag) => tag.id === id && !tag.deleted);
    tagId = tag?.id ?? ""; observed = tag ? { ...tag } : null;
    renameName = tag?.name ?? "";
  }
  const activeTags = $derived(catalog.filter((tag) => !tag.deleted));
  const matchingTags = $derived(activeTags.filter((tag) => tag.name.toLocaleLowerCase().includes(query.trim().toLocaleLowerCase())));
  const selectedTags = $derived(selected.map((id) => catalog.find((tag) => tag.id === id) ?? draftTags.find((tag) => tag.id === id)).filter((tag): tag is WorkspaceTag => tag !== undefined));
  const changed = $derived(selected.length !== expectedTagIds.length || selected.some((id) => !expectedTagIds.includes(id)));
  function unavailableTag(id: string) {
    const tag = catalog.find((candidate) => candidate.id === id);
    return tag?.deleted ?? (draftTags.some((candidate) => candidate.id === id && candidate.deleted) || (catalogReady && catalogCursor === null && tag === undefined));
  }
  const unavailableSelection = $derived(selected.some(unavailableTag));
  const staleDraft = $derived(editing && (ticket.tags.length !== expectedTagIds.length || ticket.tags.some((tag) => !expectedTagIds.includes(tag.id))));
  let alive = true;
  onDestroy(() => { alive = false; });
  const catalogPath = $derived(workspaceApiPath(workspaceId, "/ticket-tags"));
  async function load(more = false) {
    if (loading && catalogReady) return false;
    loading = true;
    try {
      const path = more && catalogCursor ? `${catalogPath}?${new URLSearchParams({ after: catalogCursor, limit: "200" })}` : catalogPath;
      const tags = await workspaceApiJson(path, parseTags, TICKET_BROWSER_API_MAX_RESPONSE_BYTES);
      if (!alive) return false;
      const selectedLabels = new Map([...draftTags, ...catalog, ...tags].map((tag) => [tag.id, tag]));
      draftTags = selected.map((id) => selectedLabels.get(id)).filter((tag): tag is WorkspaceTag => tag !== undefined);
      catalog = more ? [...new Map([...catalog, ...tags].map((tag) => [tag.id, tag])).values()] : tags;
      catalogCursor = tags.length === 200 ? tags[tags.length - 1].id : null;
      catalogReady = true;
      if (!pending) error = null;
      return true;
    } catch (cause) { if (alive) error = `${saved ? "Tag operation saved; catalog unavailable. " : ""}${operationError(cause)}`; return false; }
    finally { loading = false; }
  }
  onMount(() => { void load(); });
  async function startEditing() {
    if (busy || pending || !catalogReady) return;
    expectedTagIds = ticket.tags.map((tag) => tag.id);
    selected = [...expectedTagIds]; draftTags = [...ticket.tags]; query = "";
    editing = true; saved = false;
    await tick(); searchInput?.focus();
  }
  function setTagSelected(id: string, checked: boolean) {
    if (busy || loading || pending || !editing) return;
    // 検索で候補の描画が変わっても、非表示の選択済みtagを下書きから落とさない。
    selected = checked ? selected.includes(id) ? selected : [...selected, id] : selected.filter((selectedId) => selectedId !== id);
  }
  async function removeTag(id: string) {
    if (busy || pending) return;
    selected = selected.filter((selectedId) => selectedId !== id);
    await tick(); searchInput?.focus();
  }
  async function cancelEditing() {
    if (busy || pending) return;
    editing = false; selected = []; expectedTagIds = []; draftTags = []; query = "";
    await tick(); editTrigger?.focus();
  }
  async function toggleManagement() {
    if (busy || pending) return;
    managing = !managing;
    if (!managing) { newName = ""; renameName = ""; tagId = ""; observed = null; }
    await tick();
    if (managing) createInput?.focus(); else manageTrigger?.focus();
  }
  async function run(operation: ObservedOperation, tagResult: boolean) {
    if (busy) return;
    busy = true; pending = operation; saved = false; error = null;
    try {
      const result = await workspaceApiJsonWithBody<WorkspaceTag | WorkspaceTag[]>(operation.path, { method: operation.method, body: operation.body }, tagResult ? parseWorkspaceTag : parseTags, TICKET_BROWSER_API_MAX_RESPONSE_BYTES);
      if (!alive) return;
      if (tagResult && !Array.isArray(result)) catalog = [...catalog.filter((tag) => tag.id !== result.id), result];
      pending = null; saved = true;
      if (!tagResult) editing = false;
      else { newName = ""; selectDictionaryTag(""); }
      await refresh(); await load();
    } catch (cause) { if (alive) error = saved ? `Tag operation saved; latest projection unavailable. ${operationError(cause)}` : operationError(cause); }
    finally {
      busy = false;
      if (alive && saved && !tagResult && !editing) { await tick(); editTrigger?.focus(); }
    }
  }
  let retryTagResult = $state(false);
  function mutateTag(action: WorkspaceTagMutation["action"]) {
    if (busy || pending || !catalogReady) return;
    retryTagResult = true;
    void run(observeOperation(catalogPath, "POST", { action, operation_key: crypto.randomUUID() } satisfies WorkspaceTagMutation), true);
  }
  function setTags() {
    if (busy || loading || pending || !editing || staleDraft || unavailableSelection || !changed) return;
    retryTagResult = false;
    const request: TicketTagSetRequest = { expected_tag_ids: [...expectedTagIds], tag_ids: [...selected], operation_key: crypto.randomUUID() };
    void run(observeOperation(workspaceApiPath(workspaceId, `/tickets/${encodeURIComponent(ticket.id)}/tags`), "PUT", request), false);
  }
  async function reconcile() {
    if (busy) return;
    busy = true;
    try {
      await refresh();
      if (!alive || !await load()) return;
      // Reconciliation never replaces the user's draft or silently rebases its CAS.
      pending = null; error = null; saved = false;
    } catch (cause) { if (alive) error = operationError(cause); }
    finally { busy = false; }
  }
</script>
<section class="ticket-detail-section ticket-tags">
  <div class="ticket-section-heading">
    <h2>Classification tags</h2>
    {#if !editing}<button bind:this={editTrigger} type="button" class="workspace-secondary-button" aria-expanded={editing} aria-controls="ticket-tag-editor" disabled={busy || loading || pending !== null || !catalogReady} onclick={() => void startEditing()}>Edit tags</button>{/if}
  </div>
  {#if !editing}<div class="ticket-tag-chips" aria-label="Current tags">{#each ticket.tags as tag (tag.id)}<span class="ticket-tag-chip">{tag.name}</span>{:else}<span>No tags</span>{/each}</div>{/if}
  {#if loading}<p role="status">Loading tag catalog…</p>{/if}
  {#if error}<p class="workspace-callout is-error" role="alert">{error}</p>{/if}
  {#if !loading && !catalogReady}<button type="button" class="workspace-secondary-button" disabled={busy} onclick={() => void load()}>Retry tag catalog</button>{/if}
  {#if saved}<p role="status">Tag operation saved.</p>{/if}
  {#if pending}
    <p>Pending operation retained; new operations are disabled.</p>
    <button class="workspace-secondary-button" disabled={busy} onclick={() => pending && void run(pending, retryTagResult)}>Retry exact tag operation</button>
    <button class="workspace-secondary-button" disabled={busy} onclick={() => void reconcile()}>Refresh and reconcile tags</button>
  {/if}
  {#if editing}
    <form id="ticket-tag-editor" class="ticket-control-form" aria-label="Edit classification tags" onsubmit={(event) => { event.preventDefault(); setTags(); }}>
      <div class="ticket-tag-chips" aria-label="Selected tags">
        {#each selectedTags as tag (tag.id)}
          <button type="button" class="workspace-secondary-button tag-remove" aria-label={`Remove ${tag.name} from selection`} disabled={busy || pending !== null} onclick={() => void removeTag(tag.id)}>{tag.name}{#if unavailableTag(tag.id)} (unavailable){/if} <span aria-hidden="true">×</span></button>
        {:else}<span>No tags selected</span>{/each}
      </div>
      <p class="workspace-empty-copy">Selection is unsaved until you save classification.</p>
      <label>Search tags<input bind:this={searchInput} type="search" bind:value={query} placeholder="Find a tag…" disabled={busy || pending !== null} onkeydown={(event) => { if (event.isComposing) return; if (event.key === "Enter") event.preventDefault(); if (event.key === "Escape" && !query) { event.preventDefault(); void cancelEditing(); } }} /></label>
      <fieldset class="tag-candidates" disabled={busy || loading || pending !== null}>
        <legend>Matching tags</legend>
        {#each matchingTags as tag (tag.id)}<label><input type="checkbox" checked={selected.includes(tag.id)} value={tag.id} onchange={(event) => setTagSelected(tag.id, event.currentTarget.checked)} />{tag.name}</label>{/each}
        {#if !matchingTags.length}<p>{query.trim() ? catalogCursor ? "No matches in loaded tags." : "No matching tags." : "No tags in the Workspace dictionary."}</p>{/if}
      </fieldset>
      {#if catalogCursor}<p class="workspace-empty-copy">More tags are available. Load them to include them in your search.</p><button type="button" class="workspace-secondary-button" disabled={busy || loading || pending !== null} onclick={() => void load(true)}>Load more tags</button>{/if}
      {#if unavailableSelection}<p class="workspace-callout" role="status">A selected tag is no longer available in the Workspace dictionary. Remove it from your selection before saving.</p>{/if}
      {#if staleDraft}<p class="workspace-callout" role="status">Ticket tags changed while editing. Your selection is retained. Cancel and reopen to edit the latest tags.</p>{/if}
      <div class="tag-actions">
        <button class="workspace-primary-button" disabled={busy || loading || pending !== null || staleDraft || unavailableSelection || !changed}>{busy ? "Saving…" : "Save classification"}</button>
        <button type="button" class="workspace-secondary-button" disabled={busy || pending !== null} onclick={() => void cancelEditing()}>Cancel</button>
      </div>
    </form>
  {/if}
  <div class="tag-management-entry"><button bind:this={manageTrigger} type="button" class="workspace-secondary-button" aria-expanded={managing} aria-controls="workspace-tag-dictionary" disabled={busy || loading || pending !== null || !catalogReady} onclick={() => void toggleManagement()}>{managing ? "Close tag dictionary" : "Manage Workspace tags"}</button></div>
  {#if managing}
    <section id="workspace-tag-dictionary" aria-label="Workspace tag dictionary">
      <h3>Workspace tag dictionary</h3>
      <p>Creating, renaming or deleting tags affects the whole Workspace. To remove a tag only from this Ticket, use Edit tags.</p>
      <form class="ticket-control-form" onsubmit={(event) => { event.preventDefault(); mutateTag({ kind: "create", name: newName.trim() }); }}>
        <label>New tag name<input bind:this={createInput} bind:value={newName} required disabled={busy || pending !== null} /></label>
        <button class="workspace-secondary-button" disabled={busy || pending !== null || !newName.trim()}>Create tag</button>
      </form>
      <label>Existing tag<select bind:value={tagId} disabled={busy || pending !== null} onchange={(event) => selectDictionaryTag(event.currentTarget.value)}><option value="">Select tag</option>{#each activeTags as tag (tag.id)}<option value={tag.id}>{tag.name}</option>{/each}</select></label>
      {#if catalogCursor && !editing}<button type="button" class="workspace-secondary-button" disabled={busy || loading || pending !== null} onclick={() => void load(true)}>Load more tags</button>{/if}
      {#if observed}
        {#if dictionaryStale}<p class="workspace-callout" role="status">This dictionary tag changed. Review its latest name before renaming or deleting it.</p><button type="button" class="workspace-secondary-button" disabled={busy || pending !== null} onclick={() => selectDictionaryTag(tagId)}>Use latest tag</button>{/if}
        <form class="ticket-control-form" onsubmit={(event) => { event.preventDefault(); if (observed && !dictionaryStale) mutateTag({ kind: "rename", tag_id: observed.id, expected_last_operation_key: observed.last_operation_key, name: renameName.trim() }); }}>
          <label>Rename tag<input bind:value={renameName} required disabled={busy || pending !== null} /></label>
          <button class="workspace-secondary-button" disabled={busy || pending !== null || dictionaryStale || !renameName.trim() || renameName.trim() === observed.name}>Rename tag</button>
        </form>
        <button type="button" class="workspace-danger-button" disabled={busy || pending !== null || dictionaryStale} onclick={() => { if (observed && !dictionaryStale && confirm(`Delete ${observed.name} from the Workspace dictionary and all Tickets? Historical audit is retained.`)) mutateTag({ kind: "delete", tag_id: observed.id, expected_last_operation_key: observed.last_operation_key }); }}>Delete tag</button>
      {/if}
    </section>
  {/if}
</section>
<style>
  .ticket-tag-chips { display: flex; flex-wrap: wrap; gap: var(--space-2); margin-block: var(--space-3); }
  .ticket-tag-chip, .tag-remove { overflow-wrap: anywhere; max-width: 100%; }
  .tag-remove { white-space: normal; text-align: start; }
  .tag-actions { display: flex; flex-wrap: wrap; gap: var(--space-2); }
  .tag-management-entry { margin-block: var(--space-3); }
  fieldset { min-width: 0; border: 0; padding: 0; margin: var(--space-3) 0; }
  .tag-candidates { max-height: 16rem; overflow-y: auto; }
  fieldset label { display: flex; align-items: center; gap: var(--space-2); overflow-wrap: anywhere; }
  fieldset input { width: auto; flex-shrink: 0; }
  input[type="search"], select { width: 100%; min-width: 0; }
  p { overflow-wrap: anywhere; }
</style>
