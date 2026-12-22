<script lang="ts">
  import { Check, Copy } from "@lucide/svelte";
  import Button from "./Button.svelte";
  let {text, label = "Copy link", class: style}: {text:string; label?:string; class?:string} = $props();
  let state = $state<"idle"|"copied"|"failed">("idle");
  async function copy() {
    try { await navigator.clipboard.writeText(text); state = "copied"; }
    catch { state = "failed"; }
    setTimeout(() => state = "idle",2300);
  }
</script>

<Button class={style} icon={state === "copied" ? Check : Copy} onclick={copy}>
  {state === "copied" ? "Copied" : state === "failed" ? "Select and copy manually" : label}
</Button>
