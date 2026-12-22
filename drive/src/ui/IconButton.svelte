<script lang="ts">
  import type { HTMLButtonAttributes } from "svelte/elements";

  let { label, children, class: style, ...rest }: HTMLButtonAttributes & {label:string} = $props();
</script>

<button class={["icon-button", style]} type="button" title={label} aria-label={label} {...rest}>
  {@render children?.()}
</button>
