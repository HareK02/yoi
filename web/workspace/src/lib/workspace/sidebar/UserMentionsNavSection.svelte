<script lang="ts">
  import type { TicketMentionEntry } from '#lib/generated/ticket-api.ts';
  import { fetchTicketMentions, mentionPostHref } from './user-mentions';

  let { workspaceId }: { workspaceId: string } = $props();
  let items = $state<TicketMentionEntry[]>([]);
  let nextCursor = $state<string | null>(null);
  let loading = $state(false);
  let error = $state<string | null>(null);
  let request = 0;

  async function load(id: string, cursor: string | null = null) {
    const current = ++request;
    loading = true;
    error = null;
    if (cursor === null) {
      items = [];
      nextCursor = null;
    }
    try {
      const page = await fetchTicketMentions(id, cursor);
      if (current !== request) return;
      items = cursor === null ? page.items : [...items, ...page.items];
      nextCursor = page.next_cursor ?? null;
    } catch {
      if (current !== request) return;
      error = 'Mentions could not be loaded.';
    } finally {
      if (current === request) loading = false;
    }
  }

  $effect(() => {
    const id = workspaceId;
    if (id) void load(id);
    return () => { ++request; };
  });
</script>

<svelte:window onfocus={() => workspaceId && load(workspaceId)} />

<section class="sidebar-nav-section mentions" aria-label="Your mentions">
  <div class="mentions-heading">
    <h2 title="Retained mentions, not unread messages or assigned work">Your mentions <span>({items.length}{nextCursor ? '+' : ''})</span></h2>
    <button type="button" onclick={() => load(workspaceId)} disabled={loading} aria-label="Refresh mentions">Refresh</button>
  </div>
  {#if error}
    <p role="status">{error}</p>
  {:else if loading && items.length === 0}
    <p role="status">Loading mentions…</p>
  {:else if items.length === 0}
    <p>No mentions.</p>
  {/if}
  <ul>
    {#each items as item (`${item.ticket_ref}:${item.event_ref}`)}
      <li><a class="sidebar-link" href={mentionPostHref(workspaceId, item.ticket_ref, item.event_ref)}>
        <span>{item.ticket_ref}</span>
        {#if item.at}<time datetime={item.at}>{item.at}</time>{/if}
      </a></li>
    {/each}
  </ul>
  {#if nextCursor}
    <button type="button" onclick={() => load(workspaceId, nextCursor)} disabled={loading}>Show more mentions</button>
  {/if}
</section>

<style>
  .mentions { min-width: 0; }
  .mentions-heading { display: flex; align-items: center; justify-content: space-between; gap: var(--space-2); }
  h2 { margin: 0; font: inherit; font-weight: 600; }
  p, time { color: var(--text-muted); font-size: var(--font-size-compact); }
  p { margin: var(--space-2) 0; }
  ul { list-style: none; margin: 0; padding: 0; max-height: 40vh; overflow-y: auto; }
  a { display: flex; flex-direction: column; align-items: flex-start; overflow-wrap: anywhere; }
  time { max-width: 100%; overflow-wrap: anywhere; }
</style>
