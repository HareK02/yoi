<script lang="ts">
  import DeferredPage from '#lib/workspace/navigation/DeferredPage.svelte';
  import PageContent from './PageContent.svelte';
  import type { PageProps } from './$types';

  let { data }: PageProps = $props();
</script>

<DeferredPage {data} title="Repository">
  {#snippet children(resolved)}
    {#key JSON.stringify([resolved.workspaceId, resolved.repositoryKey, resolved.repository?.registration_id,
      resolved.repository?.item.source_fingerprint, resolved.generation, resolved.authentication])}
      <PageContent data={resolved} />
    {/key}
  {/snippet}
</DeferredPage>
