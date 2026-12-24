<script lang="ts">
  import { Download, FilePenLine, History, LockKeyhole, Share2 } from "@lucide/svelte";
  import { date, readable } from "./common";
  import { download, type SheetProps } from "./content";
  import { DialogTask } from "./dialogTask.svelte";
  import { preview } from "./preview.svelte";
  import type { Folder, Item } from "./types";
  import Editor from "./Editor.svelte";
  import Button from "./ui/Button.svelte";
  import FileContent from "./FileContent.svelte";
  import Modal from "./ui/Modal.svelte";

  let {bridge,file,close,folder,home,changed,success,canEdit,share,history}: SheetProps & {
    file:Item; folder:Folder; home:string; canEdit:boolean; share?:()=>void; history?:()=>void;
  } = $props();
  let editing = $state(false);
  const content = preview(() => bridge, () => file, false);
  const data = $derived(content());
  const task = new DialogTask();

  function save() {
    void task.run(async () => {
      try { await download(bridge,file); }
      catch (e) { if ((e as Error).name !== "AbortError") throw e; }
    });
  }
</script>

{#if editing}
  <Editor {bridge} {folder} {home} {file} {close} {changed} {success} initial={data.text}/>
{:else}
  <Modal title={file.name} onClose={close} class="preview">
    <FileContent {data} {file} {bridge}/>
    {#if canEdit && data.text?.newline === null}<p class="notice">This file has mixed line endings. Download it to edit without changing them.</p>{/if}
    {#if task.error}<div role="alert" class="notice error">{task.error}</div>{/if}
    <div class="preview-footer">
      <p class="inline"><LockKeyhole size={14}/>{readable(file.size)} · {date(file.modified)}</p>
      <div class="button-group">
        {#if history}<Button icon={History} onclick={history}>Versions</Button>{/if}
        {#if canEdit && data.text?.newline}<Button icon={FilePenLine} onclick={() => editing = true}>Edit</Button>{/if}
        {#if share}<Button icon={Share2} onclick={share}>Share</Button>{/if}
        <Button icon={Download} class="primary" disabled={task.busy} onclick={save}>Download</Button>
      </div>
    </div>
  </Modal>
{/if}
