<script lang="ts">
  import { warnBeforeLeaving } from "./release";
  import { onMount, untrack } from "svelte";
  import { trackDraft } from "./draft";
  import { fileType } from "./common";
  import { parseSheet, separator } from "./csv";
  import CsvEditor from "./CsvEditor.svelte";
  import MarkdownEdit from "./reader/MarkdownEdit.svelte";
  import { language } from "./reader/text";
  import type { SheetProps } from "./content";
  import { DialogTask } from "./dialogTask.svelte";
  import { safeName, target } from "./model";
  import type { TextDocument } from "./preview.svelte";
  import { ROOT, type Folder, type Item } from "./types";
  import Button from "./ui/Button.svelte";
  import Modal from "./ui/Modal.svelte";
  import Spinner from "./ui/Spinner.svelte";

  let { bridge, folder, home, file, initial, close, changed, success, startName="Untitled.txt" }:
    SheetProps & {folder:Folder; home:string; file?:Item; initial?:TextDocument; startName?:string} = $props();
  const original = untrack(() => ({name:file?.name ?? startName,text:initial?.body ?? ""}));
  let name = $state(original.name);
  let text = $state(original.text);
  const tabular = $derived(file && fileType(file)==="sheet");
  const markdown=$derived(!tabular && language({name,media:file?.media})==="Markdown");
  const sheet = $derived(tabular && file ? parseSheet(text,separator(file)) : null);
  let raw=$state(false);
  const inTable=$derived(!!sheet && !sheet.clipped && !raw);
  let copy = $state(false);
  let discarding = $state(false);
  const dirty = $derived(text !== original.text || name !== original.name);
  const task = new DialogTask();
  const register = trackDraft();
  function encodedText() {
    return (initial?.bom ? "\ufeff" : "") + text.replace(/\n/g,initial?.newline ?? "\n");
  }
  onMount(() => register(() => dirty ? {name,contents:encodedText()} : null));

  function dismiss() {
    if (dirty) discarding = true;
    else close();
  }

  // A mount's contents and its parent folder belong to different spaces.
  // A shared file received directly has no writable containing folder.
  function submit(e: SubmitEvent) {
    e.preventDefault();
    if (discarding) return;
    void task.run(async () => {
      const replace = file && !copy ? file : null;
      if (replace && !replace.version) throw new Error("The current version is unavailable.");
      const ref = replace ? target(replace) : null;
      const space = ref?.space ?? (file ? (file.parent ? file.space : home) : folder.space);
      const parent = file ? (file.parent ?? ROOT) : folder.node;
      const body = new Blob([encodedText()],{type:"text/plain"});
      if (body.size > 1024 * 1024) throw new Error("The text editor supports files up to 1 MB. Save your text outside Drive and upload it as a file.");
      await bridge.call("upload",{
        space, parent, name:safeName(name), media:markdown?"text/markdown":file?.media || "text/plain", modified:Date.now(),
        replace:replace && ref ? [ref.node,replace.version!] : undefined,
      },body);
      close();
      changed();
      success(replace ? "New version saved" : "Text file created");
    });
  }
</script>

<svelte:window onbeforeunload={e => { if (dirty || task.busy) warnBeforeLeaving(e); }}/>
<Modal title={inTable?"Edit table":markdown?(file?"Edit Markdown":"New Markdown file"):file ? "Edit text" : "New text file"}
  onClose={dismiss} class={inTable||markdown?"editor wide-editor":"editor"} busy={task.busy}>
  <form onsubmit={submit}>
    {#if !file}<p>Save in <strong><bdi>{folder.name}</bdi></strong></p>{/if}
    <label>Name<input data-focus={!file || undefined} required bind:value={name} readonly={!!file && !copy} disabled={task.busy}/></label>
    {#if copy && file && !file.parent}<p>The copy will be saved in My drive.</p>{/if}
    {#if tabular}
      <div class="mode">
        <span>{inTable?"Cells are stored as text. Formulas don’t run here.":"Edit the original text, including separators."}</span>
        {#if sheet && !sheet.clipped}
          <Button class="small" disabled={task.busy} onclick={()=>raw=inTable}>{inTable?"Edit as text":"Edit as table"}</Button>
        {/if}
      </div>
    {/if}
    {#if inTable && sheet}
      <CsvEditor {sheet} {text} change={value=>text=value} disabled={task.busy}/>
    {:else if markdown}
      <MarkdownEdit bind:text disabled={task.busy}/>
    {:else}
      <label>Contents<textarea data-focus={!!file || undefined} class="editor-text" rows="14" bind:value={text} disabled={task.busy} oninput={()=>raw=true}></textarea></label>
    {/if}
    {#if task.error}<div role="alert" class="notice error">{task.error}</div>{/if}
    <div class="modal-actions">
      {#if file && !copy}
        <Button disabled={task.busy} onclick={() => {copy = true; name = "Copy of " + name; task.error = "";}}>Save a copy</Button>
      {/if}
      <Button onclick={dismiss} disabled={task.busy}>Cancel</Button>
      <Button type="submit" class="primary" disabled={task.busy}>
        {#if task.busy}<Spinner/>{:else}{file && !copy ? "Save version" : "Create file"}{/if}
      </Button>
    </div>
  </form>
</Modal>
{#if discarding}
  <Modal title="Discard your edits?" onClose={() => discarding = false}>
    <p>Closing this editor will lose your unsaved changes.</p>
    <div class="modal-actions">
      <Button onclick={() => discarding = false}>Keep editing</Button>
      <Button class="danger" onclick={close}>Discard edits</Button>
    </div>
  </Modal>
{/if}
