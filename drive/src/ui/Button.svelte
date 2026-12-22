<script lang="ts">
  import type { HTMLButtonAttributes } from "svelte/elements";
  import type { LucideIcon } from "@lucide/svelte";

  let { icon: Icon, children, type = "button", class: style, ...rest }:
    HTMLButtonAttributes & {icon?: LucideIcon} = $props();
</script>

<button class={["button", style]} {type} {...rest}>
  {#if Icon}<Icon size={17}/>{/if}
  {@render children?.()}
</button>
