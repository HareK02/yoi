<script lang="ts">
  import { tick, untrack } from 'svelte';
  import type { ChatMessage } from '#lib/generated/chat-api.ts';
  import { followTranscriptTail, isNearTranscriptBottom, observeTranscriptSize } from '#lib/workspace/transcript/scroll.ts';
  import JumpToLatest from '#lib/workspace/transcript/JumpToLatest.svelte';
  import ConversationBubble from './ConversationBubble.svelte';
  import { conversationHistoryView, type ConversationOutgoing } from './conversation-view.ts';

  let { messages, accountId, subjectName, outgoing = [], onretry, retryDisabled = false, hasOlder = false, loadingOlder = false, onloadolder }: {
    messages: ChatMessage[];
    accountId: string;
    subjectName: string;
    outgoing?: ConversationOutgoing[];
    onretry?: (operationId: string) => void;
    retryDisabled?: boolean;
    hasOlder?: boolean;
    loadingOlder?: boolean;
    onloadolder?: () => Promise<void>;
  } = $props();
  let scroller = $state<HTMLElement | null>(null);
  let content = $state<HTMLElement | null>(null);
  let following = $state(true);
  const rows = $derived(conversationHistoryView(messages, accountId, subjectName, outgoing));
  function follow() {
    const element = scroller;
    void followTranscriptTail(element, () => following && scroller === element);
  }
  function jump() { following = true; follow(); }
  let firstSequence: number | undefined;
  $effect.pre(() => {
    const first = messages[0]?.sequence;
    const prepended = first !== undefined && firstSequence !== undefined && first < firstSequence;
    firstSequence = first;
    if (!prepended) return;
    untrack(() => {
      const element = scroller;
      if (!element) return;
      const viewportTop = element.getBoundingClientRect().top;
      const anchor = [...element.querySelectorAll<HTMLElement>('[data-message-id]')]
        .find(row => row.getBoundingClientRect().bottom > viewportTop);
      if (!anchor) return;
      const top = anchor.getBoundingClientRect().top;
      following = false;
      void tick().then(() => {
        if (scroller === element && anchor.isConnected) element.scrollTop += anchor.getBoundingClientRect().top - top;
      });
    });
  });
  $effect(() => { rows; untrack(follow); });
  $effect(() => {
    const element = content;
    if (element) return observeTranscriptSize(element, follow, scroller);
  });
</script>

<div class="history-region">
  <!-- svelte-ignore a11y_no_noninteractive_tabindex (履歴の独立スクロール領域をキーボードで操作するため) -->
  <div class="chat-scroll" bind:this={scroller} onscroll={() => { if (scroller) following = isNearTranscriptBottom(scroller); }} role="region" tabindex="0" aria-label="Conversation history">
    {#if hasOlder}<button class="workspace-secondary-button" type="button" onclick={() => onloadolder?.()} disabled={loadingOlder}>{loadingOlder ? 'Loading older messages…' : 'Load older messages'}</button>{/if}
    <ol bind:this={content} aria-label="Conversation messages">
      {#each rows as message (`${message.local ? 'local' : 'saved'}:${message.id}`)}<ConversationBubble {message} {onretry} {retryDisabled} />{/each}
    </ol>
    {#if rows.length === 0}<p class="empty-history">No public messages yet.</p>{/if}
  </div>
  {#if !following && rows.length > 0}<JumpToLatest onclick={jump} />{/if}
</div>

<style>
  .history-region { display: grid; grid-template: minmax(0, 1fr) / minmax(0, 1fr); flex: 1 1 0; min-width: 0; min-height: 0; }
  .chat-scroll { grid-area: 1 / 1; min-height: 0; overflow-y: auto; overscroll-behavior: contain; padding: var(--space-2); scrollbar-gutter: stable; }
  .chat-scroll:focus-visible { outline: 2px solid var(--accent); outline-offset: -2px; }
  ol { list-style: none; margin: 0; padding: 0; display: grid; gap: var(--space-4); }
  .empty-history { color: var(--text-muted); margin: var(--space-4) 0; }
</style>
