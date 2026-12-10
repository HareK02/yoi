<script lang="ts">
  import { onDestroy, tick, untrack } from "svelte";
  import type { TicketDetail, TicketEventDetail } from "#lib/generated/ticket-api.ts";
  import TicketPost from "./TicketPost.svelte";
  import TicketActivityReader from "./TicketActivityReader.svelte";
  import { relationLabel } from "./ticket-panel.ts";
  import { historyGaps, historyRefreshCursors, mergeHistory, readHistoryPage, refreshHistory, replacePost } from "./ticket-timeline.ts";

  const { ticket, refreshToken, path, postRef = null, busy, load, save, onrefresh, onreply } = $props<{
    ticket: TicketDetail;
    refreshToken?: object;
    path: string;
    postRef?: string | null;
    busy: boolean;
    load: (post: TicketEventDetail) => Promise<TicketEventDetail>;
    save: (post: TicketEventDetail, body: string) => Promise<void>;
    onrefresh?: (latest: TicketDetail) => void;
    onreply?: (post: TicketEventDetail) => void;
  }>();
  const initial = untrack(() => ticket);
  let events = $state(initial.events);
  let evidenceTicket = $state(initial);
  let initialPost = $state(initial.initial_post);
  let reading = $state(false);
  let error = $state<string | null>(null);
  let reference = $state("");
  let referenced = $state<TicketEventDetail[]>([]);
  let focusRef = $state<string | null>(null);
  let root: HTMLDivElement;
  let active = true;
  let currentRead: { path: string } | null = null;
  let seenTicket = initial;
  let seenRefreshToken = untrack(() => refreshToken);
  const gaps = $derived(historyGaps(events));
  const conversationKinds = new Set(["comment", "plan", "implementation_report"]);
  const link = (ref: string) => `?post=${encodeURIComponent(ref)}`;
  const anchor = (ref: string) => `ticket-post-${encodeURIComponent(ref)}`;
  onDestroy(() => { active = false; currentRead = null; });

  $effect(() => {
    const incoming = ticket;
    const delivery = refreshToken;
    untrack(() => {
      if (incoming === seenTicket && delivery === seenRefreshToken) return;
      const contentChanged = incoming !== seenTicket;
      seenTicket = incoming;
      seenRefreshToken = delivery;
      currentRead = null;
      reading = false;
      if (!contentChanged) return;
      evidenceTicket = incoming;
      initialPost = incoming.initial_post;
      events = mergeHistory(events, incoming.events);
    });
  });

  $effect(() => {
    const ref = postRef;
    if (ref) untrack(() => { reference = ref; void openPost(ref); });
  });

  async function reveal(ref: string): Promise<void> {
    await tick();
    if (!active) return;
    const element = root?.querySelector<HTMLElement>(`[id="${anchor(ref)}"]`);
    element?.closest("details")?.setAttribute("open", "");
    element?.scrollIntoView?.({ block: "center" });
    element?.focus({ preventScroll: true });
  }

  async function openPost(ref: string): Promise<void> {
    if (busy || !ref.trim()) return;
    const existing = [initialPost, ...events, ...referenced].find(post => post.event_ref === ref);
    if (existing) { focusRef = ref; await reveal(ref); return; }
    const request = { path };
    currentRead = request;
    reading = true;
    error = null;
    try {
      // 単独postのsequenceを履歴rangeへ混ぜない。隣接履歴未取得の投稿として示す。
      const post = await load({ ...initialPost, event_ref: ref });
      if (!active || request !== currentRead) return;
      if (post.event_ref !== ref) throw new Error("The requested post reference did not match.");
      referenced = [...referenced, post];
      focusRef = ref;
      await reveal(ref);
    } catch (cause) {
      if (active && request === currentRead) error = String(cause);
    } finally {
      if (active && request === currentRead) reading = false;
    }
  }

  async function older(before: number): Promise<void> {
    if (reading || busy) return;
    const request = { path };
    currentRead = request;
    reading = true;
    error = null;
    try {
      const page = await readHistoryPage(request.path, before);
      if (!active || request !== currentRead) return;
      if (page.id !== ticket.id) throw new Error("History belongs to a different Ticket.");
      events = mergeHistory(events, page.events);
    } catch (cause) {
      if (active && request === currentRead) error = String(cause);
    } finally {
      if (active && request === currentRead) reading = false;
    }
  }

  async function refresh(): Promise<void> {
    if (reading || busy) return;
    const request = { path };
    currentRead = request;
    reading = true;
    error = null;
    try {
      const pages = await refreshHistory(historyRefreshCursors(events), before => readHistoryPage(request.path, before));
      if (!active || request !== currentRead) return;
      if (pages.some(page => page.id !== ticket.id)) throw new Error("History belongs to a different Ticket.");
      const currentReferences: TicketEventDetail[] = [];
      const referenceErrors: string[] = [];
      for (const post of referenced) {
        try {
          const current = await load(post);
          if (current.event_ref !== post.event_ref) throw new Error("The requested post reference did not match.");
          currentReferences.push(current);
        } catch (cause) {
          currentReferences.push(post);
          referenceErrors.push(`${post.event_ref}: ${String(cause)}`);
        }
        if (!active || request !== currentRead) return;
      }
      events = pages.reduce((retained, page) => mergeHistory(retained, page.events), events);
      initialPost = pages.at(-1)!.initial_post;
      evidenceTicket = pages.at(-1)!;
      referenced = currentReferences;
      // 参照postの再読失敗は明示して旧観測を保持するが、認可済みの最新detailを止めない。
      if (referenceErrors.length) error = `Referenced post refresh failed; previously loaded references are retained. ${referenceErrors.join("; ")}`;
      // 同じ認可済みreadの最新detailで、会話と申告等のaffected viewを一緒に更新する。
      // T519は将来この更新入口へ接続する。ここで独自の購読やpollを開始しない。
      onrefresh?.(pages.at(-1)!);
    } catch (cause) {
      if (active && request === currentRead) error = `Thread refresh failed; previously loaded history is retained. ${String(cause)}`;
    } finally {
      if (active && request === currentRead) reading = false;
    }
  }

  async function saveAndReload(post: TicketEventDetail, body: string): Promise<void> {
    await save(post, body);
    if (!active) return;
    // PATCHは最新ページを返すため、範囲外の編集対象はstable refで再読取りする。
    const updated = await load(post);
    if (!active) return;
    if (updated.event_ref !== post.event_ref) throw new Error("The edited post reference did not match.");
    if (updated.is_initial) initialPost = updated;
    events = replacePost(events, updated);
    referenced = referenced.map(post => post.event_ref === updated.event_ref ? updated : post);
  }
