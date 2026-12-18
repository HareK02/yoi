<script lang="ts">
  import DeferredPage from '#lib/workspace/navigation/DeferredPage.svelte';
  import PageContent from './PageContent.svelte';
  import type { PageProps } from './$types';

  let { data, params }: PageProps = $props();
</script>

<DeferredPage {data} title="Workspace Identity">
  {#snippet children(resolved)}
    <!-- The rendered snapshot can lag behind the latest owner check while repositories load. -->
    <PageContent
      data={resolved}
      identityAccess={resolved.workspace?.workspace_id === params.workspaceId
        ? data.deferredWorkspaceIdentityAccess
        : undefined}
    />
  {/snippet}
</DeferredPage>
