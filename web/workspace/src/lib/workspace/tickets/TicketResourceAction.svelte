<script lang="ts">
  import Tooltip from "#lib/workspace/ui/Tooltip.svelte";

  let { icon, label, primary = false, disabled = false, type = "button", onclick }: {
    icon: "edit" | "remove" | "add" | "save" | "cancel";
    label: string;
    primary?: boolean;
    disabled?: boolean;
    type?: "button" | "submit";
    onclick?: () => void;
  } = $props();
  const id = $props.id();
  const paths = {
    edit: "m15 4 5 5M4 20l5-1L21 7l-5-5L4 14Z",
    remove: "M4 6h16M9 6V3h6v3M6 6l1 15h10l1-15M10 10v7M14 10v7",
    add: "M12 5v14M5 12h14",
    save: "m5 12 4 4L19 6",
    cancel: "M6 6l12 12M6 18 18 6",
  };
</script>

<Tooltip id={`${id}-help`} text={label}>
  {#snippet children(descriptionId)}
    <button class:workspace-primary-button={primary} class:workspace-secondary-button={!primary}
      class="ticket-resource-icon" {type} {disabled} {onclick} aria-label={label} aria-describedby={descriptionId}>
      <svg aria-hidden="true" viewBox="0 0 24 24"><path d={paths[icon]} /></svg>
    </button>
  {/snippet}
</Tooltip>

<style>
  svg { width: 20px; height: 20px; fill: none; stroke: currentColor; stroke-width: 1.8; stroke-linecap: round; stroke-linejoin: round; }
</style>
