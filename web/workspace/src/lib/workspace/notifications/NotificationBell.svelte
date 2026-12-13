<script lang="ts">
  import { onMount } from 'svelte';
  import Bevel from '#lib/workspace/ui/Bevel.svelte';
  import { formatDate } from '#lib/workspace/api/http.ts';
  import { workspaceMultiplexer } from '#lib/workspace/multiplexer.ts';
  import { notificationGateway, notificationHref } from './api.ts';
  import { NotificationController, type NotificationState } from './model.ts';

  let { workspaceId }: { workspaceId: string } = $props();
  let view = $state<NotificationState>({ items: [], loading: true, connected: false, error: null, nextCursor: null, catchupPending: false, reading: null });
  let controller: NotificationController | undefined;
  let dialog: HTMLDialogElement;
  let trigger: HTMLButtonElement;
  let opened = $state(false);
  let connecting = $state(true);
  let connectionError = $state<string | null>(null);
  const hasUnread = $derived(view.items.some(item => item.read_at === null));

  onMount(() => {
    controller = new NotificationController(notificationGateway(workspaceId), next => { view = next; });
    const subscription = workspaceMultiplexer(workspaceId).subscribe({ topic: 'user_notifications' }, {
      onStatus(status, failure) {
        connecting = status === 'connecting';
        connectionError = failure?.kind === 'authorization' ? 'Notification access could not be confirmed.' : null;
        if (status !== 'open') controller?.disconnected();
      },
      onFrame(frame) {
        if (frame.frame === 'response' && frame.message.result === 'subscribed') controller?.subscribed();
        else if (frame.frame === 'response' && frame.message.result === 'subscription_rejected') {
          connecting = false;
          connectionError = 'Notifications are unavailable for this account.';
          controller?.disconnected();
        }
        else if (frame.frame === 'event') {
          if (frame.message.event === 'subscription_closed') controller?.disconnected();
          else controller?.invalidate();
        }
      },
    });
    return () => { controller?.dispose(); subscription.close(); dialog?.close(); };
  });

  function open() {
    dialog.showModal();
    opened = true;
    controller?.open();
  }
  function close() { dialog.close(); }
  function closed() { opened = false; trigger?.focus(); }
</script>

