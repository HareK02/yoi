<script lang="ts">
  import { untrack } from 'svelte';
  import type { WorkingDirectorySummary } from '#lib/generated/workdir-api.ts';
  import type { CapacityReadResult } from './capacity-view.ts';
  import WorkdirCapacity from './WorkdirCapacity.svelte';

  let { workspaceId, runtimeId, workdirs, readCapacity }: {
    workspaceId: string;
    runtimeId: string;
    workdirs: WorkingDirectorySummary[];
    readCapacity: (workspaceId: string, workdirId: string) => Promise<CapacityReadResult>;
  } = $props();
  let selected = $state('');
  let inventoryObservation = $state(0);
  let activeRoute = $state('');
  let selectedWorkdir = $derived(activeRoute === JSON.stringify([workspaceId, runtimeId])
    ? workdirs.find((workdir) => workdir.working_directory_id === selected)
    : undefined);

  $effect(() => {
    const route = JSON.stringify([workspaceId, runtimeId]);
    const ids = workdirs.map((workdir) => workdir.working_directory_id);
    untrack(() => {
      // 新しいinventoryは削除・再接続を含み得る。旧照会を継続して現在値にしない。
      inventoryObservation++;
      if (route !== activeRoute || !ids.includes(selected)) selected = '';
      activeRoute = route;
    });
  });
</script>

<section class="capacity-section" aria-labelledby="capacity-heading">
  <h2 id="capacity-heading">Filesystem capacity</h2>
  <p>Capacity of the filesystem containing a Workdir — not the Workdir’s own usage.</p>
  <label for="capacity-workdir">Workdir to observe</label>
  <select id="capacity-workdir" value={selected} onchange={(event) => { selected = event.currentTarget.value; }}>
    <option value="">Choose a Workdir</option>
    {#each workdirs as workdir (workdir.working_directory_id)}
      <option value={workdir.working_directory_id}>{workdir.display_name && workdir.display_name !== workdir.working_directory_id ? `${workdir.display_name} · ${workdir.working_directory_id}` : workdir.working_directory_id}</option>
    {/each}
  </select>
  {#if selectedWorkdir}
    <p class="capacity-target">Workdir: <code>{selectedWorkdir.working_directory_id}</code></p>
    <WorkdirCapacity
      targetKey={JSON.stringify([workspaceId, runtimeId, selected, inventoryObservation])}
      read={() => readCapacity(workspaceId, selected)}
    />
  {:else}
    <p class="unobserved" role="status">Capacity not yet observed. Choose a Workdir to read its filesystem capacity.</p>
  {/if}
  <p class="capacity-limit">Quotas and other limits may reduce usable space. This observation does not reserve capacity or guarantee a successful write. Workdirs may share a filesystem; these values are not a Workspace total.</p>
</section>

<style>
  .capacity-section { margin-block-start: var(--space-6); min-width: 0; overflow-wrap: anywhere; }
  h2 { font-size: var(--font-size-body); line-height: var(--line-height-body); margin-block: 0 var(--space-3); }
  p { margin-block: var(--space-3); }
  label { display: block; margin-bottom: var(--space-1); }
  select { display: block; max-width: 100%; width: min(100%, 32rem); min-height: 2rem; padding: var(--space-2); border: 1px solid var(--line-strong); border-radius: var(--radius-soft); background: var(--bg-raised); color: var(--text-strong); font: inherit; }
  select:focus-visible { outline: 2px solid var(--accent); outline-offset: 3px; }
  select:hover { border-color: var(--text-muted); }
  .capacity-limit, .unobserved { color: var(--text-muted); }
</style>
