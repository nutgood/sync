<script lang="ts">
  import { ChevronLeft, ChevronRight, Folder, HardDrive } from "@lucide/svelte";
  import Modal from "./ui/Modal.svelte";
  import Button from "./ui/Button.svelte";
  import IconButton from "./ui/IconButton.svelte";
  import Spinner from "./ui/Spinner.svelte";
  import { DialogTask } from "./dialogTask.svelte";
  import { message } from "./bridge";
  import { untrack } from "svelte";
  import { reference, safeName, target, writable } from "./model";
  import { ROOT, type Entry, type Item, type Space } from "./types";
  import type { SheetProps } from "./content";

  let { bridge, files, home, spaces, copy=false, close, changed, success }: SheetProps & {
    files:Item[]; home:string; spaces:Map<string,Space>; copy?:boolean;
  } = $props();
  const source = $derived(target(files[0]));
  const roots = $derived([...spaces.values()].filter(s=>s.owned && !s.parent && writable(s) &&
    s.root?.kind==="folder" && s.confidentiality));
  let destinationID = $state(untrack(()=>copy ? (roots.some(s=>s.id===source.space) ? source.space : home) : files[0].space));
  const space = $derived(spaces.get(destinationID));
  const rootName = $derived(destinationID===home ? "My drive" : space?.root?.name || "Shared folder");
  let copyName = $state(untrack(()=>"Copy of " + files[0].name));
  const downgrade = $derived(copy && space?.confidentiality==="plaintext" &&
    spaces.get(source.space)?.confidentiality!=="plaintext");
  const task = new DialogTask();
  let path = $state.raw<Entry[]>([]);
  const destination = $derived(path.at(-1) ?? {id:ROOT, name:rootName});
  let folders = $state.raw<Entry[]>();

  $effect(() => {
    let active = true;
    const selected = files;
    folders = undefined;
    task.error = "";
    void bridge.call("list", {space:destinationID, parent:destination.id}).then(data => {
      if (active) folders = data.filter(e => e.kind === "folder" && !selected.some(f => f.id === e.id));
    }).catch(e => { if (active) task.error = message(e); });
    return () => { active = false; };
  });

  async function move() {
    const parent = destination.id;
    try {
      if (copy) {
        const revision = files[0].version ?? files[0].documentRevision;
        if (!revision || !space?.confidentiality || !roots.some(s=>s.id===destinationID)) {
          throw new Error("The source or destination has changed. Reopen this file.");
        }
        await bridge.call("copyEntry", {...source, revision, destination:destinationID, parent,
          name:safeName(copyName), confidentiality:space.confidentiality});
        success("Copied to " + destination.name);
        close();
        return;
      }
      // A second device can move any selection while the picker is open.
      // Compare the destination with the current parent inside the SDK.
      for (const f of files) {
        await bridge.call("relocate", {...reference(f), parent});
      }
      close();
      success(files.length > 1 ? "Items moved" : "Moved to " + destination.name);
    } finally { changed(); }
  }
</script>

<Modal title={copy ? "Make a copy" : files.length > 1 ? "Move " + files.length + " items" : "Move " + files[0].name} busy={task.busy} onClose={close}>
  {#if copy}
    <label>Copy name<input data-focus type="text" required disabled={task.busy} bind:value={copyName}/></label>
    <label>Destination space
      <select disabled={task.busy} value={destinationID} onchange={event=>{path=[]; destinationID=event.currentTarget.value;}}>
        {#each roots as s (s.id)}
          <option value={s.id}>{s.id===home?"My drive":s.root?.name} · {s.confidentiality==="plaintext"?"Server-readable":"End-to-end encrypted"}</option>
        {/each}
      </select>
    </label>
    {#if downgrade}
      <div class="notice" role="status">The host can read this copy, including its name and contents. The original stays encrypted.</div>
    {:else}
      <p>The original stays in place. Sharing permissions and version history stay with it.</p>
    {/if}
  {:else}
    <p>Choose a folder in this space. Shared folders belong to separate spaces.</p>
  {/if}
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
    <Button class="primary" disabled={task.busy || !folders ||
      (copy && (!copyName.trim() || !roots.some(s=>s.id===destinationID)))}
      onclick={() => task.run(move)}>
      {#if task.busy}<Spinner/>{/if}
      {copy ? downgrade ? "Create server-readable copy" : "Copy here" : "Move here"}
    </Button>
  </div>
</Modal>
