<script lang="ts">
  import { onDestroy, untrack } from "svelte";
  import type { TicketDetail, TicketRelatedWorkerResponse } from "#lib/generated/ticket-api.ts";
  import { workspaceApiJsonWithBody, workspaceApiPath } from "#lib/workspace/api/http.ts";
  import { parseTicketRelatedWorkersResponse, TICKET_BROWSER_API_MAX_RESPONSE_BYTES } from "#lib/workspace/api/ticket-browser.ts";

  let { workspaceId, ticket }: { workspaceId: string; ticket: TicketDetail } = $props();
  let records = $state<TicketRelatedWorkerResponse[]>(untrack(() => ticket.related_workers.items));
  let cursor = $state<string | null>(untrack(() => ticket.related_workers.next_cursor ?? null));
  let loading = $state(false);
  let error = $state<string | null>(null);
  let generation = 0;
  onDestroy(() => { generation += 1; });
  $effect(() => {
    const page = ticket.related_workers;
    void workspaceId;
    untrack(() => {
      generation += 1;
      records = page.items;
      cursor = page.next_cursor ?? null;
      loading = false;
      error = null;
    });
  });

  async function more() {
    if (loading || cursor === null) return;
    const request = generation;
    const expectedWorkspace = ticket.related_workers.workspace_id;
    const expectedTicket = ticket.id;
    loading = true;
    error = null;
    try {
      const page = await workspaceApiJsonWithBody(
        workspaceApiPath(workspaceId, `/tickets/${encodeURIComponent(ticket.resource_key)}/related-workers/query`),
        { method: "POST", body: JSON.stringify({ cursor, limit: 20 }) },
        parseTicketRelatedWorkersResponse,
        TICKET_BROWSER_API_MAX_RESPONSE_BYTES,
      );
      if (request !== generation) return;
      if (page.workspace_id !== expectedWorkspace || page.ticket_id !== expectedTicket) {
        throw new Error("Related Worker page does not match this Ticket.");
      }
      const seen = new Set(records.map((record) => record.record_id));
      records = [...records, ...page.items.filter((record) => !seen.has(record.record_id))];
      cursor = page.next_cursor ?? null;
    } catch (cause) {
      if (request === generation) error = cause instanceof Error ? cause.message : String(cause);
    } finally {
      if (request === generation) loading = false;
    }
  }
</script>

<details class="ticket-detail-section ticket-related-workers">
  <summary>Related Workers</summary>
  <p class="workspace-empty-copy">Involvement records only. Manage each Worker on its own page; these records do not indicate current assignment, availability, or permissions.</p>
  <ul class="related-worker-list">
    {#each records as record (record.record_id)}
      <li>
        {#if record.worker_resource_key}
          <a href={`/w/${encodeURIComponent(workspaceId)}/workers/${encodeURIComponent(record.worker_resource_key)}`}>Manage {record.worker_resource_key}</a>
        {:else}
          <span>Retained Worker identity — management link unavailable</span>
        {/if}
        <span class="related-worker-origin">{record.provenance.kind === "added" ? "Added involvement" : "Legacy assignment record"} · <time datetime={record.at}>{record.at}</time></span>
      </li>
    {:else}
      <li class="workspace-empty-copy">No related Worker records.</li>
    {/each}
  </ul>
  {#if error}<p role="alert" class="workspace-callout is-error">Related Worker records unavailable: {error}</p>{/if}
  {#if cursor !== null}
    <button class="workspace-secondary-button" disabled={loading} onclick={() => void more()}>{loading ? "Loading records…" : error ? "Retry more records" : "More related Worker records"}</button>
  {/if}
</details>

<style>
  .related-worker-list { list-style: none; padding: 0; }
  .related-worker-list li { display: grid; gap: 0.25rem; padding-block: 0.75rem; overflow-wrap: anywhere; }
  .related-worker-origin { color: var(--text-muted); font-size: var(--font-size-body); }
</style>
