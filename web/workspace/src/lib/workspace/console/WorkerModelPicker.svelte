<script lang="ts">
  import { tick } from "svelte";
  import Bevel from "../ui/Bevel.svelte";
  import {
    asPair, modelChoices, modelListStatuses, selectedModel,
    type ModelListProviderStatus, type ModelPair, type ModelSettingsSnapshot,
    type WorkerModelSettings,
  } from "./worker-config";

  let { composerForm, summary, settings, snapshot, connected, viewingChild }: {
    composerForm?: HTMLFormElement;
    viewingChild: boolean;
    summary: string;
    settings: WorkerModelSettings;
    snapshot: ModelSettingsSnapshot;
    connected: boolean;
  } = $props();

  const id = $props.id();
  let trigger: HTMLButtonElement;
  let panel: HTMLDivElement;
  let chooser = $state<HTMLButtonElement>();
  let open = $state(false);
  let listing = $state(false);
  const choices = $derived(modelChoices(snapshot.descriptor));
  const listStatuses = $derived(
    modelListStatuses(snapshot.descriptor).filter(s => s.state !== "disabled"),
  );
  const listsRefreshing = $derived(listStatuses.some(s => s.state === "loading"));
  const selected = $derived(selectedModel(snapshot));
  const choice = $derived(choices.find(item => item.ref === selected?.ref));
  const effective = $derived(snapshot.current && asPair(snapshot.current.effective));
  const writable = $derived(snapshot.descriptor?.writable && choices.length > 0);
  const locked = $derived(!connected || snapshot.busy || !snapshot.ready);
  const efforts = $derived(choice?.efforts ?? []);
  const reasoning = $derived(selected?.reasoning ?? null);
  const position = $derived(typeof reasoning === "string" ? efforts.indexOf(reasoning) + 1 : 0);
  // ドラッグ中に別の組を観測したら、その組に古い操作を適用しない。
  let gesture = $state.raw<ModelSettingsSnapshot["current"]>(null);
  let preview = $state<number | null>(null);
  const staleGesture = $derived(gesture !== null && gesture !== snapshot.current);
  const budget = $derived(typeof reasoning === "number" ? reasoning : null);
  const label = $derived(preview === null || staleGesture
    ? budget === null ? reasoningLabel(reasoning) : "Not selected"
    : reasoningLabel(efforts[preview - 1] ?? null));

  function reasoningLabel(value: ModelPair["reasoning"]) {
    if (typeof value === "number") return value === -1 ? "Dynamic token budget" : `Token budget: ${value}`;
    return value ?? "Provider default";
  }

  function listStatusText(status: ModelListProviderStatus) {
    switch (status.state) {
      case "loading": return "updating…";
      case "ok": return `${status.count ?? 0} fetched`;
      case "empty": return "empty";
      case "error": return `failed${status.message ? ` (${status.message})` : ""}`;
      case "idle": return "not fetched";
      default: return status.state;
    }
  }

  function resetPreview() {
    gesture = null;
    preview = null;
  }

  function place() {
    const rect = trigger.getBoundingClientRect();
    const top = composerForm?.getBoundingClientRect().top ?? rect.top;
    panel.style.left = `${Math.max(8, Math.min(rect.left, innerWidth - panel.offsetWidth - 8))}px`;
    panel.style.bottom = `${innerHeight - top + 4}px`;
    panel.style.maxHeight = `${Math.max(0, top - 12)}px`;
  }

  function toggle() {
    open = panel.matches(":popover-open");
    listing = false;
    resetPreview();
    if (!open) return;
    place();
    (chooser ?? panel).focus({ preventScroll: true });
    if (connected && !snapshot.busy) void settings.refresh();
  }

  async function showChoices(show: boolean) {
    listing = show;
    await tick();
    if (show) {
      (panel.querySelector<HTMLButtonElement>('[aria-pressed="true"]') ??
        panel.querySelector<HTMLButtonElement>(".choices button"))?.focus();
    } else chooser?.focus();
  }

  function navigate(event: KeyboardEvent) {
    // パネル内のキーをConsole全体の巻き戻し操作に渡さない。
    event.stopPropagation();
    if (!open || !listing) return;
    if (event.key === "Escape") {
      event.preventDefault();
      void showChoices(false);
      return;
    }
    const options = Array.from(panel.querySelectorAll<HTMLButtonElement>(".choices button"));
    const index = options.findIndex(option => option === event.target);
    if (index < 0) return;
    const next = {ArrowDown: index + 1, ArrowUp: index - 1, Home: 0, End: options.length - 1}[event.key];
    if (next === undefined) return;
    event.preventDefault();
    options[(next + options.length) % options.length].focus();
  }
</script>

<svelte:window onresize={() => open && place()} />
<button type="button" class="trigger" bind:this={trigger} popovertarget={id} onkeydown={(event) => event.stopPropagation()}
  aria-label="Model for this Worker: {summary}" aria-expanded={open} aria-haspopup="dialog">
  {summary}{snapshot.current?.pending && !viewingChild ? " · Pending" : ""}
