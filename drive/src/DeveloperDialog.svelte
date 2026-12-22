<script lang="ts">
  import { Boxes, Grid2X2, HardDrive, ListOrdered } from "@lucide/svelte";
  import type { SheetProps } from "./content";
  import type { Space } from "./types";
  import Modal from "./ui/Modal.svelte";
  import Button from "./ui/Button.svelte";
  import EventLog from "./developer/EventLog.svelte";
  import MosaicEditor from "./developer/MosaicEditor.svelte";
  import BlobStore from "./developer/BlobStore.svelte";

  let { bridge, close, space, changed }: SheetProps & { space: Space } = $props();
  const tabs = [
    { name:"Event log", icon:ListOrdered },
    { name:"Mosaic", icon:Grid2X2 },
    { name:"Blobs", icon:Boxes },
  ] as const;
  let tab = $state<typeof tabs[number]["name"]>("Event log");
  let busy = $state(false);
  let draft = $state.raw<Record<number, string>>({});
  const dirty = $derived(Object.keys(draft).length > 0);
  let discard = $state(false);

  function dismiss() {
    if (busy) return;
    if (dirty) discard = true;
    else close();
  }
</script>

<Modal title="Developer tools" class="developer" onClose={dismiss} {busy}>
  {#if discard}
    <p>You have unsaved changes to the mosaic. Discard them and close developer tools?</p>
    <div class="modal-actions">
      <Button onclick={() => { tab = "Mosaic"; discard = false; }}>Keep editing</Button>
      <Button class="danger" onclick={close}>Discard changes</Button>
    </div>
  {:else}
    <div class="scope inline">
      <HardDrive size={16}/><bdi title={space.root?.name}>{space.root?.name}</bdi>
      {#if space.role === "reader"}<span>View only</span>{/if}
    </div>
    <div class="tabs" role="group" aria-label="Developer tools">
      {#each tabs as t}
        <button class="inline" aria-pressed={tab === t.name} disabled={busy} onclick={() => tab = t.name}>
          <t.icon size={17}/>{t.name}
          {#if t.name === "Mosaic" && dirty}<i aria-label="Unsaved changes"></i>{/if}
        </button>
      {/each}
    </div>
    {#if tab === "Event log"}
      <EventLog {bridge} {space}/>
    {:else if tab === "Mosaic"}
      <MosaicEditor {bridge} {space} {changed} bind:busy bind:draft/>
    {:else}
      <BlobStore {bridge} {space} {changed} bind:busy/>
    {/if}
  {/if}
</Modal>

<style>
  :global(.modal.developer) { width:min(678px,calc(100vw - 28px)) }
  .scope { color:var(--muted); font-size:13px; gap:7px; margin-top:-8px }
  .scope bdi { min-width:0; overflow:hidden; white-space:nowrap; text-overflow:ellipsis }
  .scope span { background:var(--hover); padding:2px 8px; border-radius:10px; white-space:nowrap; font-size:12px }
  .tabs { display:grid; grid-template-columns:repeat(3,1fr); gap:3px; padding:4px; background:var(--hover); border-radius:12px }
  .tabs button { justify-content:center; padding:9px 2px; font-size:13px; font-weight:560; color:var(--muted) }
  .tabs button:hover { color:var(--ink) }
  .tabs button[aria-pressed=true] { background:white; color:var(--blue); box-shadow:0 1px 5px #18284e1c }
  .tabs i { display:inline-block; height:6px; width:6px; background:var(--blue); border-radius:50% }
  @media(max-width:480px) {
    .tabs button { font-size:12px; gap:5px }
    .tabs button :global(svg) { width:14px }
  }
  @media(max-width:370px) { .tabs button :global(svg) { display:none } }
</style>
