<script lang="ts">
  import { tick, untrack } from "svelte";
  import { conversationIdentityKey, type ConversationCandidate } from "../api/ticket-conversation.ts";
  import { editMentions, mentionIdentityLabel, mentionQuery, mentionRecipients, type DraftEdit, type DraftMention } from "./mention-draft.ts";

  let { value = $bindable(""), recipients = $bindable<ConversationCandidate[]>([]), input = $bindable<HTMLTextAreaElement>(), disabled = false, enabled = true,
    candidates, loading, loaded, error, hasMore, load } = $props<{
    value?: string; recipients?: ConversationCandidate[]; input?: HTMLTextAreaElement; disabled?: boolean; enabled?: boolean;
    candidates: ConversationCandidate[]; loading: boolean; loaded: boolean; error: string | null; hasMore: boolean; load: (more?: boolean) => void;
  }>();
  const listId = $props.id();
  let mentions = $state<DraftMention[]>([]);
  let caret = $state(0);
  let composing = $state(false);
  let active = $state(0);
  let dismissed = $state(false);
  let focused = $state(false);
  let previous = untrack(() => value);
  let pendingEdit: DraftEdit | undefined;
  const query = $derived(enabled && focused && !composing && !dismissed ? mentionQuery(value, caret, mentions) : null);
  const matches = $derived(query ? candidates.filter((candidate: ConversationCandidate) => `${candidate.display_name} ${mentionIdentityLabel(candidate)}`.toLocaleLowerCase().includes(query.query)) : []);

  $effect(() => {
    const body = value;
    untrack(() => {
      if (body !== previous) { mentions = editMentions(previous, body, mentions); previous = body; }
    });
  });
  $effect(() => { recipients = mentionRecipients(mentions); });
  $effect(() => { if (query && !loaded && !loading && !error) load(); });

  function beforeInput(event: InputEvent): void {
    const field = event.currentTarget as HTMLTextAreaElement;
    const start = field.selectionStart;
    const end = field.selectionEnd;
    pendingEdit = { start, end };
    if (start === end && event.inputType.startsWith("delete")) {
      // 実際の削除幅はinput後に確定する（単語削除・surrogate pairも含む）。
      pendingEdit = undefined;
    }
    if (event.inputType.startsWith("history")) pendingEdit = undefined;
  }
  function onInput(event: Event): void {
    const field = event.currentTarget as HTMLTextAreaElement;
    const next = field.value;
    let edit = pendingEdit;
    if (!edit && next.length < previous.length) {
      const start = field.selectionStart;
      edit = { start, end: start + previous.length - next.length };
    }
    mentions = editMentions(previous, next, mentions, edit);
    value = next;
    previous = next;
    caret = field.selectionStart;
    dismissed = false;
    active = 0;
    pendingEdit = undefined;
  }
  function moveCaret(): void {
    if (!input) return;
    caret = input.selectionStart;
    active = 0;
    dismissed = false;
  }
  async function choose(candidate: ConversationCandidate): Promise<void> {
    if (!query || disabled) return;
    const { start, end } = query;
    const text = `@${candidate.display_name}`;
    const inserted = `${text} `;
    const next = value.slice(0, start) + inserted + value.slice(end);
    mentions = [...editMentions(value, next, mentions, { start, end }), { start, end: start + text.length, text, candidate }].sort((a, b) => a.start - b.start);
    value = next;
    previous = next;
    caret = start + inserted.length;
    dismissed = true;
    await tick();
    input?.focus();
    input?.setSelectionRange(caret, caret);
    dismissed = true;
  }
  function keydown(event: KeyboardEvent): void {
    if (event.isComposing || composing || event.keyCode === 229 || !query) return;
    if (event.key === "Escape") { event.preventDefault(); event.stopPropagation(); dismissed = true; return; }
    if (matches.length && (event.key === "ArrowDown" || event.key === "ArrowUp")) {
      event.preventDefault();
      active = (active + (event.key === "ArrowDown" ? 1 : matches.length - 1)) % matches.length;
      const optionId = `${listId}-${active}`;
      void tick().then(() => input?.ownerDocument.getElementById(optionId)?.scrollIntoView?.({ block: "nearest" }));
    } else if (event.key === "Enter" && matches.length) {
      event.preventDefault();
      void choose(matches[Math.min(active, matches.length - 1)]);
    }
  }
  async function remove(candidate: ConversationCandidate): Promise<void> {
    const key = conversationIdentityKey(candidate);
    for (const mention of [...mentions].reverse()) {
      if (conversationIdentityKey(mention.candidate) !== key) continue;
      const next = value.slice(0, mention.start) + value.slice(mention.end);
      mentions = editMentions(value, next, mentions, { start: mention.start, end: mention.end });
      value = next;
    }
    previous = value;
    await tick();
    input?.focus();
  }
