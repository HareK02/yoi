<script lang="ts">
  import DeferredPage from '#lib/workspace/navigation/DeferredPage.svelte';
  import PageContent from './PageContent.svelte';
  import type { PageProps } from './$types';

  let { data }: PageProps = $props();
</script>

<DeferredPage {data} title="Repositories">
  {#snippet children(resolved)}
    {#key resolved.authentication}
      {#key resolved.generation}
        <PageContent data={resolved} />
      {/key}
    {/key}
  {/snippet}
</DeferredPage>
