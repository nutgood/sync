<script lang="ts">
  import { untrack } from "svelte";
  import Modal from "./ui/Modal.svelte";
  import Button from "./ui/Button.svelte";
  import { DialogTask } from "./dialogTask.svelte";
  import { reference, restoreItem, safeName } from "./model";
  import type { Folder, Item } from "./types";
  import type { SheetProps } from "./content";

  let { bridge, close, changed, success, folder, file, openDocument, openOffice }:
    SheetProps & { folder: Folder; file?: Item; openDocument?: (file:Item) => void; openOffice?:(name:string)=>Promise<void> } = $props();
  let name = $state(untrack(() => file?.name ?? ""));
  const task = new DialogTask();
  const title = $derived(openDocument ? "New collaborative document" : file?.deleted ? "Restore as" : file ? "Rename" : "New folder");

  function submit(event: SubmitEvent) {
    event.preventDefault();
    void task.run(async () => {
      if (openDocument) {
        const space = folder.space;
        const node = await bridge.call("createDocument", {space,parent:folder.node,name:safeName(name.trim())});
        changed();
        try { openDocument({...await bridge.call("entry",{space,node}),space}); }
        catch { close(); success("Document created. Open it from this folder."); }
        return;
      }
      let result = file ? "Renamed" : "Folder created";
      if (file?.deleted) result = await restoreItem(bridge,file,safeName(name));
      else if (file) await bridge.call("relocate", {...reference(file), parent:file.parent!, name:safeName(name)});
      else await bridge.call("mkdir", {space:folder.space, parent:folder.node, name:safeName(name)});
      changed();
      close();
      success(result);
    });
  }
</script>

<Modal {title} busy={task.busy} onClose={close}>
  <form onsubmit={submit}>
    {#if !file}<p>Create in <strong><bdi>{folder.name}</bdi></strong></p>{/if}
    {#if file?.deleted}<p>Choose a different name for <strong><bdi>{file.name}</bdi></strong>. Existing files will stay in place.</p>{/if}
    {#if file?.mount}<p>This changes the name in your drive. People you shared with will still see the original name.</p>{/if}
    <label>{openDocument ? "Document name" : file ? "Name" : "Folder name"}
      <input required data-focus bind:value={name} disabled={task.busy} autocomplete="off" />
    </label>
    {#if openOffice}
      <p>Write together with live cursors, or
        <button class="text-button" type="button" disabled={task.busy}
          onclick={()=>task.run(async()=>{await openOffice?.(name.trim());})}>create an Office file instead</button>.
      </p>
    {/if}
    {#if task.error}<div role="alert" class="notice error">{task.error}</div>{/if}
    <div class="modal-actions">
      <Button disabled={task.busy} onclick={close}>Cancel</Button>
      <Button class="primary" type="submit" disabled={task.busy || !name.trim() || name === file?.name}>{openDocument ? "Create document" : file?.deleted ? "Restore" : file ? "Rename" : "Create folder"}</Button>
    </div>
  </form>
</Modal>