<button bind:this={trigger} type="button" class="notification-bell" aria-label={hasUnread ? 'Notifications (unread in loaded history)' : 'Notifications'} aria-haspopup="dialog" aria-expanded={opened} title="Notifications in this workspace" onclick={open}>
  <svg viewBox="0 0 24 24" aria-hidden="true"><path d="M18 8a6 6 0 0 0-12 0c0 7-3 7-3 9h18c0-2-3-2-3-9M10 21h4" /></svg>
  {#if hasUnread}<span class="unread-dot" aria-hidden="true"></span>{/if}
</button>
<dialog bind:this={dialog} class="notification-dialog" aria-labelledby="notification-heading" onclose={closed}>
  <Bevel as="div" fill>
    <section class="notification-panel">
      <header>
        <div><h2 id="notification-heading">Notifications</h2><p class="scope">This workspace</p></div>
        <button type="button" onclick={close} aria-label="Close notifications">Close</button>
      </header>
      {#if connectionError}
        <p role="alert">{connectionError}</p>
      {:else if !view.connected}
        <p role="status">{connecting ? 'Connecting notifications…' : 'Disconnected. Notifications will recover when the connection returns.'}</p>
      {:else if view.loading}
        <p role="status">Loading notifications…</p>
      {/if}
      {#if view.error}
        <p role="alert">{view.error}</p>
        <button type="button" disabled={!view.connected || view.loading} onclick={() => controller?.open()}>Retry notifications</button>
      {:else if view.connected && !view.loading && view.items.length === 0}
        <p>{view.nextCursor ? 'No visible notifications in this page.' : 'No notifications.'}</p>
      {/if}
      <ul aria-label="Notification history">
        {#each view.items as item (item.id)}
          <li>
            <div class="notification-item">
              <a href={notificationHref(workspaceId, item)} onclick={close}>Mention in {item.target.ticket_ref}</a>
              <time datetime={item.at}>{formatDate(item.at)}</time>
              <span class="read-view">{item.read_at ? 'Read' : 'Unread'}</span>
            </div>
            {#if !item.read_at}
              <button class="mark-read" type="button" aria-label={`Mark notification in ${item.target.ticket_ref} as read`} disabled={!view.connected || view.reading !== null} onclick={() => controller?.markRead(item.id)}>{view.reading === item.id ? 'Saving…' : 'Mark read'}</button>
            {/if}
          </li>
        {/each}
      </ul>
      {#if view.catchupPending && !view.error}
        <p role="status">Notification recovery is incomplete.</p>
        <button type="button" disabled={view.loading || !view.connected} onclick={() => controller?.invalidate()}>Continue recovery</button>
      {/if}
      {#if view.nextCursor}
        <button type="button" disabled={view.loading || !view.connected} onclick={() => controller?.older()}>Show older notifications</button>
      {/if}
    </section>
  </Bevel>
</dialog>

<style>
  .notification-bell { position: relative; display: inline-flex; align-items: center; justify-content: center; width: 2.35rem; height: 2.35rem; padding: 0; border: 0; border-radius: 999px; background: transparent; color: var(--text-muted); cursor: pointer; flex: 0 0 auto; }
  .notification-bell:hover { background: var(--interactive-hover); color: var(--text-strong); }
  .notification-bell:focus-visible { outline: 2px solid var(--accent); outline-offset: 2px; }
  svg { width: 1.2rem; height: 1.2rem; fill: none; stroke: currentColor; stroke-width: 1.7; stroke-linecap: round; stroke-linejoin: round; }
  .unread-dot { position: absolute; top: var(--space-1); right: var(--space-1); width: 6px; height: 6px; background: var(--text-strong); border-radius: 50%; }
  .notification-dialog { position: fixed; inset: 4rem auto auto max(1rem, calc((100vw - 70rem) / 2)); margin: 0; padding: 0; border: 0; width: min(28rem, calc(100vw - 2rem)); max-height: calc(100dvh - 5rem); color: var(--text); background: transparent; overflow: auto; box-shadow: var(--shadow-overlay); }
  .notification-dialog::backdrop { background: color-mix(in srgb, var(--bg) 65%, transparent); }
  .notification-panel { padding: var(--space-4); background: var(--bg-raised); }
  .notification-panel button { min-height: 2.5rem; padding: var(--space-2) var(--space-3); border: 1px solid var(--line-strong); border-radius: var(--radius-soft); background: transparent; color: var(--text); cursor: pointer; }
  .notification-panel button:hover:not(:disabled) { background: var(--interactive-hover); }
  .notification-panel button:focus-visible { outline: 2px solid var(--accent); outline-offset: 2px; }
  .notification-panel button:disabled { opacity: 0.58; cursor: wait; }
  header { display: flex; justify-content: space-between; align-items: flex-start; gap: var(--space-4); }
  h2 { margin: 0; color: var(--text-strong); font-size: var(--font-size-body); line-height: var(--line-height-body); }
  .scope, time, .read-view { color: var(--text-muted); font-size: var(--font-size-compact); line-height: var(--line-height-compact); }
  .scope { margin: var(--space-1) 0 var(--space-3); }
  ul { list-style: none; padding: 0; margin: 0; }
  li { display: flex; align-items: center; justify-content: space-between; gap: var(--space-3); padding: var(--space-3) 0; }
  .notification-item { min-width: 0; display: flex; flex-direction: column; gap: var(--space-1); overflow-wrap: anywhere; }
  a { color: var(--text-strong); }
  .mark-read { flex-shrink: 0; }
  @media (max-width: 450px) { li { align-items: flex-start; flex-direction: column; } }
</style>