</script>

<div class="ticket-timeline" bind:this={root}>
  <section class="ticket-description" aria-label="Description">
    <h2>Description</h2>
    <div id={anchor(initialPost.event_ref)} tabindex="-1" data-selected={focusRef === initialPost.event_ref}>
      <TicketPost post={initialPost} {busy} {load} save={saveAndReload} {onreply} openReply={openPost} href={link(initialPost.event_ref)} />
    </div>
  </section>
  <TicketActivityReader ticket={evidenceTicket} {refreshToken} posts={[...events, ...referenced]} {path} busy={busy || reading} openPost={openPost} />
  <section class="ticket-discussion" aria-label="Conversation and activity">
    <header class="ticket-thread-heading"><h2>Conversation and activity</h2>
      <button type="button" class="workspace-secondary-button" disabled={reading || busy} onclick={() => void refresh()}>{reading ? "Loading history…" : "Refresh history"}</button>
    </header>
    <form class="ticket-post-navigation ticket-control-form" aria-label="Open a referenced post" onsubmit={event => { event.preventDefault(); void openPost(reference.trim()); }}>
      <label>Post reference<input bind:value={reference} placeholder="Stable event_ref" /></label>
      <button type="submit" class="workspace-secondary-button" disabled={reading || busy || !reference.trim()}>Open post</button>
    </form>
    {#if error}<p role="alert" class="workspace-callout is-error">{error}</p>{/if}
    {#each referenced as focused (focused.event_ref)}
      <section class="ticket-referenced-post" aria-label="Referenced post">
        <h3>Referenced post</h3>
        <p class="workspace-empty-copy">Loaded separately. Surrounding history may not be loaded yet.</p>
        <div id={anchor(focused.event_ref)} tabindex="-1" data-selected={focusRef === focused.event_ref}>
          <TicketPost post={focused} {busy} {load} save={saveAndReload} {onreply} openReply={openPost} href={link(focused.event_ref)} />
        </div>
      </section>
    {/each}
    <div class="ticket-history" aria-busy={reading}>
      {#each events as post (post.event_ref)}
        {@const gap = gaps.find(gap => gap.before === post.sequence)}
        {#if gap}
          <div class="ticket-history-gap"><span>{gap.count} earlier {gap.count === 1 ? "event" : "events"} not loaded</span>
            <button type="button" class="workspace-secondary-button" disabled={reading || busy} onclick={() => void older(gap.before)}>Load earlier history</button>
          </div>
        {/if}
        {#if referenced.some(reference => reference.event_ref === post.event_ref)}
          <p class="ticket-history-reference"><a href={link(post.event_ref)} onclick={event => { event.preventDefault(); void reveal(post.event_ref); }}>Referenced post shown above</a></p>
        {:else if conversationKinds.has(post.kind)}
          <div class="ticket-conversation-post" id={anchor(post.event_ref)} tabindex="-1" data-selected={focusRef === post.event_ref}>
            <TicketPost {post} {busy} {load} save={saveAndReload} {onreply} openReply={openPost} href={link(post.event_ref)} />
          </div>
        {:else}
          <details class="ticket-activity">
            <summary>{post.heading ?? relationLabel(post.kind)} <time datetime={post.at ?? undefined}>{post.at ? new Date(post.at).toLocaleString() : "Unknown time"}</time></summary>
            <div id={anchor(post.event_ref)} tabindex="-1" data-selected={focusRef === post.event_ref}>
              <TicketPost {post} {busy} {load} save={saveAndReload} {onreply} openReply={openPost} href={link(post.event_ref)} />
            </div>
          </details>
        {/if}
      {:else}
        <p class="workspace-empty-copy">No conversation or activity yet.</p>
      {/each}
    </div>
  </section>
</div>
