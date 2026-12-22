<script lang="ts">
  import type { Snippet } from "svelte";
  import { Check, type LucideIcon } from "@lucide/svelte";

  let {icon: Icon, children, action, danger, disabled, selected}: {
    icon: LucideIcon; children: Snippet; action: () => void; danger?: boolean; disabled?: boolean; selected?: boolean;
  } = $props();
</script>

<button type="button" role={selected === undefined ? "menuitem" : "menuitemradio"} aria-checked={selected}
  tabindex="-1" {disabled} onclick={action} class={{red: danger}}>
  <Icon size={17}/><span class="grow">{@render children()}</span>{#if selected}<Check size={16}/>{/if}
</button>
