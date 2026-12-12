<script lang="ts">
  import type { TicketTarget } from "#lib/generated/ticket-api.ts";
  import type { RepositorySummary } from "#lib/workspace/sidebar/types.ts";
  import { tick } from "svelte";
  import TicketResourceAction from "./TicketResourceAction.svelte";

  const { targets, repositories, catalogError, busy, save } = $props<{
    targets: TicketTarget[];
    repositories: RepositorySummary[];
    catalogError?: string | null;
    busy: boolean;
    save: (targets: TicketTarget[]) => Promise<void>;
  }>();
  let editing = $state<string | null>(null);
  let original = $state<TicketTarget | null>(null);
  let draft = $state({ repository_key: "", ref_selector: "", access: "read_only" as TicketTarget["access"] });
  let pending = $state(false);
  let error = $state<string | null>(null);
  let errorKey = $state<string | null>(null);
  let region: HTMLElement;
  let repositoryInput: HTMLSelectElement;
  const valid = $derived(repositories.some((repo: RepositorySummary) => repo.repository_key === draft.repository_key)
    && !targets.some((target: TicketTarget) => target.repository_key === draft.repository_key && target.repository_key !== original?.repository_key));

  function begin(target: TicketTarget | null): void {
    original = target ? { ...target } : null;
    editing = target?.repository_key ?? "";
    draft = { repository_key: target?.repository_key ?? "", ref_selector: target?.ref_selector ?? "", access: target?.access ?? "read_only" };
    error = null;
    void tick().then(() => repositoryInput?.focus());
  }
  function cancel(focusKey = original?.repository_key ?? null): void {
    editing = null; original = null; error = null;
    void tick().then(() => {
      const label = focusKey ? `Edit resource ${focusKey}` : "Add repository resource";
      [...region.querySelectorAll<HTMLButtonElement>("button")].find(button => button.getAttribute("aria-label") === label)?.focus();
    });
  }

  async function update(key: string, replacement: TicketTarget | null): Promise<void> {
    if (busy || pending) return;
    errorKey = key;
    error = null;
    const index = targets.findIndex((target: TicketTarget) => target.repository_key === key);
    if (key && (index < 0 || (original?.repository_key === key && JSON.stringify(targets[index]) !== JSON.stringify(original)))) {
      error = "This resource changed while you were editing. Your draft is preserved; cancel and open the current row before saving.";
      return;
    }
    // 配列置換APIへ、観測済みの他行をそのまま渡す。Server側のCAS保証は追加しない。
    const updated = [...targets];
    if (!key && replacement) updated.push(replacement);
    else if (replacement) updated[index] = replacement;
    else updated.splice(index, 1);
    pending = true;
    try {
      await save(updated);
      cancel(replacement?.repository_key ?? null);
    } catch (cause) {
      error = `Resource save was not confirmed. Your draft is preserved. ${cause instanceof Error ? cause.message : String(cause)}`;
    } finally { pending = false; }
  }
  function submit(event: SubmitEvent): void {
    event.preventDefault();
    if (editing === null || !valid) return;
    void update(editing, { ...draft, ref_selector: draft.ref_selector.trim() || null });
  }
</script>

{#snippet editor()}
  <form class="ticket-control-form ticket-resource-editor" aria-label={original ? `Edit resource ${original.repository_key}` : "Add repository resource"} onsubmit={submit}>
    <header class="ticket-resource-editor-header">
      <h3 class="ticket-resource-editor-title">{original ? `Edit resource: ${original.repository_key}` : "Add repository resource"}</h3>
      <div class="ticket-resource-editor-actions">
        {#if pending}<span role="status">Saving…</span>{/if}
        <TicketResourceAction icon={original ? "save" : "add"} label={pending ? "Saving…" : original ? "Save resource" : "Add resource"} type="submit" primary disabled={busy || pending || !valid} />
        <TicketResourceAction icon="cancel" label="Cancel" disabled={busy || pending} onclick={() => cancel()} />
      </div>
    </header>
    <label>Repository
      <select bind:this={repositoryInput} bind:value={draft.repository_key} disabled={busy || pending} required>
        <option value="">Choose repository</option>
        {#each repositories as repository}<option value={repository.repository_key}>{repository.repository_key}</option>{/each}
      </select>
    </label>
    <label>Ref selector<input bind:value={draft.ref_selector} placeholder={repositories.find((repo: RepositorySummary) => repo.repository_key === draft.repository_key)?.default_selector ?? "branch, tag, or commit"} disabled={busy || pending} /></label>
    <label>Access
      <select bind:value={draft.access} disabled={busy || pending}>
        <option value="read_write">Read and write</option><option value="read_only">Read only</option>
      </select>
    </label>
    {#if error && errorKey === editing}<p class="workspace-callout is-error" role="alert">{error}</p>{/if}
  </form>
{/snippet}

<section class="ticket-control-card ticket-resources" aria-label="Repository resources" bind:this={region}>
  <div class="ticket-section-heading"><h2>Repository resources</h2>
    {#if editing === null}<TicketResourceAction icon="add" label="Add repository resource" disabled={busy || pending} onclick={() => begin(null)} />{/if}
  </div>
  <ul class="ticket-resource-summary">
    {#if editing === ""}<li>{@render editor()}</li>{/if}
    {#each targets as target (target.repository_key)}
      <li>
        {#if editing === target.repository_key}
          {@render editor()}
        {:else}
          <div class="ticket-resource-value"><strong>{target.repository_key}</strong><span class="ticket-resource-access">{target.access === "read_write" ? "Read/write" : "Read only"}</span><code>{target.ref_selector ?? "Ref not specified"}</code></div>
          <div class="ticket-resource-row-actions">
            <TicketResourceAction icon="edit" label={`Edit resource ${target.repository_key}`} disabled={busy || pending || editing !== null} onclick={() => begin(target)} />
            <TicketResourceAction icon="remove" label={`Remove resource ${target.repository_key}`} disabled={busy || pending || editing !== null} onclick={() => void update(target.repository_key, null)} />
          </div>
        {/if}
        {#if error && errorKey === target.repository_key && editing !== target.repository_key}<p class="workspace-callout is-error" role="alert">{error}</p>{/if}
      </li>
    {:else}
      {#if editing !== ""}<li class="workspace-empty-copy">No repository targets.</li>{/if}
    {/each}
  </ul>
  {#if catalogError}<p class="workspace-callout is-error">Repository catalog unavailable: {catalogError}</p>{/if}
</section>
