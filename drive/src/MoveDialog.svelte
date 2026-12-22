<script lang="ts">
  import { ChevronLeft, ChevronRight, Folder, HardDrive } from "@lucide/svelte";
  import Modal from "./ui/Modal.svelte";
  import Button from "./ui/Button.svelte";
  import IconButton from "./ui/IconButton.svelte";
  import Spinner from "./ui/Spinner.svelte";
  import { DialogTask } from "./dialogTask.svelte";
  import { message } from "./bridge";
  import { reference } from "./model";
  import { ROOT, type Entry, type Item } from "./types";
  import type { SheetProps } from "./content";

  let { bridge, files, rootName, close, changed, success }: SheetProps & { files: Item[]; rootName: string } = $props();
  const task = new DialogTask();
  let path = $state.raw<Entry[]>([]);
  const destination = $derived(path.at(-1) ?? {id:ROOT, name:rootName});
  let folders = $state.raw<Entry[]>();

  $effect(() => {
    let active = true;
    const selected = files;
    folders = undefined;
    task.error = "";
    void bridge.call("list", {space:selected[0].space, parent:destination.id}).then(data => {
      if (active) folders = data.filter(e => e.kind === "folder" && !selected.some(f => f.id === e.id));
    }).catch(e => { if (active) task.error = message(e); });
    return () => { active = false; };
  });

  async function move() {
    const parent = destination.id;
    try {
      for (const f of files) {
        if (f.parent !== parent) await bridge.call("relocate", {...reference(f), parent, name:f.name});
      }
      close();
      success(files.length > 1 ? "Items moved" : "Moved to " + destination.name);
    } finally { changed(); }
  }
</script>

<Modal title={files.length > 1 ? "Move " + files.length + " items" : "Move " + files[0].name} busy={task.busy} onClose={close}>
  <p>Choose a destination in this drive. Shared folders have separate encryption keys and can’t be used as destinations here.</p>
  <div class="folder-picker">
    <div class="inline">
      {#if path.length}
        <IconButton label="Up a folder" disabled={task.busy} onclick={() => path = path.slice(0,-1)}><ChevronLeft size={18}/></IconButton>
      {:else}
        <HardDrive size={19}/>
      {/if}
      <b class="single-line">{destination.name}</b>
    </div>
    {#if !folders && !task.error}<Spinner/>{/if}
    {#if folders?.length === 0}<p>No subfolders</p>{/if}
    {#each folders ?? [] as f (f.id)}
      <button class="inline" disabled={task.busy} onclick={() => path = [...path, f]}>
        <Folder size={17}/><span class="single-line grow">{f.name}</span><ChevronRight size={15}/>
      </button>
    {/each}
  </div>
  {#if task.error}<div role="alert" class="notice error">{task.error}</div>{/if}
  <div class="modal-actions">
    <Button disabled={task.busy} onclick={close}>Cancel</Button>
    <Button class="primary" disabled={task.busy || !folders || files.every(f => f.parent === destination.id)} onclick={() => task.run(move)}>Move here</Button>
  </div>
</Modal>