</script>

<div class="mention-composer">
  <label>Comment<textarea bind:this={input} value={value} rows="5" required {disabled}
    placeholder={enabled ? "Write a comment. Use @ to mention Users or Subjects." : "Write a record."}
    aria-autocomplete={enabled ? "list" : "none"} aria-haspopup={enabled ? "listbox" : undefined}
    aria-controls={query ? listId : undefined} aria-activedescendant={query && matches.length ? `${listId}-${Math.min(active, matches.length - 1)}` : undefined}
    onbeforeinput={beforeInput} oninput={onInput} onkeydown={keydown} onkeyup={(event) => { if (["ArrowLeft", "ArrowRight", "Home", "End"].includes(event.key)) moveCaret(); }} onclick={moveCaret}
    onfocus={() => { focused = true; moveCaret(); }} onblur={() => { focused = false; }}
    oncompositionstart={() => { composing = true; }} oncompositionend={() => { composing = false; moveCaret(); }}
  ></textarea></label>
  {#if query}
    <div class="mention-popup">
      {#if loading}<p role="status">Loading people…</p>{/if}
      {#if error}<p role="alert">{error}</p><button type="button" class="workspace-secondary-button" onmousedown={(event) => event.preventDefault()} onclick={() => load(loaded)}>Retry loading people</button>{/if}
      <ul id={listId} role="listbox" aria-label="Mention people">
        {#each matches as candidate, index (conversationIdentityKey(candidate))}
          <li role="presentation"><button id={`${listId}-${index}`} type="button" role="option" aria-selected={index === Math.min(active, matches.length - 1)} tabindex="-1"
            onmousedown={(event) => event.preventDefault()} onclick={() => void choose(candidate)}>
            <strong>{candidate.display_name}</strong><span>{mentionIdentityLabel(candidate)}</span>
          </button></li>
        {/each}
      </ul>
      {#if loaded && !loading && !matches.length}<p role="status">No matching people.</p>{/if}
      {#if hasMore}<button class="workspace-secondary-button" type="button" disabled={loading} onmousedown={(event) => event.preventDefault()} onclick={() => load(true)}>Load more people</button>{/if}
    </div>
  {/if}
  {#if recipients.length}
    <ul class="mention-recipients" aria-label="Mentions">
      {#each recipients as candidate (conversationIdentityKey(candidate))}
        <li><span>@{candidate.display_name} <small>{mentionIdentityLabel(candidate)}</small></span><button class="workspace-secondary-button" type="button" {disabled} aria-label={`Remove mention ${candidate.display_name} ${mentionIdentityLabel(candidate)}`} onclick={() => void remove(candidate)}>×</button></li>
      {/each}
    </ul>
  {/if}
</div>

<style>
  .mention-composer { position: relative; min-width: 0; }
  .mention-popup { background: var(--bg-raised); box-shadow: var(--shadow-overlay); padding: var(--space-2); margin-top: var(--space-1); }
  .mention-popup ul { list-style: none; margin: 0; padding: 0; max-height: 15rem; overflow-y: auto; }
  .mention-popup button[role="option"] { display: flex; flex-direction: column; align-items: flex-start; width: 100%; text-align: left; padding: var(--space-2); background: transparent; border: 0; color: var(--text); overflow-wrap: anywhere; cursor: pointer; }
  .mention-popup button[aria-selected="true"], .mention-popup button:hover { background: var(--interactive-selected); }
  .mention-popup span, .mention-recipients small { color: var(--text-muted); font-size: var(--font-size-compact); }
  .mention-recipients { list-style: none; display: flex; flex-wrap: wrap; gap: var(--space-2); padding: 0; margin: var(--space-2) 0 0; }
  .mention-recipients li { display: flex; align-items: center; gap: var(--space-1); min-width: 0; overflow-wrap: anywhere; }
  .mention-recipients small { display: block; }
</style>