</button>
<div bind:this={panel} {id} popover="auto" class="panel" role="dialog" tabindex="-1"
  aria-label="Worker model settings" ontoggle={toggle} onkeydown={navigate}>
  <Bevel as="div">
    <div class="settings">
      {#if viewingChild}<div class="detail">Parent Worker settings</div>{/if}
      {#if selected && effective}
        {#if writable}
          <button type="button" class="chooser" bind:this={chooser} aria-expanded={listing}
            aria-label="Choose model: {selected.ref}" aria-disabled={locked}
            onclick={() => !locked && showChoices(!listing)}>
            {selected.ref}<span aria-hidden="true">{listing ? "⌄" : "›"}</span>
          </button>
        {:else}
          <strong>{selected.ref}</strong>
        {/if}
        {#if listing && writable}
          <div class="choices">
            {#each choices as item}
              <button type="button" aria-pressed={item.ref === selected.ref} aria-disabled={locked}
                onclick={() => {
                  if (locked) return;
                  void showChoices(false);
                  void settings.select(item.ref);
                }}>
                {item.label}{item.label !== item.ref ? ` · ${item.ref}` : ""}{item.dynamic ? " · fetched" : ""}
                {#if item.ref === selected.ref}<span aria-hidden="true">✓</span>{/if}
              </button>
            {/each}
          </div>
        {:else}
          {#if budget !== null}
            <div>{reasoningLabel(budget)}</div>
          {/if}
          {#if efforts.length || budget === null}
            <div>{efforts.length ? "Effort · " : ""}{label}</div>
          {/if}
          {#if writable && efforts.length}
            <input type="range" min="0" max={efforts.length} step="1" value={staleGesture ? position : preview ?? position}
              aria-label="Reasoning effort" aria-valuetext={label} aria-disabled={locked}
              onpointerdown={() => gesture = snapshot.current}
              onkeydown={resetPreview}
              oninput={(event) => {
                if (locked || staleGesture) event.currentTarget.valueAsNumber = position;
                else preview = event.currentTarget.valueAsNumber;
              }}
              onpointercancel={resetPreview}
              onchange={(event) => {
                const next = event.currentTarget.valueAsNumber;
                if (!locked && !staleGesture && selected) void settings.select(selected.ref, efforts[next - 1] ?? null);
                resetPreview();
              }} />
          {/if}
        {/if}
        {#if snapshot.requested || snapshot.current?.pending}
          <div class="detail">Effective: {effective.ref} · {reasoningLabel(effective.reasoning)}</div>
        {/if}
        {#if listStatuses.length}
          <div class="detail">
            {#each listStatuses as status}
              <div>{status.provider}: {listStatusText(status)}</div>
            {/each}
          </div>
        {/if}
        {#if writable}
          <button type="button" aria-disabled={locked || listsRefreshing}
            onclick={() => !locked && !listsRefreshing && void settings.refreshModelLists()}>
            {listsRefreshing ? "Updating model list…" : "Update model list"}
          </button>
        {/if}
      {/if}
      <div class="detail" role="status">
        {#if !connected}Disconnected
        {:else if snapshot.busy}{snapshot.requested ? "Requesting…" : "Reading…"}
        {:else if !snapshot.ready}
          <button type="button" onclick={() => settings.refresh()}>Refresh model settings</button>
        {:else if snapshot.current?.failure != null}Application failed
        {:else if snapshot.current?.pending}Pending · {snapshot.descriptor?.apply_at === "run_boundary" ? "Next run or Continue" : "Awaiting application"}
        {:else if !writable}Read-only
        {:else if snapshot.descriptor?.apply_at === "run_boundary"}Changes apply on next run or Continue{/if}
      </div>
    </div>
  </Bevel>
</div>

<style>
  button, input { font: inherit; color: inherit; cursor: pointer; }
  button { border: 0; padding: var(--space-1); background: transparent; text-align: left; border-radius: var(--radius-soft); }
  button:hover { background: var(--interactive-hover); }
  button:active, button[aria-pressed="true"], .trigger[aria-expanded="true"] { background: var(--interactive-selected); }
  button:focus-visible, input:focus-visible { outline: 2px solid var(--accent); outline-offset: -2px; }
  [aria-disabled="true"] { color: var(--text-muted); cursor: default; }
  .trigger { min-width: 0; overflow: hidden; white-space: nowrap; text-overflow: ellipsis; color: var(--text); }
  .panel {
    position: fixed;
    inset: auto;
    margin: 0;
    padding: 0;
    border: 0;
    width: min(18rem, 100vw - var(--space-4));
    box-shadow: var(--shadow-overlay);
    color: var(--text);
    background: var(--bg-raised);
    white-space: normal;
    overflow-wrap: anywhere;
    font: var(--font-size-body)/var(--line-height-body) var(--font-sans);
  }
  .settings { display: grid; gap: var(--space-2); padding: var(--space-3); }
  .chooser, .choices button { display: flex; align-items: center; justify-content: space-between; gap: var(--space-2); width: 100%; }
  .chooser { font-weight: 600; }
  .choices { max-height: 36dvh; overflow-y: auto; }
  input { width: 100%; margin: 0; accent-color: var(--accent); }
  .detail { color: var(--text-muted); font-size: var(--font-size-compact); line-height: var(--line-height-compact); }
</style>
