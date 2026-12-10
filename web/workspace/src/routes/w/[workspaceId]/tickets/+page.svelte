<script lang="ts">
  import PageContent from "./PageContent.svelte";
  import DeferredPage from "#lib/workspace/navigation/DeferredPage.svelte";
  import { page } from "$app/state";
  import type { PageData } from "./$types";

  let { data }: { data: PageData } = $props();
</script>

<DeferredPage {data} title="Tickets" identity={page.url.pathname + page.url.search}>
  {#snippet children(resolved)}
    <PageContent data={resolved} />
  {/snippet}
</DeferredPage>
