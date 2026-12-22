<script lang="ts">
  import { onMount, type Snippet } from "svelte";
  import { X } from "@lucide/svelte";
  import IconButton from "./IconButton.svelte";

  let { title, onClose, children, class: style = "", busy = false }: {
    title: string; onClose: () => void; children: Snippet; class?: string; busy?: boolean;
  } = $props();
  let dialog: HTMLDialogElement;
  onMount(() => {
    const old = document.activeElement as HTMLElement | null;
    const d = dialog;
    d.showModal();
    const input = d.querySelector<HTMLInputElement>("[data-focus]");
    if (input) { input.focus(); input.select(); }
    const outside = (e: MouseEvent) => { if (e.target === d && !busy) onClose(); };
    d.addEventListener("click",outside);
    return () => { d.removeEventListener("click",outside); d.close(); old?.focus(); };
  });
</script>

<dialog bind:this={dialog} class={["modal",style]} aria-label={title}
  oncancel={e => { e.preventDefault(); if (!busy) onClose(); }}>
  <div class="modal-inner">
    <div class="modal-head">
      <h2>{title}</h2>
      <IconButton label="Close" onclick={onClose} disabled={busy}><X size={19}/></IconButton>
    </div>
    {@render children()}
  </div>
</dialog>
